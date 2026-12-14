use std::{collections::HashMap, future::ready, num::NonZeroUsize, pin::Pin};
use vector_lib::internal_event::emit;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use lru::{DefaultHasher, LruCache};
use vector_lib::lookup::lookup_v2::ConfigTargetPath;
use vrl::path::OwnedTargetPath;

use super::common::FieldMatchConfig;
use crate::{
    event::{Event, KeyString, Value},
    internal_events::DedupeEventsDropped,
    transforms::TaskTransform,
};

/// Bound on each memo table of [`IgnoreFieldKeys`] (distinct field names, distinct paths).
const MAX_MEMO_FIELDS: usize = 4096;

#[derive(Clone)]
pub struct Dedupe {
    entry_builder: CacheEntryBuilder,
    cache: LruCache<CacheEntry, bool>,
}

type TypeId = u8;

/// A `CacheEntry` comes in two forms, depending on the `FieldMatchConfig` in use.
///
/// When matching fields, a `CacheEntry` contains a vector of optional 2-tuples.
/// Each element in the vector represents one field in the corresponding
/// `LogEvent`. Elements in the vector will correspond 1:1 (and in order) to the
/// fields specified in "fields.match". The tuples each store the `TypeId` for
/// this field and the data as Bytes for the field. There is no need to store
/// the field name because the elements of the vector correspond 1:1 to
/// "fields.match", so there is never any ambiguity about what field is being
/// referred to. If a field from "fields.match" does not show up in an incoming
/// Event, the `CacheEntry` will have None in the correspond location in the
/// vector.
///
/// When ignoring fields, a `CacheEntry` contains a vector of 3-tuples. Each
/// element in the vector represents one field in the corresponding `LogEvent`.
/// The tuples will each contain the field key, `TypeId`, and data as Bytes for
/// the corresponding field (in that order). Since the set of fields that might
/// go into `CacheEntries` is not known at startup, we must store the field keys
/// as part of `CacheEntries`. Since Event objects store their field in alphabetic
/// order (as they are backed by a `BTreeMap`), and we build `CacheEntries` by
/// iterating over the fields of the incoming Events, we know that the
/// `CacheEntries` for 2 equivalent events will always contain the fields in the
/// same order.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheEntry {
    Match(Vec<Option<(TypeId, Bytes)>>),
    Ignore(Vec<(FieldKey, TypeId, Bytes)>),
}

/// Identity of a field in an ignore mode `CacheEntry`.
///
/// A path first seen while the id table has room is always stored as `Id`, and a path first
/// seen after it is full is always stored as `Path`, so two keys are equal if and only if their
/// paths are equal.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum FieldKey {
    Id(u32),
    Path(OwnedTargetPath),
}

/// Assigns a unique number to each logical value type, treating strings as bytes.
const fn type_id_for_value(val: &Value) -> TypeId {
    match val {
        Value::Bytes(_) | Value::String(_) => 0,
        Value::Timestamp(_) => 1,
        Value::Integer(_) => 2,
        Value::Float(_) => 3,
        Value::Boolean(_) => 4,
        Value::Object(_) => 5,
        Value::Array(_) => 6,
        Value::Null => 7,
        Value::Regex(_) => 8,
    }
}

impl Dedupe {
    #[must_use]
    pub fn new(num_entries: NonZeroUsize, fields: FieldMatchConfig) -> Self {
        Self {
            entry_builder: CacheEntryBuilder::new(fields),
            cache: LruCache::new(num_entries),
        }
    }

    pub fn transform_one(&mut self, event: Event) -> Option<Event> {
        let cache_entry = self.entry_builder.build(&event);
        if self.cache.put(cache_entry, true).is_some() {
            emit(DedupeEventsDropped { count: 1 });
            None
        } else {
            Some(event)
        }
    }
}

/// Builds the `CacheEntry` to place into the LRU cache, containing all relevant
/// information for the fields that need matching against according to the
/// specified `FieldMatchConfig`.
#[derive(Clone)]
pub(crate) enum CacheEntryBuilder {
    Match(Vec<ConfigTargetPath>),
    Ignore(IgnoreFieldKeys),
}

