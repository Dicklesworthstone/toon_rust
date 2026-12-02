use std::collections::{HashMap, HashSet};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::decode::event_builder::{
    IndexedEntries, NodeValue, TreeConverter, TreeParts, TreeSource,
};
use crate::error::{Result, ToonError};
use crate::shared::constants::DOT;
use crate::shared::validation::is_identifier_segment;

/// Preserve insertion order while locating existing path segments without scanning every
/// sibling. The index lives for the entire expansion, including merges into shared prefixes.
struct ExpandedObject {
    entries: Vec<(String, ExpandedValue)>,
    index: HashMap<String, usize>,
}

enum ExpandedValue {
    Primitive(crate::JsonPrimitive),
    Array(Vec<Self>),
    Object(ExpandedObject),
}

impl ExpandedObject {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn push(&mut self, key: String, value: ExpandedValue) -> usize {
        let position = self.entries.len();
        self.index.insert(key.clone(), position);
        self.entries.push((key, value));
        position
    }
}

impl TreeSource for ExpandedValue {
    type Output = NodeValue;
    type Items = std::vec::IntoIter<Self>;
    type Entries = IndexedEntries<Self>;

    fn into_parts(self) -> TreeParts<Self> {
        match self {
            Self::Primitive(value) => TreeParts::Ready(NodeValue::Primitive(value)),
            Self::Array(items) => TreeParts::Array(items.into_iter()),
            Self::Object(object) => TreeParts::Object {
                entries: IndexedEntries::new(object.entries, object.index),
                // Quoted keys were already resolved while expanding each source object.
                quoted_entries: HashSet::new(),
            },
        }
    }
}

/// Preserve the expansion-depth limit independently of the explicit traversal stack.
const MAX_EXPAND_DEPTH: usize = 256;

fn depth_error() -> ToonError {
    ToonError::message(format!(
        "Path expansion exceeded maximum depth of {MAX_EXPAND_DEPTH}"
    ))
}

/// Expand dotted keys into nested objects (safe mode).
///
/// Excessive or abandoned input subtrees are disposed of without recursive stack growth;
/// validation follows source order without a preliminary whole-tree traversal.
///
/// # Errors
///
/// Returns an error in strict mode when path expansion encounters a conflict,
/// or when recursion depth exceeds the hard limit.
pub fn expand_paths_safe(value: NodeValue, strict: bool) -> Result<NodeValue> {
    PathExpansion::new(value, strict).finish()
}

/// Check the expanded depth before constructing a subtree. Checking only the completed tree
/// was too late: nested dotted keys could build thousands of containers, overflowing the
/// stack while measuring or dropping that tree even though the source depth was valid.
fn check_expanded_depth(nesting: usize) -> Result<()> {
    if nesting > MAX_NESTING_DEPTH {
        return Err(ToonError::message(format!(
            "Nesting depth exceeds {MAX_NESTING_DEPTH} levels after path expansion"
        )));
    }
    Ok(())
}

/// Public callers can construct trees deeper than the parser permits. Keep every unvisited
/// subtree guarded until its own depth check runs, including siblings abandoned by an error.
struct NodeInput(Option<NodeValue>);

impl NodeInput {
    const fn new(value: NodeValue) -> Self {
        Self(Some(value))
    }

    const fn get(&self) -> &NodeValue {
        self.0
            .as_ref()
            .expect("expansion input has not been consumed")
    }

    const fn take(&mut self) -> NodeValue {
        self.0
            .take()
            .expect("expansion input has not been consumed")
    }
}

impl Drop for NodeInput {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            discard_input(value);
        }
    }
}

struct ArrayInput(std::vec::IntoIter<NodeValue>);

impl ArrayInput {
    fn next(&mut self) -> Option<NodeInput> {
        self.0.next().map(NodeInput::new)
    }
}

impl Drop for ArrayInput {
    fn drop(&mut self) {
        for value in self.0.by_ref() {
            discard_input(value);
        }
    }
}

enum InputChildren {
    Array(std::vec::IntoIter<NodeValue>),
    Object(std::vec::IntoIter<(String, NodeValue)>),
}

