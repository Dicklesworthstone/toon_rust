use std::collections::{HashMap, HashSet};

use crate::error::{Result, ToonError};
use crate::options::{ExpandPathsMode, ResolvedDecodeOptions};
use crate::{JsonPrimitive, JsonStreamEvent, JsonValue};

#[derive(Debug, Clone, PartialEq)]
pub enum NodeValue {
    Primitive(JsonPrimitive),
    Array(Vec<Self>),
    Object(ObjectNode),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectNode {
    pub entries: Vec<(String, NodeValue)>,
    /// Positions of entries whose keys were quoted in the source. Quotation belongs to each
    /// occurrence: `"a.b"` and `a.b` have different meanings during safe path expansion.
    pub quoted_entries: HashSet<usize>,
}

/// Release one retained index key with each source entry, rather than dropping a wide
/// object's complete index in a single finalization step.
pub(crate) struct IndexedEntries<V> {
    entries: std::vec::IntoIter<(String, V)>,
    index: std::collections::hash_map::IntoIter<String, usize>,
}

impl<V> IndexedEntries<V> {
    pub(crate) fn new(entries: Vec<(String, V)>, index: HashMap<String, usize>) -> Self {
        Self {
            entries: entries.into_iter(),
            index: index.into_iter(),
        }
    }
}

impl<V> Iterator for IndexedEntries<V> {
    type Item = (String, V);

    fn next(&mut self) -> Option<Self::Item> {
        drop(self.index.next());
        self.entries.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.entries.size_hint()
    }
}

pub(crate) trait TreeOutput: Sized {
    fn array(items: Vec<Self>) -> Self;
    fn object(entries: Vec<(String, Self)>, quoted_entries: HashSet<usize>) -> Self;
}

impl TreeOutput for NodeValue {
    fn array(items: Vec<Self>) -> Self {
        Self::Array(items)
    }

    fn object(entries: Vec<(String, Self)>, quoted_entries: HashSet<usize>) -> Self {
        Self::Object(ObjectNode {
            entries,
            quoted_entries,
        })
    }
}

impl TreeOutput for JsonValue {
    fn array(items: Vec<Self>) -> Self {
        Self::Array(items)
    }

    fn object(entries: Vec<(String, Self)>, _quoted_entries: HashSet<usize>) -> Self {
        Self::Object(entries)
    }
}

pub(crate) trait TreeSource: Sized {
    type Output: TreeOutput;
    type Items: Iterator<Item = Self>;
    type Entries: Iterator<Item = (String, Self)>;

    fn into_parts(self) -> TreeParts<Self>;
}

pub(crate) enum TreeParts<S: TreeSource> {
    Ready(S::Output),
    Array(S::Items),
    Object {
        entries: S::Entries,
        quoted_entries: HashSet<usize>,
    },
}

enum ConvertFrame<S: TreeSource> {
    Array {
        remaining: S::Items,
        items: Vec<S::Output>,
    },
    Object {
        remaining: S::Entries,
        entries: Vec<(String, S::Output)>,
        quoted_entries: HashSet<usize>,
        key: Option<String>,
    },
}

/// An owned, resumable tree walk shared by synchronous and asynchronous materializers.
/// A step visits one value or attaches one completed child; it never walks all siblings.
pub(crate) struct TreeConverter<S: TreeSource> {
    pending: Option<S>,
    stack: Vec<ConvertFrame<S>>,
    completed: Option<S::Output>,
}

impl<S: TreeSource> TreeConverter<S> {
    pub(crate) const fn new(value: S) -> Self {
        Self {
            pending: Some(value),
            stack: Vec::new(),
            completed: None,
        }
    }

    pub(crate) fn step(&mut self) -> Option<S::Output> {
        if let Some(value) = self.pending.take() {
            match value.into_parts() {
                TreeParts::Ready(value) => self.completed = Some(value),
                TreeParts::Array(remaining) => self.stack.push(ConvertFrame::Array {
                    items: Vec::with_capacity(remaining.size_hint().0),
                    remaining,
                }),
                TreeParts::Object {
                    entries: remaining,
                    quoted_entries,
                } => self.stack.push(ConvertFrame::Object {
                    entries: Vec::with_capacity(remaining.size_hint().0),
                    remaining,
                    quoted_entries,
                    key: None,
                }),
            }
            return None;
        }

        let Some(frame) = self.stack.last_mut() else {
            return self.completed.take();
        };
        match frame {
            ConvertFrame::Array { remaining, items } => {
                if let Some(value) = self.completed.take() {
                    items.push(value);
                }
                if let Some(value) = remaining.next() {
                    self.pending = Some(value);
                    return None;
                }
            }
            ConvertFrame::Object {
                remaining,
                entries,
                key,
                ..
            } => {
                if let Some(value) = self.completed.take() {
                    entries.push((key.take().expect("converted object child has a key"), value));
                }
                if let Some((next_key, value)) = remaining.next() {
                    *key = Some(next_key);
                    self.pending = Some(value);
                    return None;
                }
            }
        }
        self.completed = Some(match self.stack.pop().expect("conversion frame exists") {
            ConvertFrame::Array { items, .. } => S::Output::array(items),
            ConvertFrame::Object {
                entries,
                quoted_entries,
                ..
            } => S::Output::object(entries, quoted_entries),
        });
        None
    }

    pub(crate) fn finish(mut self) -> S::Output {
        loop {
            if let Some(value) = self.step() {
                return value;
            }
        }
    }
}

impl TreeSource for NodeValue {
    type Output = JsonValue;
    type Items = std::vec::IntoIter<Self>;
    type Entries = std::vec::IntoIter<(String, Self)>;

    fn into_parts(self) -> TreeParts<Self> {
        match self {
            Self::Primitive(value) => TreeParts::Ready(JsonValue::Primitive(value)),
            Self::Array(items) => TreeParts::Array(items.into_iter()),
            Self::Object(object) => TreeParts::Object {
                entries: object.entries.into_iter(),
                quoted_entries: object.quoted_entries,
            },
        }
    }
}

#[derive(Debug, Clone)]
enum BuildValue {
    Primitive(JsonPrimitive),
    // Array items cannot be merged with later events, so release their object indexes
    // as soon as they are attached instead of retaining a map for every tabular row.
    Array(Vec<NodeValue>),
    Object(BuildObject),
}

impl TreeSource for BuildValue {
    type Output = NodeValue;
    type Items = std::iter::Empty<Self>;
    type Entries = IndexedEntries<Self>;

