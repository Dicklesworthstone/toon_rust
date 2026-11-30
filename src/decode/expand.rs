use std::collections::{HashMap, HashSet};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::decode::event_builder::{NodeValue, ObjectNode};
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

    fn into_node(self) -> ObjectNode {
        ObjectNode {
            entries: self
                .entries
                .into_iter()
                .map(|(key, value)| (key, value.into_node()))
                .collect(),
            // Quoted keys were already resolved while expanding each source object.
            quoted_entries: HashSet::new(),
        }
    }
}

impl ExpandedValue {
    fn into_node(self) -> NodeValue {
        match self {
            Self::Primitive(value) => NodeValue::Primitive(value),
            Self::Array(items) => {
                NodeValue::Array(items.into_iter().map(Self::into_node).collect())
            }
            Self::Object(object) => NodeValue::Object(object.into_node()),
        }
    }
}

/// Hard cap on recursion depth during path expansion. Protects against stack
/// overflow on pathologically nested TOON inputs (deeply nested arrays, deeply
/// nested objects, or dotted keys with thousands of segments).
const MAX_EXPAND_DEPTH: usize = 256;

fn depth_error() -> ToonError {
    ToonError::message(format!(
        "Path expansion exceeded maximum depth of {MAX_EXPAND_DEPTH}"
    ))
}

/// Expand dotted keys into nested objects (safe mode).
///
/// # Errors
///
/// Returns an error in strict mode when path expansion encounters a conflict,
/// or when recursion depth exceeds the hard limit.
pub fn expand_paths_safe(value: NodeValue, strict: bool) -> Result<NodeValue> {
    expand_paths_safe_inner(value, strict, 0, 0).map(ExpandedValue::into_node)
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

fn expand_paths_safe_inner(
    value: NodeValue,
    strict: bool,
    depth: usize,
    nesting: usize,
) -> Result<ExpandedValue> {
    if depth >= MAX_EXPAND_DEPTH {
        return Err(depth_error());
    }
    match value {
        NodeValue::Array(items) => {
            check_expanded_depth(nesting + 1)?;
            let mut expanded = Vec::with_capacity(items.len());
            for item in items {
                expanded.push(expand_paths_safe_inner(
                    item,
                    strict,
                    depth + 1,
                    nesting + 1,
                )?);
            }
            Ok(ExpandedValue::Array(expanded))
        }
        NodeValue::Object(obj) => {
            check_expanded_depth(nesting + 1)?;
            Ok(ExpandedValue::Object(expand_object(
                obj,
                strict,
                depth + 1,
                nesting + 1,
            )?))
        }
        NodeValue::Primitive(value) => Ok(ExpandedValue::Primitive(value)),
    }
}

fn expand_object(
    obj: ObjectNode,
    strict: bool,
    depth: usize,
    nesting: usize,
) -> Result<ExpandedObject> {
    if depth >= MAX_EXPAND_DEPTH {
        return Err(depth_error());
    }
    let quoted_entries = obj.quoted_entries;
    let mut expanded = ExpandedObject::new();

    for (position, (key, value)) in obj.entries.into_iter().enumerate() {
        let is_quoted = quoted_entries.contains(&position);

        if key.contains(DOT) && !is_quoted {
            let segments: Vec<&str> = key.split(DOT).collect();
            if segments
                .iter()
                .all(|segment| is_identifier_segment(segment))
            {
                // Preserve the recursion-limit error for an individually excessive path,
                // without constructing that path just to discover the limit at its end.
                if depth.saturating_add(segments.len()).saturating_add(1) >= MAX_EXPAND_DEPTH {
                    return Err(depth_error());
                }
                // The containing object already accounts for the first segment. Every
                // additional segment adds an object around the value, which itself may
                // contain further dotted paths, arrays, or empty containers.
                let child_nesting = nesting.saturating_add(segments.len() - 1);
                check_expanded_depth(child_nesting)?;
                let value = expand_paths_safe_inner(value, strict, depth + 1, child_nesting)?;
                insert_path_entries(&mut expanded, &segments, value, strict, depth + 1)?;
                continue;
            }
        }

        let value = expand_paths_safe_inner(value, strict, depth + 1, nesting)?;
        insert_literal_entry(&mut expanded, key, value, strict, depth + 1)?;
    }

    Ok(expanded)
}

fn insert_path_entries(
    target: &mut ExpandedObject,
    segments: &[&str],
    value: ExpandedValue,
    strict: bool,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_EXPAND_DEPTH {
        return Err(depth_error());
    }
    if segments.is_empty() {
        return Ok(());
    }

    if segments.len() == 1 {
        return insert_literal_entry(target, segments[0].to_string(), value, strict, depth + 1);
    }

    let key = segments[0];
    let position = if let Some(&position) = target.index.get(key) {
        let needs_object = !matches!(target.entries[position].1, ExpandedValue::Object(_));
        if needs_object {
            if strict {
                return Err(ToonError::message(format!(
                    "Path expansion conflict at segment \"{key}\": expected object but found {existing}",
                    existing = node_type_name(&target.entries[position].1)
                )));
            }
            target.entries[position].1 = ExpandedValue::Object(ExpandedObject::new());
        }
        position
    } else {
        target.push(
            key.to_string(),
            ExpandedValue::Object(ExpandedObject::new()),
        )
    };
    if let ExpandedValue::Object(object) = &mut target.entries[position].1 {
        insert_path_entries(object, &segments[1..], value, strict, depth + 1)?;
    }

    Ok(())
}

fn insert_literal_entry(
    target: &mut ExpandedObject,
    key: String,
    value: ExpandedValue,
    strict: bool,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_EXPAND_DEPTH {
        return Err(depth_error());
    }
    merge_entry(target, key, value, strict, depth)
}

fn merge_objects(
    target: &mut ExpandedObject,
    source: ExpandedObject,
    strict: bool,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_EXPAND_DEPTH {
        return Err(depth_error());
    }
    for (key, value) in source.entries {
        merge_entry(target, key, value, strict, depth)?;
    }
    Ok(())
}

/// Merge already expanded values by ownership. A later object can contribute keys to an
/// existing subtree without cloning that subtree or rebuilding its sibling index.
fn merge_entry(
    target: &mut ExpandedObject,
    key: String,
    value: ExpandedValue,
    strict: bool,
    depth: usize,
) -> Result<()> {
    if let Some(&position) = target.index.get(&key) {
        match (&mut target.entries[position].1, value) {
            (ExpandedValue::Object(existing), ExpandedValue::Object(source)) => {
                merge_objects(existing, source, strict, depth + 1)?;
            }
            (existing, later) if !strict => *existing = later,
            (existing, later) => {
                return Err(ToonError::message(format!(
                    "Path expansion conflict at key \"{key}\": cannot merge {left} with {right}",
                    left = node_type_name(existing),
                    right = node_type_name(&later)
                )));
            }
        }
    } else {
        target.push(key, value);
    }
    Ok(())
}

const fn node_type_name(value: &ExpandedValue) -> &'static str {
    match value {
        ExpandedValue::Primitive(_) => "primitive",
        ExpandedValue::Array(_) => "array",
        ExpandedValue::Object(_) => "object",
    }
}