/// Retain ancestor iterators instead of recursively dropping children or collecting every
/// sibling into a second work list. Auxiliary storage depends on depth, not tree width.
fn discard_input(mut value: NodeValue) {
    let mut ancestors = Vec::new();
    loop {
        match value {
            NodeValue::Primitive(_) => {}
            NodeValue::Array(items) => {
                ancestors.push(InputChildren::Array(items.into_iter()));
            }
            NodeValue::Object(object) => {
                ancestors.push(InputChildren::Object(object.entries.into_iter()));
            }
        }
        loop {
            let next = match ancestors.last_mut() {
                Some(InputChildren::Array(items)) => items.next(),
                Some(InputChildren::Object(entries)) => entries.next().map(|(_, value)| value),
                None => return,
            };
            if let Some(next) = next {
                value = next;
                break;
            }
            // This iterator is exhausted, so releasing it cannot recursively drop a node.
            ancestors.pop();
        }
    }
}

struct ObjectInput {
    remaining: std::iter::Enumerate<std::vec::IntoIter<(String, NodeValue)>>,
    quoted_entries: HashSet<usize>,
    depth: usize,
    nesting: usize,
}

impl Drop for ObjectInput {
    fn drop(&mut self) {
        for (_, (_, value)) in self.remaining.by_ref() {
            discard_input(value);
        }
    }
}

enum EntryKey {
    Literal(String),
    Path { key: String, offset: usize },
}

enum ExpandTask {
    Value {
        value: NodeInput,
        depth: usize,
        nesting: usize,
    },
    Array {
        remaining: ArrayInput,
        items: Vec<ExpandedValue>,
        depth: usize,
        nesting: usize,
    },
    Object {
        input: ObjectInput,
        target: ExpandedObject,
    },
    InsertEntry {
        input: ObjectInput,
        target: ExpandedObject,
        key: EntryKey,
    },
    ContinueObject(ObjectInput),
    Insert {
        target: ExpandedObject,
        key: EntryKey,
        value: ExpandedValue,
        depth: usize,
    },
    RestoreObject {
        target: ExpandedObject,
        position: usize,
    },
    Merge {
        target: ExpandedObject,
        source: IndexedEntries<ExpandedValue>,
        depth: usize,
    },
    ContinueMerge {
        source: IndexedEntries<ExpandedValue>,
        depth: usize,
    },
    Discard(ExpandedValue),
    DiscardArray(std::vec::IntoIter<ExpandedValue>),
    DiscardObject(IndexedEntries<ExpandedValue>),
}

/// Expand one value, source entry, merge entry, or path segment per step. Continuations own
/// their subtrees, so no references into movable vectors survive a scheduler handoff.
pub(crate) struct PathExpansion {
    tasks: Vec<ExpandTask>,
    completed: Option<ExpandedValue>,
    converter: Option<TreeConverter<ExpandedValue>>,
    strict: bool,
}

impl PathExpansion {
    pub(crate) fn new(value: NodeValue, strict: bool) -> Self {
        Self::with_ancestors(value, strict, 0)
    }

    pub(crate) fn with_ancestors(value: NodeValue, strict: bool, ancestors: usize) -> Self {
        Self {
            tasks: vec![ExpandTask::Value {
                value: NodeInput::new(value),
                depth: ancestors,
                nesting: ancestors,
            }],
            completed: None,
            converter: None,
            strict,
        }
    }

    pub(crate) fn finish(mut self) -> Result<NodeValue> {
        loop {
            if let Some(value) = self.step()? {
                return Ok(value);
            }
        }
    }