    fn into_parts(self) -> TreeParts<Self> {
        match self {
            Self::Primitive(value) => TreeParts::Ready(NodeValue::Primitive(value)),
            // These items were finalized when attached to their array. Move them intact.
            Self::Array(items) => TreeParts::Ready(NodeValue::Array(items)),
            Self::Object(object) => TreeParts::Object {
                entries: IndexedEntries::new(object.entries, object.index),
                quoted_entries: object.quoted_entries,
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
struct BuildObject {
    entries: Vec<(String, BuildValue)>,
    // Keep this index after EndObject: a later fragment can merge into the completed
    // subtree repeatedly, and rebuilding or scanning its accumulated entries is quadratic.
    index: HashMap<String, usize>,
    quoted_entries: HashSet<usize>,
}

impl BuildObject {
    fn push_entry(&mut self, key: String, node: BuildValue, was_quoted: bool) {
        let position = self.entries.len();
        self.entries.push((key, node));
        if was_quoted {
            self.quoted_entries.insert(position);
        }
    }

    fn insert_new(&mut self, key: String, node: BuildValue, was_quoted: bool) {
        self.index.insert(key.clone(), self.entries.len());
        self.push_entry(key, node, was_quoted);
    }

    fn replace_entry(&mut self, position: usize, node: BuildValue, was_quoted: bool) {
        self.entries[position].1 = node;
        // Apply the later quotation only after its value has merged successfully.
        if was_quoted {
            self.quoted_entries.insert(position);
        } else {
            self.quoted_entries.remove(&position);
        }
    }
}

#[derive(Debug, Clone)]
enum BuildContext {
    Object {
        object: BuildObject,
        /// The pending key and whether it was quoted in the source.
        current_key: Option<(String, bool)>,
    },
    Array {
        items: Vec<NodeValue>,
    },
}

#[derive(Debug, Clone)]
struct BuildState {
    stack: Vec<BuildContext>,
    root: Option<BuildValue>,
    strict: bool,
    expand_paths: ExpandPathsMode,
}

#[derive(Debug, Clone, Copy)]
enum EventContext {
    Object { expects_value: bool },
    Array,
}

/// Structural validation shared by the value builder and the JSON event writer.
///
/// Array lengths are annotations here: the decoder enforces them in strict mode, while
/// lenient decoding deliberately permits a different number of items.
#[derive(Debug, Default)]
pub(crate) struct EventValidator {
    stack: Vec<EventContext>,
    has_root: bool,
}

impl EventValidator {
    pub(crate) fn accept(&mut self, event: &JsonStreamEvent) -> Result<()> {
        match event {
            JsonStreamEvent::StartObject | JsonStreamEvent::StartArray { .. } => {
                self.start_value()?;
                if self.stack.len() >= crate::decode::decoders::MAX_NESTING_DEPTH {
                    return Err(ToonError::event_stream(format!(
                        "Nesting depth exceeds {} levels",
                        crate::decode::decoders::MAX_NESTING_DEPTH
                    )));
                }
                self.stack
                    .push(if matches!(event, JsonStreamEvent::StartObject) {
                        EventContext::Object {
                            expects_value: false,
                        }
                    } else {
                        EventContext::Array
                    });
            }
            JsonStreamEvent::EndObject => {
                match self.stack.last() {
                    Some(EventContext::Object {
                        expects_value: false,
                    }) => {}
                    Some(EventContext::Object {
                        expects_value: true,
                    }) => {
                        return Err(ToonError::event_stream(
                            "Object ended with a key without a value",
                        ));
                    }
                    _ => return Err(ToonError::event_stream("Mismatched endObject event")),
                }
                self.stack.pop();
            }
            JsonStreamEvent::EndArray => {
                if !matches!(self.stack.last(), Some(EventContext::Array)) {
                    return Err(ToonError::event_stream("Mismatched endArray event"));
                }
                self.stack.pop();
            }
            JsonStreamEvent::Key { .. } => {
                let Some(EventContext::Object { expects_value }) = self.stack.last_mut() else {
                    return Err(ToonError::event_stream(
                        "Key event outside of object context",
                    ));
                };
                if *expects_value {
                    return Err(ToonError::event_stream(
                        "Key event before the previous key's value",
                    ));
                }
                *expects_value = true;
            }
            JsonStreamEvent::Primitive { .. } => self.start_value()?,
        }
        Ok(())
    }

    fn start_value(&mut self) -> Result<()> {
        match self.stack.last_mut() {
            Some(EventContext::Object { expects_value }) => {
                if !*expects_value {
                    return Err(ToonError::event_stream(
                        "Value event in object without preceding key",
                    ));
                }
                *expects_value = false;
            }
            Some(EventContext::Array) => {}
            None => {
                if self.has_root {
                    return Err(ToonError::event_stream(
                        "Multiple root values in event stream",
                    ));
                }
                self.has_root = true;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&self) -> Result<()> {
        if !self.stack.is_empty() {
            return Err(ToonError::event_stream(
                "Incomplete event stream: unclosed objects or arrays",
            ));
        }
        if !self.has_root {
            return Err(ToonError::event_stream("No root value built from events"));
        }
        Ok(())
    }
}

/// Incremental materialization for both synchronous iterators and async streams.
pub(crate) struct NodeBuilder {
    state: BuildState,
    validator: EventValidator,
    pending: Option<PushWork>,
}

enum PushWork {
    Failed,
    Array(NodeFinalizer),
    Object {
        position: usize,
        was_quoted: bool,
        merger: ValueMerger,
    },
}

/// Strip private indexes without converting every member in one call.
pub(crate) struct NodeFinalizer(TreeConverter<BuildValue>);

impl NodeFinalizer {
    pub(crate) fn step(&mut self) -> Option<NodeValue> {
        self.0.step()
    }

    fn finish(mut self) -> NodeValue {
        loop {
            if let Some(value) = self.step() {
                return value;
            }
        }
    }
}

impl NodeBuilder {
    pub(crate) fn new(strict: bool) -> Self {
        Self {
            state: BuildState {
                stack: Vec::new(),
                root: None,
                strict,
                expand_paths: ExpandPathsMode::Off,
            },
            validator: EventValidator::default(),
            pending: None,
        }
    }

    pub(crate) fn with_options(options: &ResolvedDecodeOptions) -> Self {
        let mut builder = Self::new(options.strict);
        builder.state.expand_paths = options.expand_paths;
        builder
    }

    pub(crate) fn push(&mut self, event: JsonStreamEvent) -> Result<()> {
        self.begin_push(event)?;
        while self.step_pending()?.is_none() {}
        Ok(())
    }

    /// Once attached, a root-array item cannot receive later object fragments.
    pub(crate) fn take_root_array_item(&mut self) -> Option<NodeValue> {
        match self.state.stack.as_mut_slice() {
            [BuildContext::Array { items }] => items.pop(),
            _ => None,
        }
    }

    /// Accept an event without walking or discarding its completed subtrees.
    /// Drain `step_pending` before accepting another event or finalizing the document.
    pub(crate) fn begin_push(&mut self, event: JsonStreamEvent) -> Result<()> {
        if self.pending.is_some() {
            return Err(ToonError::event_stream(
                "Event materialization must finish before accepting another event",
            ));
        }
        self.validator.accept(&event)?;
        // A preparation error must not leave a partially changed builder reusable.
        self.pending = Some(PushWork::Failed);
        self.pending = apply_event(&mut self.state, event)?;
        Ok(())
    }

    /// Advance one conversion, merge, or disposal step, attaching only completed values.
    /// `Some(())` also denotes an idle builder, so callers can drain after every event.
    pub(crate) fn step_pending(&mut self) -> Result<Option<()>> {
        let result = self.advance_pending();
        match &result {
            Ok(Some(())) => self.pending = None,
            Err(_) => self.pending = Some(PushWork::Failed),
            Ok(None) => {}
        }
        result
    }

    fn advance_pending(&mut self) -> Result<Option<()>> {
        let Some(work) = &mut self.pending else {
            return Ok(Some(()));
        };
        match work {
            PushWork::Failed => {
                return Err(ToonError::event_stream(
                    "Cannot resume failed event materialization",
                ));
            }
            PushWork::Array(finalizer) => {
                let Some(node) = finalizer.step() else {
                    return Ok(None);
                };
                let Some(BuildContext::Array { items }) = self.state.stack.last_mut() else {
                    unreachable!("pending array item has an open array");
                };
                items.push(node);
            }
            PushWork::Object {
                position,
                was_quoted,
                merger,
            } => {
                let Some(node) = merger.step()? else {
                    return Ok(None);
                };
                let Some(BuildContext::Object { object, .. }) = self.state.stack.last_mut() else {
                    unreachable!("pending object merge has an open object");
                };
                object.replace_entry(*position, node, *was_quoted);
            }
        }
        Ok(Some(()))
    }

    pub(crate) fn finish(self) -> Result<NodeValue> {
        let strict = self.state.strict;
        let expand_paths = self.state.expand_paths;
        let node = self.into_finalizer()?.finish();
        if expand_paths == ExpandPathsMode::Safe {
            crate::decode::expand::expand_paths_safe(node, strict)
        } else {
            Ok(node)
        }
    }

    /// Validate the complete event stream and prepare its unexpanded result for traversal.
    pub(crate) fn into_finalizer(self) -> Result<NodeFinalizer> {
        if self.pending.is_some() {
            return Err(ToonError::event_stream(
                "Event materialization must finish before finalizing the document",
            ));
        }
        self.validator.finish()?;
        let root = self
            .state
            .root
            .ok_or_else(|| ToonError::event_stream("No root value built from events"))?;
        Ok(NodeFinalizer(TreeConverter::new(root)))
    }
}

/// Build a decoded node tree from a stream of events.
///
/// Sibling keys are unique in the result: a repeated key is resolved by the deep-merge rule of
/// path expansion (two objects merge; otherwise a strict-mode error, or last write wins).
///
/// # Errors
///
/// Returns an error if the event stream is malformed (mismatched start/end
/// events, missing keys, or incomplete stacks), or in strict mode for a repeated key.
pub fn build_node_from_events(
    events: impl IntoIterator<Item = JsonStreamEvent>,
    strict: bool,
) -> Result<NodeValue> {
    build_node_from_fallible_events(events.into_iter().map(Ok), strict)
}

/// Build a value directly from fallible events without buffering the event stream.
///
/// # Errors
///
/// Propagates input errors and rejects malformed event sequences or strict-mode conflicts.
pub fn build_node_from_fallible_events(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    strict: bool,
) -> Result<NodeValue> {
    let mut builder = NodeBuilder::new(strict);
    for event in events {
        builder.push(event?)?;
    }
    builder.finish()
}

/// Materialize with the same duplicate-key and path-expansion policy in every decoder.
pub(crate) fn build_value_from_fallible_events(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    options: &ResolvedDecodeOptions,
) -> Result<JsonValue> {
    let mut builder = NodeBuilder::with_options(options);
    for event in events {
        builder.push(event?)?;
    }
    builder.finish().map(node_to_json)
}

#[must_use]
pub fn node_to_json(value: NodeValue) -> JsonValue {
    TreeConverter::new(value).finish()
}

fn apply_event(state: &mut BuildState, event: JsonStreamEvent) -> Result<Option<PushWork>> {
    match event {
        JsonStreamEvent::StartObject => {
            state.stack.push(BuildContext::Object {
                object: BuildObject::default(),
                current_key: None,
            });
        }
        JsonStreamEvent::EndObject => {
            let Some(context) = state.stack.pop() else {
                return Err(ToonError::unexpected_event("endObject", "with empty stack"));
            };
            let BuildContext::Object { object, .. } = context else {
                return Err(ToonError::mismatched_end("Object", "Array"));
            };
            let node = BuildValue::Object(object);
            return attach(state, node, "Object endObject event without preceding key");
        }
        JsonStreamEvent::StartArray { .. } => {
            state.stack.push(BuildContext::Array { items: Vec::new() });
        }
        JsonStreamEvent::EndArray => {
            let Some(context) = state.stack.pop() else {
                return Err(ToonError::unexpected_event("endArray", "with empty stack"));
            };
            let BuildContext::Array { items } = context else {
                return Err(ToonError::mismatched_end("Array", "Object"));
            };
            return attach(
                state,
                BuildValue::Array(items),
                "Array endArray event without preceding key",
            );
        }
        JsonStreamEvent::Key { key, was_quoted } => {
            let Some(BuildContext::Object { current_key, .. }) = state.stack.last_mut() else {
                return Err(ToonError::unexpected_event(
                    "Key",
                    "outside of object context",
                ));
            };
            *current_key = Some((key, was_quoted));
        }
        JsonStreamEvent::Primitive { value } => {
            return attach(
                state,
                BuildValue::Primitive(value),
                "Primitive event without preceding key in object",
            );
        }
    }

    Ok(None)
}

/// Attach a finished value to the innermost open container, or make it the root.
fn attach(state: &mut BuildState, node: BuildValue, missing_key: &str) -> Result<Option<PushWork>> {
    let strict = state.strict;
    let preserve_entries = state.expand_paths == ExpandPathsMode::Safe;
    match state.stack.last_mut() {
        None => state.root = Some(node),
        Some(BuildContext::Array { .. }) => {
            // Array items cannot receive later fragments. Retire their indexes before
            // reading the next event, but let async consumers yield during that walk.
            return Ok(Some(PushWork::Array(NodeFinalizer(TreeConverter::new(
                node,
            )))));
        }
        Some(BuildContext::Object {
            object,
            current_key,
        }) => {
            let Some((key, was_quoted)) = current_key.take() else {
                return Err(ToonError::message(missing_key));
            };
            if preserve_entries {
                // Resolve keys only after expansion. Collapsing raw duplicates here would
                // erase quoted/unquoted distinctions and reorder interleaved dotted paths.
                object.push_entry(key, node, was_quoted);
            } else if let Some(&position) = object.index.get(&key) {
                let earlier = std::mem::replace(&mut object.entries[position].1, placeholder());
                return Ok(Some(PushWork::Object {
                    position,
                    was_quoted,
                    merger: ValueMerger::new(key, earlier, node, strict),
                }));
            } else {
                object.insert_new(key, node, was_quoted);
            }
        }
    }
    Ok(None)
}

const fn placeholder() -> BuildValue {
    BuildValue::Primitive(crate::StringOrNumberOrBoolOrNull::Null)
}

struct MergeSource {
    entries: std::iter::Enumerate<IndexedEntries<BuildValue>>,
    quoted_entries: HashSet<usize>,
}

impl MergeSource {
    fn new(source: BuildObject) -> Self {
        Self {
            entries: IndexedEntries::new(source.entries, source.index).enumerate(),
            quoted_entries: source.quoted_entries,
        }
    }
}

enum MergeAction {
    Values {
        key: String,
        earlier: BuildValue,
        later: BuildValue,
    },
    Object {
        target: BuildObject,
        source: MergeSource,
    },
    RestoreField {
        object: BuildObject,
        source: MergeSource,
        position: usize,
        was_quoted: bool,
    },
    DiscardValue(BuildValue),
    DiscardBuildObject(IndexedEntries<BuildValue>),
    DiscardNode(NodeValue),
    DiscardNodeArray(std::vec::IntoIter<NodeValue>),
    DiscardNodeObject(std::vec::IntoIter<(String, NodeValue)>),
}

/// Resolve duplicate keys using the same ordered deep merge in both materializers.
/// Each step visits one source field or discarded child, including lenient replacement.
struct ValueMerger {
    actions: Vec<MergeAction>,
    completed: Option<BuildValue>,
    strict: bool,
}

impl ValueMerger {
    fn new(key: String, earlier: BuildValue, later: BuildValue, strict: bool) -> Self {
        Self {
            actions: vec![MergeAction::Values {
                key,
                earlier,
                later,
            }],
            completed: None,
            strict,
        }
    }

    fn step(&mut self) -> Result<Option<BuildValue>> {
        let action = self
            .actions
            .pop()
            .expect("an unfinished merge has an action");
        self.apply(action)?;
        if self.actions.is_empty() {
            Ok(Some(
                self.completed
                    .take()
                    .expect("a completed merge has a value"),
            ))
        } else {
            Ok(None)
        }
    }

    fn apply(&mut self, action: MergeAction) -> Result<()> {
        match action {
            MergeAction::Values {
                key,
                earlier,
                later,
            } => self.merge_values(&key, earlier, later)?,
            MergeAction::Object { target, source } => self.merge_object(target, source),
            MergeAction::RestoreField {
                mut object,
                source,
                position,
                was_quoted,
            } => {
                let value = self.completed.take().expect("merged child is complete");
                object.replace_entry(position, value, was_quoted);
                self.actions.push(MergeAction::Object {
                    target: object,
                    source,
                });
            }
            MergeAction::DiscardValue(value) => self.discard_value(value),
            MergeAction::DiscardBuildObject(mut entries) => {
                if let Some((_key, value)) = entries.next() {
                    self.actions.push(MergeAction::DiscardBuildObject(entries));
                    self.actions.push(MergeAction::DiscardValue(value));
                }
            }
            MergeAction::DiscardNode(value) => self.discard_node(value),
            MergeAction::DiscardNodeArray(mut items) => {
                if let Some(value) = items.next() {
                    self.actions.push(MergeAction::DiscardNodeArray(items));
                    self.actions.push(MergeAction::DiscardNode(value));
                }
            }
            MergeAction::DiscardNodeObject(mut entries) => {
                if let Some((_key, value)) = entries.next() {
                    self.actions.push(MergeAction::DiscardNodeObject(entries));
                    self.actions.push(MergeAction::DiscardNode(value));
                }
            }
        }
        Ok(())
    }

    fn merge_values(&mut self, key: &str, earlier: BuildValue, later: BuildValue) -> Result<()> {
        match (earlier, later) {
            (BuildValue::Object(target), BuildValue::Object(source)) => {
                self.actions.push(MergeAction::Object {
                    target,
                    source: MergeSource::new(source),
                });
            }
            (earlier, later) if !self.strict => {
                self.completed = Some(later);
                self.actions.push(MergeAction::DiscardValue(earlier));
            }
            _ => {
                return Err(ToonError::message(format!(
                    "Duplicate sibling key \"{key}\""
                )));
            }
        }
        Ok(())
    }

    fn merge_object(&mut self, mut target: BuildObject, mut source: MergeSource) {
        let Some((source_position, (key, later))) = source.entries.next() else {
            self.completed = Some(BuildValue::Object(target));
            return;
        };
        let was_quoted = source.quoted_entries.contains(&source_position);
        if let Some(&position) = target.index.get(&key) {
            let earlier = std::mem::replace(&mut target.entries[position].1, placeholder());
            self.actions.push(MergeAction::RestoreField {
                object: target,
                source,
                position,
                was_quoted,
            });
            self.actions.push(MergeAction::Values {
                key,
                earlier,
                later,
            });
        } else {
            target.insert_new(key, later, was_quoted);
            self.actions.push(MergeAction::Object { target, source });
        }
    }

    fn discard_value(&mut self, value: BuildValue) {
        match value {
            BuildValue::Primitive(_) => {}
            BuildValue::Array(items) => {
                self.actions
                    .push(MergeAction::DiscardNodeArray(items.into_iter()));
            }
            BuildValue::Object(object) => {
                self.actions
                    .push(MergeAction::DiscardBuildObject(IndexedEntries::new(
                        object.entries,
                        object.index,
                    )));
            }
        }
    }

    fn discard_node(&mut self, value: NodeValue) {
        match value {
            NodeValue::Primitive(_) => {}
            NodeValue::Array(items) => {
                self.actions
                    .push(MergeAction::DiscardNodeArray(items.into_iter()));
            }
            NodeValue::Object(object) => {
                self.actions
                    .push(MergeAction::DiscardNodeObject(object.entries.into_iter()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringOrNumberOrBoolOrNull;

    fn push_wide_fields(builder: &mut NodeBuilder, fields: usize) {
        for field in 0..fields {
            builder
                .push(JsonStreamEvent::Key {
                    key: format!("field_{field}"),
                    was_quoted: field.is_multiple_of(2),
                })
                .unwrap();
            builder.push(prim(&format!("value_{field}"))).unwrap();
        }
    }

    fn finish_pending(builder: &mut NodeBuilder) -> usize {
        for steps in 1..1_000_000 {
            if builder.step_pending().unwrap().is_some() {
                return steps;
            }
        }
        panic!("event materialization did not finish");
    }

    #[test]
    fn array_item_conversion_resumes_before_accepting_the_next_event() {
        const FIELDS: usize = 1_024;
        let payload = String::from("the original string allocation is moved");
        let payload_pointer = payload.as_ptr();
        let mut builder = NodeBuilder::new(true);
        builder
            .push(JsonStreamEvent::StartArray { length: 1 })
            .unwrap();
        builder.push(JsonStreamEvent::StartObject).unwrap();
        builder.push(quoted_key("first.dot")).unwrap();
        builder
            .push(JsonStreamEvent::Primitive {
                value: JsonPrimitive::String(payload),
            })
            .unwrap();
        push_wide_fields(&mut builder, FIELDS);
        builder.begin_push(JsonStreamEvent::EndObject).unwrap();
        let steps = finish_pending(&mut builder);
        assert!(steps > FIELDS, "one event must visit its children in steps");
        builder.push(JsonStreamEvent::EndArray).unwrap();
        let NodeValue::Array(mut items) = builder.finish().unwrap() else {
            panic!("array expected");
        };
        let NodeValue::Object(object) = items.pop().unwrap() else {
            panic!("object expected");
        };
        assert_eq!(items, Vec::<NodeValue>::new());
        assert_eq!(object.entries.len(), FIELDS + 1);
        assert_eq!(object.entries[0].0, "first.dot");
        let NodeValue::Primitive(JsonPrimitive::String(first)) = &object.entries[0].1 else {
            panic!("original string expected");
        };
        assert_eq!(first.as_ptr(), payload_pointer);
        assert!(object.quoted_entries.contains(&0));
        for (field, (key, value)) in object.entries.iter().skip(1).enumerate() {
            assert_eq!(key, &format!("field_{field}"));
            assert_eq!(
                value,
                &NodeValue::Primitive(JsonPrimitive::String(format!("value_{field}")))
            );
            assert_eq!(
                object.quoted_entries.contains(&(field + 1)),
                field.is_multiple_of(2)
            );
        }
    }

    #[test]
    fn nested_fragment_merge_resumes_and_keeps_indexes_and_later_quotation() {
        const FIELDS: usize = 1_024;
        let mut builder = NodeBuilder::new(true);
        for event in [
            JsonStreamEvent::StartObject,
            quoted_key("record"),
            JsonStreamEvent::StartObject,
            quoted_key("inner"),
            JsonStreamEvent::StartObject,
            quoted_key("kept"),
            prim("original"),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndObject,
            key("record"),
            JsonStreamEvent::StartObject,
            key("inner"),
            JsonStreamEvent::StartObject,
        ] {
            builder.push(event).unwrap();
        }
        push_wide_fields(&mut builder, FIELDS);
        builder.push(JsonStreamEvent::EndObject).unwrap();
        builder.begin_push(JsonStreamEvent::EndObject).unwrap();
        let steps = finish_pending(&mut builder);
        assert!(steps > FIELDS, "nested merge must visit fields in steps");
        let Some(BuildContext::Object { object: root, .. }) = builder.state.stack.last() else {
            panic!("root context expected");
        };
        assert_eq!(root.index.get("record"), Some(&0));
        assert!(root.quoted_entries.is_empty());
        let BuildValue::Object(record) = &root.entries[0].1 else {
            panic!("merged record expected");
        };
        assert_eq!(record.index.get("inner"), Some(&0));
        assert!(record.quoted_entries.is_empty());
        let BuildValue::Object(inner) = &record.entries[0].1 else {
            panic!("merged inner object expected");
        };
        assert_eq!(inner.index.len(), FIELDS + 1);
        assert_eq!(inner.entries.len(), FIELDS + 1);
        assert_eq!(inner.entries[0].0, "kept");
        assert!(inner.quoted_entries.contains(&0));
        for field in 0..FIELDS {
            assert_eq!(
                inner.index.get(&format!("field_{field}")),
                Some(&(field + 1))
            );
            assert_eq!(inner.entries[field + 1].0, format!("field_{field}"));
            assert_eq!(
                inner.quoted_entries.contains(&(field + 1)),
                field.is_multiple_of(2)
            );
        }
        builder.push(JsonStreamEvent::EndObject).unwrap();
        let record = only_object_child(builder.finish().unwrap(), "record");
        assert_eq!(record.entries.len(), 1);
        let NodeValue::Object(inner) = &record.entries[0].1 else {
            panic!("finalized inner object expected");
        };
        assert_eq!(inner.entries.len(), FIELDS + 1);
        assert_eq!(
            inner.entries[FIELDS].1,
            NodeValue::Primitive(JsonPrimitive::String(format!("value_{}", FIELDS - 1)))
        );
    }

    #[test]
    fn lenient_primitive_replacement_disposes_wide_objects_and_arrays_in_steps() {
        const FIELDS: usize = 1_024;
        for array in [false, true] {
            let mut builder = NodeBuilder::new(false);
            builder.push(JsonStreamEvent::StartObject).unwrap();
            builder.push(quoted_key("replace")).unwrap();
            if array {
                builder
                    .push(JsonStreamEvent::StartArray { length: FIELDS })
                    .unwrap();
                for field in 0..FIELDS {
                    builder.push(JsonStreamEvent::StartObject).unwrap();
                    builder.push(quoted_key("old")).unwrap();
                    builder.push(prim(&format!("discarded_{field}"))).unwrap();
                    builder.push(JsonStreamEvent::EndObject).unwrap();
                }
                builder.push(JsonStreamEvent::EndArray).unwrap();
            } else {
                builder.push(JsonStreamEvent::StartObject).unwrap();
                push_wide_fields(&mut builder, FIELDS);
                builder.push(JsonStreamEvent::EndObject).unwrap();
            }
            builder.push(key("marker")).unwrap();
            builder.push(prim("untouched")).unwrap();
            builder.push(key("replace")).unwrap();
            builder
                .begin_push(JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Bool(true),
                })
                .unwrap();
            let steps = finish_pending(&mut builder);
            assert!(steps > FIELDS, "replacement must release children in steps");
            builder.push(JsonStreamEvent::EndObject).unwrap();
            let NodeValue::Object(object) = builder.finish().unwrap() else {
                panic!("object expected");
            };
            assert_eq!(
                object.entries,
                [
                    (
                        "replace".into(),
                        NodeValue::Primitive(JsonPrimitive::Bool(true))
                    ),
                    (
                        "marker".into(),
                        NodeValue::Primitive(JsonPrimitive::String("untouched".into()))
                    ),
                ]
            );
            assert!(object.quoted_entries.is_empty());
        }
    }

    #[test]
    fn pending_merge_reaches_a_late_conflict_without_updating_parent_quotation() {
        const FIELDS: usize = 1_024;
        let conflicting_key = format!("field_{}", FIELDS - 1);
        let mut builder = NodeBuilder::new(true);
        for event in [
            JsonStreamEvent::StartObject,
            quoted_key("record"),
            JsonStreamEvent::StartObject,
            key(&conflicting_key),
            prim("original"),
            JsonStreamEvent::EndObject,
            key("record"),
            JsonStreamEvent::StartObject,
        ] {
            builder.push(event).unwrap();
        }
        push_wide_fields(&mut builder, FIELDS);
        builder.begin_push(JsonStreamEvent::EndObject).unwrap();
        let (steps, error) = (1..1_000_000)
            .find_map(|steps| match builder.step_pending() {
                Ok(None) => None,
                Ok(Some(())) => panic!("conflicting merge unexpectedly succeeded"),
                Err(error) => Some((steps, error)),
            })
            .expect("merge must reach its last conflicting field");
        assert!(
            builder.step_pending().is_err(),
            "failed operation cannot resume"
        );
        assert!(steps > FIELDS, "merge must yield before its last field");
        assert_eq!(
            error.to_string(),
            format!("Duplicate sibling key \"{conflicting_key}\"")
        );
        let Some(BuildContext::Object { object: root, .. }) = builder.state.stack.last() else {
            panic!("root context expected");
        };
        assert!(root.quoted_entries.contains(&0));
        assert!(
            builder
                .push(JsonStreamEvent::EndObject)
                .unwrap_err()
                .to_string()
                .contains("Event materialization must finish before accepting another event")
        );
        assert!(
            builder
                .finish()
                .unwrap_err()
                .to_string()
                .contains("Event materialization must finish before finalizing the document")
        );
    }

    #[test]
    fn pending_merge_rejects_overtaking_events_but_can_resume_after_rejection() {
        const FIELDS: usize = 128;
        let pending_builder = || {
            let mut builder = NodeBuilder::new(true);
            for event in [
                JsonStreamEvent::StartObject,
                key("record"),
                JsonStreamEvent::StartObject,
                key("kept"),
                prim("original"),
                JsonStreamEvent::EndObject,
                key("record"),
                JsonStreamEvent::StartObject,
            ] {
                builder.push(event).unwrap();
            }
            push_wide_fields(&mut builder, FIELDS);
            builder.begin_push(JsonStreamEvent::EndObject).unwrap();
            builder
        };
        let mut builder = pending_builder();
        for error in [
            builder.begin_push(JsonStreamEvent::EndObject).unwrap_err(),
            builder.push(prim("must not be attached")).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("Event materialization must finish before accepting another event")
            );
        }
        assert!(
            pending_builder()
                .finish()
                .unwrap_err()
                .to_string()
                .contains("Event materialization must finish before finalizing the document")
        );
        let steps = finish_pending(&mut builder);
        assert!(steps > FIELDS);
        builder.push(JsonStreamEvent::EndObject).unwrap();
        let record = only_object_child(builder.finish().unwrap(), "record");
        assert_eq!(record.entries.len(), FIELDS + 1);
        assert_eq!(record.entries[0].0, "kept");
        assert_eq!(
            record.entries[FIELDS].1,
            NodeValue::Primitive(JsonPrimitive::String(format!("value_{}", FIELDS - 1)))
        );
    }

    #[test]
    fn array_item_attachment_defers_and_bounds_wide_object_finalization() {
        let count = 1_024;
        let mut builder = NodeBuilder::new(true);
        builder
            .push(JsonStreamEvent::StartArray { length: 1 })
            .unwrap();
        builder.push(JsonStreamEvent::StartObject).unwrap();
        for position in 0_usize..count {
            builder
                .push(JsonStreamEvent::Key {
                    key: format!("field.value{position}"),
                    was_quoted: position.is_multiple_of(2),
                })
                .unwrap();
            builder.push(prim(&position.to_string())).unwrap();
        }
        builder.begin_push(JsonStreamEvent::EndObject).unwrap();
        assert!(
            matches!(builder.state.stack.last(), Some(BuildContext::Array { items }) if items.is_empty())
        );
        let Some(PushWork::Array(finalizer)) = &builder.pending else {
            panic!("pending array-item finalizer expected");
        };
        assert!(matches!(
            &finalizer.0.pending,
            Some(BuildValue::Object(row)) if row.entries.len() == count && row.index.len() == count
        ));
        for _ in 0..count {
            assert!(
                builder.step_pending().unwrap().is_none(),
                "one step cannot finalize the entire row"
            );
        }
        assert!(
            matches!(builder.state.stack.last(), Some(BuildContext::Array { items }) if items.is_empty())
        );
        let mut finished = false;
        for _ in 0..count * 3 {
            if builder.step_pending().unwrap().is_some() {
                finished = true;
                break;
            }
        }
        assert!(finished, "row attachment must make bounded progress");
        assert!(builder.pending.is_none());
        assert_eq!(builder.step_pending().unwrap(), Some(()));
        builder.push(JsonStreamEvent::EndArray).unwrap();
        let NodeValue::Array(items) = builder.finish().unwrap() else {
            panic!("array expected");
        };
        assert_eq!(items.len(), 1);
        let NodeValue::Object(row) = &items[0] else {
            panic!("object row expected");
        };
        assert_eq!(row.entries.len(), count);
        assert_eq!(row.quoted_entries.len(), count / 2);
        for (position, (key, value)) in row.entries.iter().enumerate() {
            assert_eq!(key, &format!("field.value{position}"));
            assert_eq!(
                value,
                &NodeValue::Primitive(JsonPrimitive::String(position.to_string()))
            );
            assert_eq!(
                row.quoted_entries.contains(&position),
                position.is_multiple_of(2)
            );
        }
    }

    #[test]
    fn pending_array_attachment_rejects_later_events_and_finalization() {
        let pending_builder = || {
            let mut builder = NodeBuilder::new(true);
            for event in [
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::StartObject,
                key("x"),
                prim_num(1.0),
            ] {
                builder.push(event).unwrap();
            }
            builder.begin_push(JsonStreamEvent::EndObject).unwrap();
            builder
        };
        let mut builder = pending_builder();
        for error in [
            builder.begin_push(JsonStreamEvent::EndArray).unwrap_err(),
            builder.push(prim("must not be attached")).unwrap_err(),
        ] {
            assert_eq!(
                error.to_string(),
                "Event stream error: Event materialization must finish before accepting another event"
            );
        }
        assert!(matches!(
            pending_builder().into_finalizer(),
            Err(ToonError::EventStream { message })
                if message == "Event materialization must finish before finalizing the document"
        ));
        assert_eq!(
            pending_builder().finish().unwrap_err().to_string(),
            "Event stream error: Event materialization must finish before finalizing the document"
        );
        while builder.step_pending().unwrap().is_none() {}
        builder.begin_push(JsonStreamEvent::EndArray).unwrap();
        assert_eq!(builder.step_pending().unwrap(), Some(()));
        assert_eq!(builder.step_pending().unwrap(), Some(()));
        assert_eq!(
            node_to_json(builder.finish().unwrap()),
            JsonValue::Array(vec![object(&[("x", JsonValue::from(1.0))])])
        );
    }

    #[test]
    fn resumable_nested_rows_preserve_duplicate_merges_and_quote_provenance() {
        let events = [
            JsonStreamEvent::StartArray { length: 2 },
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::StartObject,
            quoted_key("literal.path"),
            prim_num(1.0),
            key("record"),
            JsonStreamEvent::StartObject,
            quoted_key("x.dot"),
            prim_num(2.0),
            JsonStreamEvent::EndObject,
            key("record"),
            JsonStreamEvent::StartObject,
            key("y"),
            prim_num(3.0),
            JsonStreamEvent::EndObject,
            key("literal.path"),
            prim_num(4.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
            JsonStreamEvent::StartObject,
            key("after"),
            prim_num(5.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
        ];
        let mut builder = NodeBuilder::new(false);
        for event in events {
            builder.begin_push(event).unwrap();
            while builder.step_pending().unwrap().is_none() {}
        }
        let node = builder.finish().unwrap();
        let NodeValue::Array(outer) = &node else {
            panic!("outer array expected");
        };
        let NodeValue::Array(inner) = &outer[0] else {
            panic!("nested array expected");
        };
        let NodeValue::Object(row) = &inner[0] else {
            panic!("nested object row expected");
        };
        assert!(row.quoted_entries.is_empty());
        let NodeValue::Object(record) = &row.entries[1].1 else {
            panic!("merged record expected");
        };
        assert_eq!(record.quoted_entries, HashSet::from([0]));
        assert_eq!(
            node_to_json(node),
            JsonValue::Array(vec![
                JsonValue::Array(vec![object(&[
                    ("literal.path", JsonValue::from(4.0)),
                    (
                        "record",
                        object(&[("x.dot", JsonValue::from(2.0)), ("y", JsonValue::from(3.0))])
                    ),
                ])]),
                object(&[("after", JsonValue::from(5.0))]),
            ])
        );
    }

    #[test]
    fn resumable_safe_array_rows_keep_quoted_and_expandable_occurrences_distinct() {
        let events = [
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::StartObject,
            quoted_key("a.b"),
            prim_num(1.0),
            key("a.b"),
            prim_num(2.0),
            key("a"),
            JsonStreamEvent::StartObject,
            key("c"),
            prim_num(3.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
        ];
        for strict in [true, false] {
            let options = crate::options::resolve_decode_options(Some(crate::DecodeOptions {
                strict: Some(strict),
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            }));
            let mut builder = NodeBuilder::with_options(&options);
            for event in events.iter().cloned() {
                builder.begin_push(event).unwrap();
                while builder.step_pending().unwrap().is_none() {}
            }
            assert_eq!(
                node_to_json(builder.finish().unwrap()),
                JsonValue::Array(vec![object(&[
                    ("a.b", JsonValue::from(1.0)),
                    (
                        "a",
                        object(&[("b", JsonValue::from(2.0)), ("c", JsonValue::from(3.0))])
                    ),
                ])])
            );
        }
    }

    #[test]
    fn finalization_yields_between_entries_and_preserves_quotation() {
        let mut builder = NodeBuilder::new(true);
        builder.push(JsonStreamEvent::StartObject).unwrap();
        for position in 0..1_024 {
            builder
                .push(JsonStreamEvent::Key {
                    key: format!("field.{position}"),
                    was_quoted: position % 2 == 0,
                })
                .unwrap();
            builder
                .push(JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Bool(position % 2 == 0),
                })
                .unwrap();
        }
        builder.push(JsonStreamEvent::EndObject).unwrap();
        let mut finalizer = builder.into_finalizer().unwrap();
        for _ in 0..1_024 {
            assert!(
                finalizer.step().is_none(),
                "one step cannot traverse all entries"
            );
        }
        let NodeValue::Object(object) = finalizer.finish() else {
            panic!("object expected");
        };
        assert_eq!(object.entries.len(), 1_024);
        assert_eq!(object.quoted_entries.len(), 512);
        for (position, (key, value)) in object.entries.into_iter().enumerate() {
            assert_eq!(key, format!("field.{position}"));
            assert_eq!(
                value,
                NodeValue::Primitive(JsonPrimitive::Bool(position % 2 == 0))
            );
            assert_eq!(object.quoted_entries.contains(&position), position % 2 == 0);
        }
    }

    #[test]
    fn json_conversion_resumes_through_already_finalized_array_rows() {
        let input = NodeValue::Array(
            (0..1_024)
                .map(|position| {
                    NodeValue::Object(ObjectNode {
                        entries: vec![(
                            "id".into(),
                            NodeValue::Primitive(JsonPrimitive::String(position.to_string())),
                        )],
                        quoted_entries: HashSet::new(),
                    })
                })
                .collect(),
        );
        let mut converter = TreeConverter::new(input);
        for _ in 0..1_024 {
            assert!(converter.step().is_none());
        }
        assert_eq!(
            converter.finish(),
            JsonValue::Array(
                (0..1_024)
                    .map(|position| JsonValue::Object(vec![(
                        "id".into(),
                        position.to_string().into()
                    )]))
                    .collect()
            )
        );
    }

    /// The builder in strict mode, the default of every decoder.
    fn build_node_from_events(
        events: impl IntoIterator<Item = JsonStreamEvent>,
    ) -> Result<NodeValue> {
        super::build_node_from_events(events, true)
    }

    fn object_with(entries: Vec<JsonStreamEvent>) -> Vec<JsonStreamEvent> {
        let mut events = vec![JsonStreamEvent::StartObject];
        events.extend(entries);
        events.push(JsonStreamEvent::EndObject);
        events
    }

    #[test]
    fn repeated_key_is_an_error_in_strict_mode() {
        let events = object_with(vec![key("a"), prim_num(1.0), key("a"), prim_num(2.0)]);
        let err = build_node_from_events(events).unwrap_err();
        assert_eq!(err.to_string(), "Duplicate sibling key \"a\"");
    }

    #[test]
    fn repeated_object_keys_merge_deeply_in_both_modes() {
        let events = object_with(vec![
            key("a"),
            JsonStreamEvent::StartObject,
            key("x"),
            prim_num(1.0),
            JsonStreamEvent::EndObject,
            key("a"),
            JsonStreamEvent::StartObject,
            key("y"),
            prim_num(2.0),
            JsonStreamEvent::EndObject,
        ]);
        for strict in [true, false] {
            let root = super::build_node_from_events(events.clone(), strict).unwrap();
            assert_eq!(
                node_to_json(root),
                JsonValue::Object(vec![(
                    "a".to_string(),
                    JsonValue::Object(vec![
                        ("x".to_string(), JsonValue::from(1.0)),
                        ("y".to_string(), JsonValue::from(2.0)),
                    ]),
                )])
            );
        }
    }

    fn only_object_child(root: NodeValue, expected_key: &str) -> ObjectNode {
        let NodeValue::Object(mut root) = root else {
            panic!("expected an object root");
        };
        assert_eq!(root.entries.len(), 1);
        let (key, value) = root.entries.pop().unwrap();
        assert_eq!(key, expected_key);
        let NodeValue::Object(object) = value else {
            panic!("expected an object child");
        };
        object
    }

    #[test]
    fn two_wide_object_fragments_merge_in_source_order() {
        for strict in [true, false] {
            let mut builder = NodeBuilder::new(strict);
            builder.push(JsonStreamEvent::StartObject).unwrap();
            for fragment in 0..2 {
                builder.push(key("record")).unwrap();
                builder.push(JsonStreamEvent::StartObject).unwrap();
                for field in fragment * 10_000..(fragment + 1) * 10_000 {
                    builder
                        .push(JsonStreamEvent::Key {
                            key: format!("field_{field}"),
                            was_quoted: field % 3 == 0,
                        })
                        .unwrap();
                    builder.push(prim(&format!("value_{field}"))).unwrap();
                }
                builder.push(JsonStreamEvent::EndObject).unwrap();
            }
            builder.push(JsonStreamEvent::EndObject).unwrap();
            let record = only_object_child(builder.finish().unwrap(), "record");
            assert_eq!(record.entries.len(), 20_000);
            for (position, (key, value)) in record.entries.into_iter().enumerate() {
                assert_eq!(key, format!("field_{position}"));
                assert_eq!(
                    value,
                    NodeValue::Primitive(JsonPrimitive::String(format!("value_{position}")))
                );
                assert_eq!(record.quoted_entries.contains(&position), position % 3 == 0);
            }
        }
    }

    #[test]
    fn many_small_nested_fragments_retain_indexes_and_quote_positions() {
        for strict in [true, false] {
            let mut builder = NodeBuilder::new(strict);
            builder.push(JsonStreamEvent::StartObject).unwrap();
            for field in 0_usize..20_000 {
                builder.push(key("record")).unwrap();
                builder.push(JsonStreamEvent::StartObject).unwrap();
                builder.push(key("inner")).unwrap();
                builder.push(JsonStreamEvent::StartObject).unwrap();
                builder
                    .push(JsonStreamEvent::Key {
                        key: format!("field_{field}.literal"),
                        was_quoted: field.is_multiple_of(2),
                    })
                    .unwrap();
                builder.push(prim(&format!("value_{field}"))).unwrap();
                builder.push(JsonStreamEvent::EndObject).unwrap();
                builder.push(JsonStreamEvent::EndObject).unwrap();
            }
            builder.push(JsonStreamEvent::EndObject).unwrap();
            let record = only_object_child(builder.finish().unwrap(), "record");
            let inner = only_object_child(NodeValue::Object(record), "inner");
            assert_eq!(inner.entries.len(), 20_000);
            for (position, (key, value)) in inner.entries.into_iter().enumerate() {
                assert_eq!(key, format!("field_{position}.literal"));
                assert_eq!(
                    value,
                    NodeValue::Primitive(JsonPrimitive::String(format!("value_{position}")))
                );
                assert_eq!(
                    inner.quoted_entries.contains(&position),
                    position.is_multiple_of(2)
                );
            }
        }
    }

    #[test]
    fn nested_merges_preserve_first_positions_and_later_quote_provenance() {
        let events = object_with(vec![
            key("record"),
            JsonStreamEvent::StartObject,
            quoted_key("branch.dot"),
            JsonStreamEvent::StartObject,
            quoted_key("leaf.dot"),
            prim_num(1.0),
            key("kept"),
            prim_num(2.0),
            JsonStreamEvent::EndObject,
            key("untouched"),
            prim_num(9.0),
            JsonStreamEvent::EndObject,
            quoted_key("record"),
            JsonStreamEvent::StartObject,
            key("branch.dot"),
            JsonStreamEvent::StartObject,
            quoted_key("added.dot"),
            prim_num(3.0),
            key("leaf.dot"),
            prim_num(4.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndObject,
        ]);
        assert_eq!(
            super::build_node_from_events(events.clone(), true)
                .unwrap_err()
                .to_string(),
            "Duplicate sibling key \"leaf.dot\""
        );
        let NodeValue::Object(root) = super::build_node_from_events(events, false).unwrap() else {
            panic!("expected the object root");
        };
        assert_eq!(root.quoted_entries, HashSet::from([0]));
        let NodeValue::Object(record) = &root.entries[0].1 else {
            panic!("expected the merged record");
        };
        assert_eq!(
            record
                .entries
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["branch.dot", "untouched"]
        );
        assert!(record.quoted_entries.is_empty());
        let NodeValue::Object(branch) = &record.entries[0].1 else {
            panic!("expected the merged branch");
        };
        assert_eq!(
            branch
                .entries
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["leaf.dot", "kept", "added.dot"]
        );
        assert_eq!(branch.quoted_entries, HashSet::from([2]));
        assert_eq!(
            branch.entries[0].1,
            NodeValue::Primitive(JsonPrimitive::Number(4.0))
        );
        assert_eq!(
            branch.entries[1].1,
            NodeValue::Primitive(JsonPrimitive::Number(2.0))
        );
        assert_eq!(
            branch.entries[2].1,
            NodeValue::Primitive(JsonPrimitive::Number(3.0))
        );
    }

    #[test]
    fn lenient_type_replacements_start_fresh_objects_in_the_original_slot() {
        let events = object_with(vec![
            key("before"),
            prim_num(0.0),
            key("record"),
            JsonStreamEvent::StartObject,
            key("old"),
            prim_num(1.0),
            JsonStreamEvent::EndObject,
            key("after"),
            prim_num(2.0),
            key("record"),
            prim("scalar replacement"),
            key("record"),
            JsonStreamEvent::StartObject,
            key("new"),
            prim_num(3.0),
            JsonStreamEvent::EndObject,
            key("record"),
            JsonStreamEvent::StartObject,
            key("extra"),
            prim_num(4.0),
            JsonStreamEvent::EndObject,
        ]);
        assert!(super::build_node_from_events(events.clone(), true).is_err());
        assert_eq!(
            node_to_json(super::build_node_from_events(events, false).unwrap()),
            object(&[
                ("before", JsonValue::from(0.0)),
                (
                    "record",
                    object(&[
                        ("new", JsonValue::from(3.0)),
                        ("extra", JsonValue::from(4.0))
                    ])
                ),
                ("after", JsonValue::from(2.0)),
            ])
        );
    }

    #[test]
    fn late_merge_conflicts_stop_consuming_the_event_source() {
        let events = std::iter::once(JsonStreamEvent::StartObject)
            .chain((0..256).flat_map(|field| {
                [
                    key("record"),
                    JsonStreamEvent::StartObject,
                    key(&format!("field_{field}")),
                    prim("original"),
                    JsonStreamEvent::EndObject,
                ]
            }))
            .chain([
                key("record"),
                JsonStreamEvent::StartObject,
                key("field_128"),
                prim("conflicting"),
                JsonStreamEvent::EndObject,
            ])
            .chain(std::iter::from_fn(|| {
                panic!("read after duplicate conflict")
            }));
        assert_eq!(
            build_node_from_events(events).unwrap_err().to_string(),
            "Duplicate sibling key \"field_128\""
        );
    }

    #[test]
    fn safe_array_items_preserve_interleaved_occurrences_when_indexes_are_released() {
        let events = [
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::StartObject,
            key("a"),
            JsonStreamEvent::StartObject,
            key("x"),
            prim_num(1.0),
            JsonStreamEvent::EndObject,
            key("a.x"),
            prim_num(2.0),
            key("a"),
            JsonStreamEvent::StartObject,
            key("x"),
            prim_num(3.0),
            JsonStreamEvent::EndObject,
            quoted_key("a.x"),
            prim_num(4.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
        ];
        for strict in [true, false] {
            let options = crate::options::resolve_decode_options(Some(crate::DecodeOptions {
                strict: Some(strict),
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            }));
            let mut builder = NodeBuilder::with_options(&options);
            for event in events.iter().cloned() {
                builder.push(event).unwrap();
            }
            let result = builder.finish();
            if strict {
                assert!(result.is_err());
            } else {
                assert_eq!(
                    node_to_json(result.unwrap()),
                    JsonValue::Array(vec![object(&[
                        ("a", object(&[("x", JsonValue::from(3.0))])),
                        ("a.x", JsonValue::from(4.0)),
                    ])])
                );
            }
        }
    }

    #[test]
    fn object_merges_reach_the_supported_nesting_boundary() {
        let limit = crate::decode::decoders::MAX_NESTING_DEPTH;
        let mut builder = NodeBuilder::new(true);
        builder.push(JsonStreamEvent::StartObject).unwrap();
        for leaf in ["first", "second"] {
            for depth in 0..limit - 1 {
                builder
                    .push(key(if depth == 0 { "record" } else { "child" }))
                    .unwrap();
                builder.push(JsonStreamEvent::StartObject).unwrap();
            }
            builder.push(key(leaf)).unwrap();
            builder.push(prim(leaf)).unwrap();
            for _ in 0..limit - 1 {
                builder.push(JsonStreamEvent::EndObject).unwrap();
            }
        }
        builder.push(JsonStreamEvent::EndObject).unwrap();
        let mut node = builder.finish().unwrap();
        for depth in 0..limit - 1 {
            node = NodeValue::Object(only_object_child(
                node,
                if depth == 0 { "record" } else { "child" },
            ));
        }
        assert_eq!(
            node_to_json(node),
            object(&[
                ("first", JsonValue::from("first")),
                ("second", JsonValue::from("second"))
            ])
        );
    }

    #[test]
    fn repeated_key_is_last_write_wins_in_lenient_mode() {
        let events = object_with(vec![
            key("a"),
            prim_num(1.0),
            key("b"),
            prim_num(2.0),
            key("a"),
            prim_num(3.0),
        ]);
        let root = super::build_node_from_events(events, false).unwrap();
        let NodeValue::Object(obj) = root else {
            unreachable!("an object was built")
        };
        let keys: Vec<_> = obj.entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["a", "b"]);
        assert_eq!(
            obj.entries[0].1,
            NodeValue::Primitive(StringOrNumberOrBoolOrNull::Number(3.0))
        );
    }

    #[test]
    fn quoting_follows_the_entry_that_wins() {
        let events = object_with(vec![
            quoted_key("a.b"),
            prim_num(1.0),
            key("a.b"),
            prim_num(2.0),
        ]);
        let root = super::build_node_from_events(events, false).unwrap();
        let NodeValue::Object(obj) = root else {
            unreachable!("an object was built")
        };
        assert!(!obj.quoted_entries.contains(&0));
    }

    fn prim(v: &str) -> JsonStreamEvent {
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::String(v.to_string()),
        }
    }

    fn prim_num(n: f64) -> JsonStreamEvent {
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(n),
        }
    }

    fn key(k: &str) -> JsonStreamEvent {
        JsonStreamEvent::Key {
            key: k.to_string(),
            was_quoted: false,
        }
    }

    fn quoted_key(k: &str) -> JsonStreamEvent {
        JsonStreamEvent::Key {
            key: k.to_string(),
            was_quoted: true,
        }
    }

    #[test]
    fn build_root_primitive() {
        let root = build_node_from_events([prim_num(42.0)]).unwrap();
        assert!(matches!(
            root,
            NodeValue::Primitive(StringOrNumberOrBoolOrNull::Number(n)) if (n - 42.0).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn build_empty_object() {
        let root =
            build_node_from_events([JsonStreamEvent::StartObject, JsonStreamEvent::EndObject])
                .unwrap();
        if let NodeValue::Object(obj) = root {
            assert_eq!(obj.entries, [] as [(String, NodeValue); 0]);
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn build_empty_array() {
        let root = build_node_from_events([
            JsonStreamEvent::StartArray { length: 0 },
            JsonStreamEvent::EndArray,
        ])
        .unwrap();
        assert!(matches!(root, NodeValue::Array(items) if items.is_empty()));
    }

    #[test]
    fn build_object_with_primitive_entry() {
        let root = build_node_from_events([
            JsonStreamEvent::StartObject,
            key("name"),
            prim("Alice"),
            JsonStreamEvent::EndObject,
        ])
        .unwrap();
        if let NodeValue::Object(obj) = root {
            assert_eq!(obj.entries.len(), 1);
            assert_eq!(obj.entries[0].0, "name");
            assert!(!obj.quoted_entries.contains(&0));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn quoted_entries_are_tracked() {
        let root = build_node_from_events([
            JsonStreamEvent::StartObject,
            quoted_key("weird key"),
            prim("x"),
            JsonStreamEvent::EndObject,
        ])
        .unwrap();
        if let NodeValue::Object(obj) = root {
            assert!(obj.quoted_entries.contains(&0));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn nested_object_round_trips() {
        let root = build_node_from_events([
            JsonStreamEvent::StartObject,
            key("outer"),
            JsonStreamEvent::StartObject,
            key("inner"),
            prim_num(1.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndObject,
        ])
        .unwrap();
        if let NodeValue::Object(obj) = root {
            let (k, v) = &obj.entries[0];
            assert_eq!(k, "outer");
            assert!(matches!(v, NodeValue::Object(_)));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn array_in_object() {
        let root = build_node_from_events([
            JsonStreamEvent::StartObject,
            key("nums"),
            JsonStreamEvent::StartArray { length: 2 },
            prim_num(1.0),
            prim_num(2.0),
            JsonStreamEvent::EndArray,
            JsonStreamEvent::EndObject,
        ])
        .unwrap();
        if let NodeValue::Object(obj) = root {
            let (_, v) = &obj.entries[0];
            assert!(matches!(v, NodeValue::Array(items) if items.len() == 2));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn object_in_array() {
        let root = build_node_from_events([
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::StartObject,
            key("k"),
            prim_num(1.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
        ])
        .unwrap();
        if let NodeValue::Array(items) = root {
            assert!(matches!(&items[0], NodeValue::Object(_)));
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn unbalanced_end_object_errors() {
        let result = build_node_from_events([JsonStreamEvent::EndObject]);
        assert!(result.is_err());
    }

    #[test]
    fn unbalanced_end_array_errors() {
        let result = build_node_from_events([JsonStreamEvent::EndArray]);
        assert!(result.is_err());
    }

    #[test]
    fn mismatched_end_errors() {
        let result =
            build_node_from_events([JsonStreamEvent::StartObject, JsonStreamEvent::EndArray]);
        assert!(result.is_err());
    }

    #[test]
    fn key_outside_object_errors() {
        let result = build_node_from_events([key("dangling"), prim("x")]);
        assert!(result.is_err());
    }

    #[test]
    fn incomplete_stream_errors() {
        let result = build_node_from_events([JsonStreamEvent::StartObject]);
        assert!(result.is_err());
    }

    #[test]
    fn empty_stream_errors() {
        let result = build_node_from_events([]);
        assert!(result.is_err());
    }

    #[test]
    fn malformed_events_never_drop_keys_or_replace_the_root() {
        let cases = [
            vec![prim_num(1.0), prim_num(2.0)],
            vec![
                prim_num(1.0),
                JsonStreamEvent::StartObject,
                JsonStreamEvent::EndObject,
            ],
            vec![
                JsonStreamEvent::StartArray { length: 0 },
                JsonStreamEvent::EndArray,
                JsonStreamEvent::StartArray { length: 0 },
                JsonStreamEvent::EndArray,
            ],
            object_with(vec![key("lost"), key("kept"), prim_num(1.0)]),
            object_with(vec![key("missing")]),
            object_with(vec![
                JsonStreamEvent::StartObject,
                JsonStreamEvent::EndObject,
            ]),
            object_with(vec![
                JsonStreamEvent::StartArray { length: 0 },
                JsonStreamEvent::EndArray,
            ]),
            object_with(vec![
                key("a"),
                prim_num(1.0),
                JsonStreamEvent::StartObject,
                JsonStreamEvent::EndObject,
            ]),
        ];
        for strict in [true, false] {
            for events in &cases {
                assert!(
                    super::build_node_from_events(events.clone(), strict).is_err(),
                    "accepted malformed events: {events:?}, strict={strict}"
                );
            }
        }
    }

    #[test]
    fn fallible_builder_preserves_input_errors_and_stops_reading() {
        let events = [
            Ok(JsonStreamEvent::StartObject),
            Err(ToonError::message("read failed")),
        ]
        .into_iter()
        .chain(std::iter::from_fn(|| panic!("read after input failure")));
        let err = build_node_from_fallible_events(events, true).unwrap_err();
        assert_eq!(err.to_string(), "read failed");
    }

    #[test]
    fn event_builder_enforces_the_document_nesting_limit() {
        let limit = crate::decode::decoders::MAX_NESTING_DEPTH;
        for depth in [limit, limit + 1] {
            let events = std::iter::repeat_n(JsonStreamEvent::StartArray { length: 1 }, depth)
                .chain([prim_num(1.0)])
                .chain(std::iter::repeat_n(JsonStreamEvent::EndArray, depth));
            assert_eq!(build_node_from_events(events).is_ok(), depth == limit);
        }
    }

    #[test]
    fn event_builder_leaves_declared_lengths_to_decoder_strictness() {
        let events = [
            JsonStreamEvent::StartArray { length: 7 },
            prim_num(1.0),
            JsonStreamEvent::EndArray,
        ];
        let root = build_node_from_events(events).unwrap();
        assert_eq!(
            node_to_json(root),
            JsonValue::Array(vec![JsonValue::from(1.0)])
        );
    }

    #[test]
    fn primitive_in_object_without_key_errors() {
        let result = build_node_from_events([
            JsonStreamEvent::StartObject,
            prim("no-key"),
            JsonStreamEvent::EndObject,
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn node_to_json_preserves_structure() {
        let root = NodeValue::Object(ObjectNode {
            entries: vec![(
                "a".to_string(),
                NodeValue::Array(vec![NodeValue::Primitive(
                    StringOrNumberOrBoolOrNull::Number(1.0),
                )]),
            )],
            quoted_entries: HashSet::new(),
        });
        let json = node_to_json(root);
        if let JsonValue::Object(entries) = json {
            let (k, v) = &entries[0];
            assert_eq!(k, "a");
            assert!(matches!(v, JsonValue::Array(items) if items.len() == 1));
        } else {
            panic!("expected object");
        }
    }

    fn assert_safe_decode(input: &str, strict: bool, expected: &JsonValue) {
        let options = || crate::DecodeOptions {
            strict: Some(strict),
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        };
        assert_eq!(
            crate::try_decode(input, Some(options())).unwrap(),
            *expected,
            "string input: {input:?}, strict={strict}"
        );
        assert_eq!(
            crate::try_decode_from_lines(input.lines().map(str::to_owned), Some(options()),)
                .unwrap(),
            *expected,
            "line input: {input:?}, strict={strict}"
        );
        #[cfg(feature = "cli")]
        assert_eq!(
            crate::cli::conversion::decode_toon_lines(
                input.lines().map(|line| Ok(line.to_string())),
                Some(options()),
            )
            .unwrap(),
            *expected,
            "CLI reader input: {input:?}, strict={strict}"
        );
    }

    fn object(entries: &[(&str, JsonValue)]) -> JsonValue {
        JsonValue::Object(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_string(), value.clone()))
                .collect(),
        )
    }

    #[test]
    fn safe_expansion_keeps_quoted_and_unquoted_occurrences_distinct() {
        for strict in [true, false] {
            for reverse in [true, false] {
                let mut fields = ["\"a.b\": 1", "a.b: 2"];
                let mut entries = [
                    ("a.b", JsonValue::from(1.0)),
                    ("a", object(&[("b", JsonValue::from(2.0))])),
                ];
                if reverse {
                    fields.reverse();
                    entries.reverse();
                }
                let expected = object(&entries);
                assert_safe_decode(&fields.join("\n"), strict, &expected);
                assert_safe_decode(
                    &format!("parent:\n  {}", fields.join("\n  ")),
                    strict,
                    &object(&[("parent", expected.clone())]),
                );
                assert_safe_decode(
                    &format!("items[1]:\n  - {}", fields.join("\n    ")),
                    strict,
                    &object(&[("items", JsonValue::Array(vec![expected.clone()]))]),
                );
                assert_safe_decode(
                    &format!("parent:\n  {}\nparent:\n  {}", fields[0], fields[1]),
                    strict,
                    &object(&[("parent", expected)]),
                );
            }
        }
    }

    #[test]
    fn safe_expansion_keeps_quotation_on_array_headers_and_tabular_fields() {
        for strict in [true, false] {
            for reverse in [true, false] {
                let mut array_lines = ["\"a.b\"[1]: 1", "a.b[1]: 2"];
                let mut array_entries = [
                    ("a.b", JsonValue::Array(vec![JsonValue::from(1.0)])),
                    (
                        "a",
                        object(&[("b", JsonValue::Array(vec![JsonValue::from(2.0)]))]),
                    ),
                ];
                let mut row_entries = [
                    ("a.b", JsonValue::from(1.0)),
                    ("a", object(&[("b", JsonValue::from(2.0))])),
                ];
                let row_input = if reverse {
                    array_lines.reverse();
                    array_entries.reverse();
                    row_entries.reverse();
                    "items[1]{a.b,\"a.b\"}:\n  2,1"
                } else {
                    "items[1]{\"a.b\",a.b}:\n  1,2"
                };
                assert_safe_decode(&array_lines.join("\n"), strict, &object(&array_entries));
                assert_safe_decode(
                    row_input,
                    strict,
                    &object(&[("items", JsonValue::Array(vec![object(&row_entries)]))]),
                );
            }
        }
    }

    #[test]
    fn safe_expansion_resolves_interleaved_duplicates_in_source_order() {
        for (input, expected) in [
            ("a: 1\na.b: 2\na: 3", object(&[("a", JsonValue::from(3.0))])),
            (
                "a.b: 1\na: 2\na.b: 3",
                object(&[("a", object(&[("b", JsonValue::from(3.0))]))]),
            ),
            (
                "a:\n  b: 1\na.c: 2\na:\n  c: 3",
                object(&[(
                    "a",
                    object(&[("b", JsonValue::from(1.0)), ("c", JsonValue::from(3.0))]),
                )]),
            ),
        ] {
            assert_safe_decode(input, false, &expected);
            assert!(
                crate::try_decode(
                    input,
                    Some(crate::DecodeOptions {
                        strict: Some(true),
                        expand_paths: Some(ExpandPathsMode::Safe),
                        ..Default::default()
                    })
                )
                .is_err(),
                "strict mode must reject actual path conflicts: {input:?}"
            );
        }
    }

    #[test]
    fn safe_expansion_preserves_order_across_interleaved_object_merges() {
        let input = "a:\n  first: 1\nmiddle: true\na.second: 2\na:\n  third: 3\nlast: false";
        let expected = object(&[
            (
                "a",
                object(&[
                    ("first", JsonValue::from(1.0)),
                    ("second", JsonValue::from(2.0)),
                    ("third", JsonValue::from(3.0)),
                ]),
            ),
            ("middle", JsonValue::from(true)),
            ("last", JsonValue::from(false)),
        ]);
        for strict in [true, false] {
            assert_safe_decode(input, strict, &expected);
        }
    }
}