impl CacheEntryBuilder {
    pub(crate) fn new(fields: FieldMatchConfig) -> Self {
        match fields {
            FieldMatchConfig::MatchFields(fields) => Self::Match(fields),
            FieldMatchConfig::IgnoreFields(fields) => {
                Self::Ignore(IgnoreFieldKeys::new(fields, MAX_MEMO_FIELDS))
            }
        }
    }

    pub(crate) fn build(&mut self, event: &Event) -> CacheEntry {
        match self {
            Self::Match(fields) => {
                let mut entry = Vec::new();
                for field_name in fields.iter() {
                    if let Some(value) = event.as_log().get(field_name) {
                        entry.push(Some((type_id_for_value(value), value.coerce_to_bytes())));
                    } else {
                        entry.push(None);
                    }
                }
                CacheEntry::Match(entry)
            }
            Self::Ignore(keys) => {
                let mut entry = Vec::new();

                if let Some(event_fields) = event.as_log().all_event_fields()
                    && let Some(metadata_fields) = event.as_log().all_metadata_fields()
                {
                    for (field_name, value) in event_fields.chain(metadata_fields) {
                        if let Some(key) = keys.get(field_name) {
                            entry.push((key, type_id_for_value(value), value.coerce_to_bytes()));
                        }
                    }
                }

                CacheEntry::Ignore(entry)
            }
        }
    }
}

/// Maps field names seen in ignore mode to their `FieldKey`.
///
/// Parsing each field name into a path, checking it against the ignore list and hashing the
/// full path in every cache entry is the dominant cost of ignore mode on wide events. Field
/// names repeat across events, so each one is parsed once and each distinct path is stored as
/// a small id. Both tables are bounded; past the bound, names are parsed on every event and
/// new paths are stored in full, so the result never depends on the bound.
#[derive(Clone)]
pub(crate) struct IgnoreFieldKeys {
    ignore: Vec<ConfigTargetPath>,
    /// Field name to its key, or `None` when the field is ignored or its name does not parse.
    keys: HashMap<KeyString, Option<FieldKey>, DefaultHasher>,
    /// Path to its id.
    ids: HashMap<OwnedTargetPath, u32, DefaultHasher>,
    max_fields: usize,
}

impl IgnoreFieldKeys {
    fn new(ignore: Vec<ConfigTargetPath>, max_fields: usize) -> Self {
        Self {
            ignore,
            keys: HashMap::default(),
            ids: HashMap::default(),
            max_fields,
        }
    }

    fn get(&mut self, field_name: KeyString) -> Option<FieldKey> {
        if let Some(key) = self.keys.get(&field_name) {
            return key.clone();
        }
        let key = self.resolve(field_name.clone());
        if self.keys.len() < self.max_fields {
            self.keys.insert(field_name, key.clone());
        }
        key
    }

    fn resolve(&mut self, field_name: KeyString) -> Option<FieldKey> {
        let path = ConfigTargetPath::try_from(field_name).ok()?;
        if self.ignore.contains(&path) {
            return None;
        }
        if let Some(&id) = self.ids.get(&path.0) {
            return Some(FieldKey::Id(id));
        }
        if self.ids.len() < self.max_fields {
            let id = u32::try_from(self.ids.len()).expect("bounded by max_fields");
            self.ids.insert(path.0, id);
            Some(FieldKey::Id(id))
        } else {
            Some(FieldKey::Path(path.0))
        }
    }
}