    pub(crate) fn step(&mut self) -> Result<Option<NodeValue>> {
        if let Some(converter) = &mut self.converter {
            return Ok(converter.step());
        }
        let Some(task) = self.tasks.pop() else {
            self.converter = Some(TreeConverter::new(self.take_value()));
            return Ok(None);
        };
        match task {
            ExpandTask::Value {
                value,
                depth,
                nesting,
            } => self.visit(value, depth, nesting)?,
            ExpandTask::Array {
                remaining,
                items,
                depth,
                nesting,
            } => {
                self.advance_array(remaining, items, depth, nesting);
            }
            ExpandTask::Object { input, target } => self.advance_object(input, target)?,
            ExpandTask::InsertEntry { input, target, key } => {
                let depth = input.depth + 1;
                let value = self.take_value();
                self.tasks.push(ExpandTask::ContinueObject(input));
                self.tasks.push(ExpandTask::Insert {
                    target,
                    key,
                    value,
                    depth,
                });
            }
            ExpandTask::ContinueObject(input) => {
                let target = self.take_object();
                self.tasks.push(ExpandTask::Object { input, target });
            }
            ExpandTask::Insert {
                target,
                key,
                value,
                depth,
            } => {
                self.insert(target, key, value, depth)?;
            }
            ExpandTask::RestoreObject {
                mut target,
                position,
            } => {
                target.entries[position].1 = self.take_value();
                self.completed = Some(ExpandedValue::Object(target));
            }
            ExpandTask::Merge {
                target,
                source,
                depth,
            } => {
                self.advance_merge(target, source, depth)?;
            }
            ExpandTask::ContinueMerge { source, depth } => {
                let target = self.take_object();
                self.tasks.push(ExpandTask::Merge {
                    target,
                    source,
                    depth,
                });
            }
            ExpandTask::Discard(value) => match value {
                ExpandedValue::Primitive(_) => {}
                ExpandedValue::Array(items) => {
                    self.tasks.push(ExpandTask::DiscardArray(items.into_iter()));
                }
                ExpandedValue::Object(object) => {
                    self.tasks
                        .push(ExpandTask::DiscardObject(IndexedEntries::new(
                            object.entries,
                            object.index,
                        )));
                }
            },
            ExpandTask::DiscardArray(mut items) => {
                if let Some(value) = items.next() {
                    self.tasks.push(ExpandTask::DiscardArray(items));
                    self.tasks.push(ExpandTask::Discard(value));
                }
            }
            ExpandTask::DiscardObject(mut entries) => {
                if let Some((_, value)) = entries.next() {
                    self.tasks.push(ExpandTask::DiscardObject(entries));
                    self.tasks.push(ExpandTask::Discard(value));
                }
            }
        }
        Ok(None)
    }

    const fn take_value(&mut self) -> ExpandedValue {
        self.completed.take().expect("expansion child completed")
    }

    fn take_object(&mut self) -> ExpandedObject {
        let ExpandedValue::Object(object) = self.take_value() else {
            unreachable!("object insertion returns an object");
        };
        object
    }

    fn visit(&mut self, mut value: NodeInput, depth: usize, nesting: usize) -> Result<()> {
        if depth >= MAX_EXPAND_DEPTH {
            return Err(depth_error());
        }
        if matches!(value.get(), NodeValue::Array(_) | NodeValue::Object(_)) {
            check_expanded_depth(nesting + 1)?;
        }
        if matches!(value.get(), NodeValue::Object(_)) && depth + 1 >= MAX_EXPAND_DEPTH {
            return Err(depth_error());
        }
        match value.take() {
            NodeValue::Primitive(value) => {
                self.completed = Some(ExpandedValue::Primitive(value));
            }
            NodeValue::Array(items) => {
                let capacity = items.len();
                self.tasks.push(ExpandTask::Array {
                    remaining: ArrayInput(items.into_iter()),
                    items: Vec::with_capacity(capacity),
                    depth: depth + 1,
                    nesting: nesting + 1,
                });
            }
            NodeValue::Object(object) => {
                self.tasks.push(ExpandTask::Object {
                    input: ObjectInput {
                        remaining: object.entries.into_iter().enumerate(),
                        quoted_entries: object.quoted_entries,
                        depth: depth + 1,
                        nesting: nesting + 1,
                    },
                    target: ExpandedObject::new(),
                });
            }
        }
        Ok(())
    }

    fn advance_array(
        &mut self,
        mut remaining: ArrayInput,
        mut items: Vec<ExpandedValue>,
        depth: usize,
        nesting: usize,
    ) {
        if let Some(value) = self.completed.take() {
            items.push(value);
        }
        if let Some(value) = remaining.next() {
            self.tasks.push(ExpandTask::Array {
                remaining,
                items,
                depth,
                nesting,
            });
            self.tasks.push(ExpandTask::Value {
                value,
                depth,
                nesting,
            });
        } else {
            self.completed = Some(ExpandedValue::Array(items));
        }
    }

    fn advance_object(&mut self, mut input: ObjectInput, target: ExpandedObject) -> Result<()> {
        let Some((position, (key, value))) = input.remaining.next() else {
            self.completed = Some(ExpandedValue::Object(target));
            return Ok(());
        };
        let value = NodeInput::new(value);
        let (key, nesting) = prepare_key(
            key,
            input.quoted_entries.contains(&position),
            input.depth,
            input.nesting,
        )?;
        let depth = input.depth + 1;
        // Expand the incoming child before resolving prefix or merge conflicts, preserving
        // the reference's error precedence and source-order writes.
        self.tasks
            .push(ExpandTask::InsertEntry { input, target, key });
        self.tasks.push(ExpandTask::Value {
            value,
            depth,
            nesting,
        });
        Ok(())
    }

    fn insert(
        &mut self,
        target: ExpandedObject,
        key: EntryKey,
        value: ExpandedValue,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_EXPAND_DEPTH {
            return Err(depth_error());
        }
        match key {
            EntryKey::Literal(key) => self.insert_literal(target, key, value, depth),
            EntryKey::Path { key, offset } => {
                let Some(dot) = key[offset..].find(DOT) else {
                    self.tasks.push(ExpandTask::Insert {
                        target,
                        key: EntryKey::Literal(key[offset..].to_owned()),
                        value,
                        depth: depth + 1,
                    });
                    return Ok(());
                };
                self.insert_path_segment(target, key, offset..offset + dot, value, depth)
            }
        }
    }

    fn insert_path_segment(
        &mut self,
        mut target: ExpandedObject,
        key: String,
        segment: std::ops::Range<usize>,
        value: ExpandedValue,
        depth: usize,
    ) -> Result<()> {
        let name = &key[segment.clone()];
        let position = target.index.get(name).copied().unwrap_or_else(|| {
            target.push(
                name.to_owned(),
                ExpandedValue::Object(ExpandedObject::new()),
            )
        });
        let previous = std::mem::replace(&mut target.entries[position].1, empty_value());
        let child = match previous {
            ExpandedValue::Object(object) => object,
            previous if !self.strict => {
                // Destruction of a replaced array/object must not hide a full traversal in
                // an otherwise bounded insertion step.
                self.tasks.push(ExpandTask::Discard(previous));
                ExpandedObject::new()
            }
            previous => {
                return Err(ToonError::message(format!(
                    "Path expansion conflict at segment \"{name}\": expected object but found {existing}",
                    existing = node_type_name(&previous)
                )));
            }
        };
        self.tasks
            .push(ExpandTask::RestoreObject { target, position });
        self.tasks.push(ExpandTask::Insert {
            target: child,
            key: EntryKey::Path {
                key,
                offset: segment.end + 1,
            },
            value,
            depth: depth + 1,
        });
        Ok(())
    }

    fn insert_literal(
        &mut self,
        mut target: ExpandedObject,
        key: String,
        value: ExpandedValue,
        depth: usize,
    ) -> Result<()> {
        let Some(&position) = target.index.get(&key) else {
            target.push(key, value);
            self.completed = Some(ExpandedValue::Object(target));
            return Ok(());
        };
        let previous = std::mem::replace(&mut target.entries[position].1, empty_value());
        match (previous, value) {
            (ExpandedValue::Object(existing), ExpandedValue::Object(source)) => {
                self.tasks
                    .push(ExpandTask::RestoreObject { target, position });
                self.tasks.push(ExpandTask::Merge {
                    target: existing,
                    source: IndexedEntries::new(source.entries, source.index),
                    depth: depth + 1,
                });
            }
            (previous, value) if !self.strict => {
                target.entries[position].1 = value;
                self.completed = Some(ExpandedValue::Object(target));
                self.tasks.push(ExpandTask::Discard(previous));
            }
            (previous, value) => {
                return Err(ToonError::message(format!(
                    "Path expansion conflict at key \"{key}\": cannot merge {left} with {right}",
                    left = node_type_name(&previous),
                    right = node_type_name(&value)
                )));
            }
        }
        Ok(())
    }