impl TaskTransform<Event> for Dedupe {
    fn transform(
        self: Box<Self>,
        task: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>>
    where
        Self: 'static,
    {
        let mut inner = self;
        Box::pin(task.filter_map(move |v| ready(inner.transform_one(v))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{LogEvent, ObjectMap};
    use proptest::prelude::*;
    use vrl::event_path;

    #[test]
    fn dedupes_strings_and_bytes() {
        for fields in [
            FieldMatchConfig::MatchFields(vec!["message".into()]),
            FieldMatchConfig::IgnoreFields(vec![]),
        ] {
            let mut transform = Dedupe::new(NonZeroUsize::new(2).unwrap(), fields);
            let mut event = Event::Log(LogEvent::default());
            event.as_mut_log().insert(event_path!("message"), "café");
            let mut duplicate = event.clone();
            duplicate
                .as_mut_log()
                .insert(event_path!("message"), Value::Bytes("café".into()));
            assert!(transform.transform_one(event).is_some());
            assert!(transform.transform_one(duplicate).is_none());
        }
    }

    /// The ignore mode cache entry before field keys were memoized, used as the reference.
    fn reference_ignore_entry(
        event: &Event,
        ignore: &[ConfigTargetPath],
    ) -> Vec<(OwnedTargetPath, TypeId, Bytes)> {
        let mut entry = Vec::new();
        if let Some(event_fields) = event.as_log().all_event_fields()
            && let Some(metadata_fields) = event.as_log().all_metadata_fields()
        {
            for (field_name, value) in event_fields.chain(metadata_fields) {
                if let Ok(path) = ConfigTargetPath::try_from(field_name)
                    && !ignore.contains(&path)
                {
                    entry.push((path.0, type_id_for_value(value), value.coerce_to_bytes()));
                }
            }
        }
        entry
    }

    // Plain, dotted, quoted, bracketed, unicode, empty and spaced names, so that the
    // stringified field names take every quoting branch and some fail to parse.
    const KEYS: &[&str] = &[
        "message", "host", "a.b", "a\"b", "[0]", "é", "", "x y", "n", "%m",
    ];
    const IGNORE: &[&str] = &["host", "\"a.b\"", "n.c", "%m2"];

    fn value_strategy() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::from("v")),
            Just(Value::Bytes("v".into())),
            Just(Value::from("w")),
            Just(Value::Integer(1)),
            Just(Value::Boolean(true)),
            Just(Value::Null),
        ];
        leaf.prop_recursive(2, 6, 3, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
                prop::collection::btree_map(
                    prop::sample::select(vec!["c", "d.e", "f"]),
                    inner,
                    0..3
                )
                .prop_map(|m| Value::Object(m.into_iter().map(|(k, v)| (k.into(), v)).collect())),
            ]
        })
    }

    fn object_strategy() -> impl Strategy<Value = ObjectMap> {
        prop::collection::btree_map(prop::sample::select(KEYS), value_strategy(), 0..5)
            .prop_map(|m| m.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    fn event_strategy() -> impl Strategy<Value = Event> {
        (object_strategy(), prop::option::of(object_strategy())).prop_map(|(fields, metadata)| {
            let mut log = LogEvent::from(fields);
            if let Some(metadata) = metadata {
                *log.metadata_mut().value_mut() = Value::Object(metadata);
            }
            Event::Log(log)
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        // Two events get equal ignore mode cache entries if and only if their reference entries
        // are equal, including with memo tables small enough to hit the bound.
        #[test]
        fn ignore_entries_match_reference(
            events in prop::collection::vec(event_strategy(), 1..12),
            max_fields in 0usize..6,
        ) {
            let ignore: Vec<ConfigTargetPath> =
                IGNORE.iter().map(|p| ConfigTargetPath::from(*p)).collect();
            let mut builder =
                CacheEntryBuilder::Ignore(IgnoreFieldKeys::new(ignore.clone(), max_fields));
            // Build every entry twice, so that later entries come from the memo.
            let entries: Vec<CacheEntry> = events
                .iter()
                .chain(events.iter())
                .map(|event| builder.build(event))
                .collect();
            let expected: Vec<_> = events
                .iter()
                .chain(events.iter())
                .map(|event| reference_ignore_entry(event, &ignore))
                .collect();
            for (i, j) in (0..entries.len()).flat_map(|i| (0..entries.len()).map(move |j| (i, j))) {
                prop_assert_eq!(entries[i] == entries[j], expected[i] == expected[j]);
            }
            // The same fields are kept.
            for (entry, expected) in entries.iter().zip(&expected) {
                let CacheEntry::Ignore(entry) = entry else { unreachable!() };
                prop_assert_eq!(entry.len(), expected.len());
            }
        }
    }
}