    fn advance_merge(
        &mut self,
        target: ExpandedObject,
        mut source: IndexedEntries<ExpandedValue>,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_EXPAND_DEPTH {
            return Err(depth_error());
        }
        if let Some((key, value)) = source.next() {
            self.tasks.push(ExpandTask::ContinueMerge { source, depth });
            self.tasks.push(ExpandTask::Insert {
                target,
                key: EntryKey::Literal(key),
                value,
                depth,
            });
        } else {
            self.completed = Some(ExpandedValue::Object(target));
        }
        Ok(())
    }
}

const fn empty_value() -> ExpandedValue {
    ExpandedValue::Primitive(crate::JsonPrimitive::Null)
}

fn prepare_key(
    key: String,
    is_quoted: bool,
    depth: usize,
    nesting: usize,
) -> Result<(EntryKey, usize)> {
    if key.contains(DOT) && !is_quoted {
        // Validate before allocating segment metadata: even an invalid literal key can
        // contain millions of dots. A late invalid segment keeps the whole key literal.
        let segment_count = key.split(DOT).try_fold(0usize, |count, segment| {
            is_identifier_segment(segment).then_some(count + 1)
        });
        if let Some(segment_count) = segment_count {
            if depth.saturating_add(segment_count).saturating_add(1) >= MAX_EXPAND_DEPTH {
                return Err(depth_error());
            }
            let child_nesting = nesting.saturating_add(segment_count - 1);
            check_expanded_depth(child_nesting)?;
            // Retain the owned key and a byte cursor instead of allocating path-segment
            // metadata. Validation and hashing one key remain indivisible work units.
            return Ok((EntryKey::Path { key, offset: 0 }, child_nesting));
        }
    }
    Ok((EntryKey::Literal(key), nesting))
}

const fn node_type_name(value: &ExpandedValue) -> &'static str {
    match value {
        ExpandedValue::Primitive(_) => "primitive",
        ExpandedValue::Array(_) => "array",
        ExpandedValue::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonValue;
    use crate::decode::event_builder::{ObjectNode, node_to_json};
    use crate::options::{DecodeOptions, ExpandPathsMode};

    fn decode(input: &str, strict: bool) -> Result<JsonValue> {
        crate::try_decode(
            input,
            Some(DecodeOptions {
                strict: Some(strict),
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            }),
        )
    }

    fn object(entries: Vec<(String, NodeValue)>) -> NodeValue {
        NodeValue::Object(ObjectNode {
            entries,
            quoted_entries: HashSet::new(),
        })
    }

    #[derive(Clone, Copy)]
    enum NestedShape {
        Arrays,
        Objects,
        Mixed,
    }

    fn nested_input(depth: usize, shape: NestedShape) -> NodeValue {
        let mut value = NodeValue::Primitive(crate::JsonPrimitive::Bool(true));
        for level in 0..depth {
            value = if matches!(shape, NestedShape::Arrays)
                || matches!(shape, NestedShape::Mixed) && level.is_multiple_of(2)
            {
                NodeValue::Array(vec![value])
            } else {
                object(vec![("child".into(), value)])
            };
        }
        value
    }

    #[cfg(not(target_family = "wasm"))]
    fn assert_small_stack_subprocess(test_name: &str, check: impl FnOnce() + Send + 'static) {
        const CHILD_TEST: &str = "TOON_EXPANSION_DEEP_INPUT_TEST";
        let completed = format!("expansion subprocess completed: {test_name}");
        if std::env::var(CHILD_TEST).ok().as_deref() == Some(test_name) {
            std::thread::Builder::new()
                .stack_size(512 * 1024)
                .spawn(check)
                .unwrap()
                .join()
                .unwrap();
            println!("{completed}");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env(CHILD_TEST, test_name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{test_name} failed with {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&completed));
    }

    #[test]
    fn public_expansion_keeps_valid_depth_boundaries_and_values() {
        for shape in [
            NestedShape::Arrays,
            NestedShape::Objects,
            NestedShape::Mixed,
        ] {
            for strict in [true, false] {
                let value = nested_input(MAX_NESTING_DEPTH, shape);
                assert_eq!(expand_paths_safe(value.clone(), strict).unwrap(), value);
                assert_eq!(
                    expand_paths_safe(nested_input(MAX_NESTING_DEPTH + 1, shape), strict)
                        .unwrap_err()
                        .to_string(),
                    "Nesting depth exceeds 127 levels after path expansion"
                );
            }
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn deep_inputs_return_original_errors_and_dispose_unvisited_siblings() {
        assert_small_stack_subprocess(
            "decode::expand::tests::deep_inputs_return_original_errors_and_dispose_unvisited_siblings",
            || {
                for shape in [
                    NestedShape::Arrays,
                    NestedShape::Objects,
                    NestedShape::Mixed,
                ] {
                    assert_eq!(
                        expand_paths_safe(nested_input(20_000, shape), true)
                            .unwrap_err()
                            .to_string(),
                        "Nesting depth exceeds 127 levels after path expansion"
                    );
                }

                // The first conflict wins even though a later field is far too deep.
                let value = object(vec![
                    ("a".into(), NodeValue::Primitive(crate::JsonPrimitive::Null)),
                    (
                        "a.b".into(),
                        NodeValue::Primitive(crate::JsonPrimitive::Null),
                    ),
                    ("unvisited".into(), nested_input(20_000, NestedShape::Mixed)),
                ]);
                assert_eq!(
                    expand_paths_safe(value, true).unwrap_err().to_string(),
                    "Path expansion conflict at segment \"a\": expected object but found primitive"
                );

                // A key error must safely release its current child as well as later fields.
                let value = object(vec![
                    (
                        "part.".repeat(300) + "tail",
                        nested_input(20_000, NestedShape::Objects),
                    ),
                    (
                        "unvisited".into(),
                        nested_input(20_000, NestedShape::Arrays),
                    ),
                ]);
                assert_eq!(
                    expand_paths_safe(value, true).unwrap_err().to_string(),
                    "Path expansion exceeded maximum depth of 256"
                );

                // Both array and object continuations own unvisited deep siblings here.
                let value = NodeValue::Array(vec![
                    object(vec![
                        ("current".into(), nested_input(20_000, NestedShape::Arrays)),
                        ("later".into(), nested_input(20_000, NestedShape::Objects)),
                    ]),
                    nested_input(20_000, NestedShape::Mixed),
                ]);
                assert_eq!(
                    expand_paths_safe(value, false).unwrap_err().to_string(),
                    "Nesting depth exceeds 127 levels after path expansion"
                );
            },
        );
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn dropping_partial_expansion_disposes_all_unvisited_inputs() {
        assert_small_stack_subprocess(
            "decode::expand::tests::dropping_partial_expansion_disposes_all_unvisited_inputs",
            || {
                for steps in (0..8).chain([10, 64]) {
                    for array_root in [true, false] {
                        let first = nested_input(20_000, NestedShape::Mixed);
                        let second = nested_input(20_000, NestedShape::Objects);
                        let value = if array_root {
                            NodeValue::Array(vec![first, second])
                        } else {
                            object(vec![("first".into(), first), ("second".into(), second)])
                        };
                        let mut expansion = PathExpansion::new(value, true);
                        for _ in 0..steps {
                            assert!(expansion.step().unwrap().is_none());
                        }
                        drop(expansion);
                    }
                }
            },
        );
    }

    fn finish_expansion(mut expansion: PathExpansion) -> NodeValue {
        for _ in 0..100_000 {
            if let Some(value) = expansion.step().unwrap() {
                return value;
            }
        }
        panic!("expansion did not finish within the test's work bound");
    }

    #[test]
    fn wide_fragment_merges_are_resumable_and_keep_insertion_order() {
        let count = 1_024;
        let entries = |prefix: &str| {
            (0..count)
                .map(|position| {
                    (
                        format!("{prefix}{position}"),
                        NodeValue::Primitive(crate::JsonPrimitive::Bool(true)),
                    )
                })
                .collect()
        };
        let input = object(vec![
            ("root".into(), object(entries("first"))),
            ("root".into(), object(entries("later"))),
        ]);
        let mut expansion = PathExpansion::new(input, true);
        let mut reached_merge = false;
        for _ in 0..count * 20 {
            assert!(expansion.step().unwrap().is_none());
            if matches!(expansion.tasks.last(), Some(ExpandTask::Merge { source, .. })
                if source.size_hint().0 == count)
            {
                reached_merge = true;
                break;
            }
        }
        assert!(
            reached_merge,
            "the later object must merge into its earlier sibling"
        );
        for _ in 0..count {
            assert!(
                expansion.step().unwrap().is_none(),
                "merging cannot consume all siblings at once"
            );
        }
        assert!(expansion.converter.is_none());
        assert!(
            expansion.tasks.iter().any(|task| matches!(
                task,
                ExpandTask::Merge { source, .. } | ExpandTask::ContinueMerge { source, .. }
                    if source.size_hint().0 > 0
            )),
            "handoffs must occur before the wide merge finishes"
        );
        assert_eq!(
            node_to_json(finish_expansion(expansion)),
            JsonValue::Object(vec![(
                "root".into(),
                JsonValue::Object(
                    ["first", "later"]
                        .into_iter()
                        .flat_map(|prefix| {
                            (0..count)
                                .map(move |position| (format!("{prefix}{position}"), true.into()))
                        })
                        .collect()
                ),
            )])
        );
    }

    #[test]
    fn lenient_replacement_disposes_obsolete_array_items_incrementally() {
        let count = 1_024;
        let input = object(vec![
            (
                "value".into(),
                NodeValue::Array(
                    (0..count)
                        .map(|_| NodeValue::Primitive(crate::JsonPrimitive::String("old".into())))
                        .collect(),
                ),
            ),
            (
                "value".into(),
                NodeValue::Primitive(crate::JsonPrimitive::Bool(true)),
            ),
        ]);
        let mut expansion = PathExpansion::new(input, false);
        let mut reached_disposal = false;
        for _ in 0..count * 4 {
            assert!(expansion.step().unwrap().is_none());
            if matches!(expansion.tasks.last(), Some(ExpandTask::DiscardArray(items)) if items.len() == count)
            {
                reached_disposal = true;
                break;
            }
        }
        assert!(reached_disposal);
        for _ in 0..count {
            assert!(expansion.step().unwrap().is_none());
        }
        assert_eq!(
            node_to_json(finish_expansion(expansion)),
            JsonValue::Object(vec![("value".into(), true.into())])
        );
    }

    #[test]
    fn prefix_replacement_preserves_restored_paths_while_discarding_old_items() {
        let count = 512;
        let input = object(vec![
            (
                "a".into(),
                NodeValue::Array(
                    (0..count)
                        .map(|_| NodeValue::Primitive(crate::JsonPrimitive::String("old".into())))
                        .collect(),
                ),
            ),
            (
                "a.b.c".into(),
                NodeValue::Primitive(crate::JsonPrimitive::Bool(true)),
            ),
            (
                "a.b.d".into(),
                NodeValue::Primitive(crate::JsonPrimitive::Bool(false)),
            ),
            (
                "tail".into(),
                NodeValue::Primitive(crate::JsonPrimitive::Bool(true)),
            ),
        ]);
        assert_eq!(
            expand_paths_safe(input.clone(), true)
                .unwrap_err()
                .to_string(),
            "Path expansion conflict at segment \"a\": expected object but found array"
        );
        let mut expansion = PathExpansion::new(input, false);
        let mut reached_disposal = false;
        for _ in 0..count * 4 {
            assert!(expansion.step().unwrap().is_none());
            if matches!(expansion.tasks.last(), Some(ExpandTask::DiscardArray(items)) if items.len() == count)
            {
                reached_disposal = true;
                break;
            }
        }
        assert!(reached_disposal);
        for _ in 0..count {
            assert!(expansion.step().unwrap().is_none());
        }
        assert_eq!(
            node_to_json(finish_expansion(expansion)),
            JsonValue::Object(vec![
                (
                    "a".into(),
                    JsonValue::Object(vec![(
                        "b".into(),
                        JsonValue::Object(vec![
                            ("c".into(), true.into()),
                            ("d".into(), false.into()),
                        ])
                    ),])
                ),
                ("tail".into(), true.into()),
            ])
        );
    }

    #[test]
    fn child_conflicts_precede_prefix_conflicts_and_quoting_stays_per_occurrence() {
        assert_eq!(
            decode("a: 0\na.b:\n  x: 1\n  x: 2", true)
                .unwrap_err()
                .to_string(),
            "Path expansion conflict at key \"x\": cannot merge primitive with primitive"
        );
        assert_eq!(
            decode("\"a.b\": 1\na.b: 2\na:\n  c: 3\na.b: 4", false).unwrap(),
            JsonValue::Object(vec![
                ("a.b".into(), 1.0.into()),
                (
                    "a".into(),
                    JsonValue::Object(vec![("b".into(), 4.0.into()), ("c".into(), 3.0.into())])
                ),
            ])
        );
    }

    #[test]
    fn huge_invalid_paths_remain_literal_after_excessive_valid_prefixes() {
        let prefix = "part.".repeat(100_000);
        for key in [
            prefix.clone(),
            format!("{prefix}invalid-segment"),
            format!("{prefix}0"),
            format!(".{prefix}tail"),
        ] {
            let input = format!("{key}: true");
            for strict in [true, false] {
                let JsonValue::Object(entries) = decode(&input, strict).unwrap() else {
                    panic!("literal dotted key must remain an object field");
                };
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, key);
                assert_eq!(entries[0].1, JsonValue::from(true));
            }
        }
    }

    #[test]
    fn quoted_huge_path_stays_literal_and_unquoted_paths_keep_source_order() {
        let quoted_key = format!("{}last", "part.".repeat(100_000));
        let input = format!("\"{quoted_key}\": true\na.first: 1\nmiddle: false\na.last: 2");
        for strict in [true, false] {
            assert_eq!(
                decode(&input, strict).unwrap(),
                JsonValue::Object(vec![
                    (quoted_key.clone(), JsonValue::from(true)),
                    (
                        "a".into(),
                        JsonValue::Object(vec![
                            ("first".into(), JsonValue::from(1.0)),
                            ("last".into(), JsonValue::from(2.0)),
                        ]),
                    ),
                    ("middle".into(), JsonValue::from(false)),
                ])
            );
        }
    }

    #[test]
    fn path_limits_preserve_boundaries_and_error_precedence() {
        let maximum_key = format!("{}a", "a.".repeat(MAX_NESTING_DEPTH - 1));
        let mut expected = JsonValue::from(true);
        for _ in 0..MAX_NESTING_DEPTH {
            expected = JsonValue::Object(vec![("a".into(), expected)]);
        }
        for strict in [true, false] {
            assert_eq!(
                decode(&format!("{maximum_key}: true"), strict).unwrap(),
                expected
            );
            for (segments, message) in [
                (128, "Nesting depth exceeds 127 levels after path expansion"),
                (253, "Nesting depth exceeds 127 levels after path expansion"),
                (254, "Path expansion exceeded maximum depth of 256"),
                (100_000, "Path expansion exceeded maximum depth of 256"),
            ] {
                let key = format!("{}a", "a.".repeat(segments - 1));
                // The outer key's depth error takes precedence over an existing-prefix
                // conflict and over failures while expanding its child object.
                let input = format!("a: 0\n{key}:\n  x: 1\n  x: 2");
                assert_eq!(decode(&input, strict).unwrap_err().to_string(), message);
            }
        }
        assert_eq!(
            decode("a: 0\na.b: 1", true).unwrap_err().to_string(),
            "Path expansion conflict at segment \"a\": expected object but found primitive"
        );
        assert_eq!(
            decode("a: 0\na.b: 1", false).unwrap(),
            JsonValue::Object(vec![(
                "a".into(),
                JsonValue::Object(vec![("b".into(), JsonValue::from(1.0))]),
            )])
        );
    }
}
