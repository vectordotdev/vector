use std::{
    future::ready,
    hash::{BuildHasher, RandomState},
    num::NonZeroUsize,
    pin::Pin,
};
use vector_lib::{ByteSizeOf, internal_event::emit};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use lru::LruCache;
use vector_lib::lookup::lookup_v2::ConfigTargetPath;
use vrl::path::OwnedTargetPath;

use super::common::FieldMatchConfig;
use crate::{
    event::{Event, KeyString, Value},
    internal_events::DedupeEventsDropped,
    transforms::TaskTransform,
};

const MAX_FIELD_MEMO_BYTES: usize = 16 * 1024 * 1024;

type TypeId = u8;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct CachedValue {
    type_id: TypeId,
    bytes: Bytes,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct CachedField {
    id: FieldId,
    value: CachedValue,
}

/// A `CacheEntry` comes in two forms, depending on the `FieldMatchConfig` in use.
///
/// When matching fields, a `CacheEntry` contains a vector of optional
/// `CachedValue`s. Each element in the vector represents one field in the
/// corresponding `LogEvent`. Elements in the vector will correspond 1:1 (and in
/// order) to the fields specified in "fields.match". Each `CachedValue` stores
/// the `TypeId` for this field and the data as Bytes for the field. There is no need to store
/// the field name because the elements of the vector correspond 1:1 to
/// "fields.match", so there is never any ambiguity about what field is being
/// referred to. If a field from "fields.match" does not show up in an incoming
/// Event, the `CacheEntry` will have None in the correspond location in the
/// vector.
///
/// When ignoring fields, a `CacheEntry` contains a vector of `CachedField`s. Each
/// element in the vector represents one field in the corresponding `LogEvent`
/// and holds the `FieldId` of the field's path, its `TypeId`, and its data as
/// Bytes. Since the set of fields that might go into `CacheEntries` is not known
/// at startup, each entry must identify its fields: the `FieldId` is a 128-bit
/// keyed hash of the path, so two different paths share an id only on a hash
/// collision (about 1e-12 after 3e13 distinct paths). Since Event objects store
/// their field in alphabetic order (as they are backed by a `BTreeMap`), and we
/// build `CacheEntries` by iterating over the fields of the incoming Events, we
/// know that the `CacheEntries` for 2 equivalent events will always contain the
/// fields in the same order.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheEntry {
    Match(Vec<Option<CachedValue>>),
    Ignore(Vec<CachedField>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FieldId([u64; 2]);

/// `LruCache` overhead per entry: its node's `prev` and `next` pointers (2), and its map's
/// key and node pointers (2).
const LRU_ENTRY_OVERHEAD_BYTES: usize = (2 + 2) * size_of::<usize>();

fn name_entry_bytes(field_name: &KeyString) -> usize {
    field_name.size_of() + size_of::<Option<FieldId>>() + LRU_ENTRY_OVERHEAD_BYTES
}

#[derive(Clone)]
pub(crate) struct FieldIds {
    max_bytes: usize,
    used_bytes: usize,
    seed: RandomState,
    by_name: LruCache<KeyString, Option<FieldId>>,
}

impl Default for FieldIds {
    fn default() -> Self {
        Self::new(MAX_FIELD_MEMO_BYTES)
    }
}

impl FieldIds {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            seed: RandomState::new(),
            by_name: LruCache::unbounded(),
        }
    }

    fn get(&mut self, field_name: KeyString, ignore: &[OwnedTargetPath]) -> Option<FieldId> {
        if let Some(&id) = self.by_name.get(&field_name) {
            return id;
        }

        let id = field_name
            .parse::<OwnedTargetPath>()
            .ok()
            .filter(|parsed_field_name| !ignore.contains(parsed_field_name))
            .map(|path| {
                FieldId([
                    self.seed.hash_one((0u8, &path)),
                    self.seed.hash_one((1u8, &path)),
                ])
            });

        self.used_bytes += name_entry_bytes(&field_name);
        self.by_name.put(field_name, id);

        while self.used_bytes > self.max_bytes
            && let Some((evicted_name, _)) = self.by_name.pop_lru()
        {
            self.used_bytes -= name_entry_bytes(&evicted_name);
        }

        id
    }
}

#[derive(Clone)]
pub(crate) enum FieldMatcher {
    Match(Vec<ConfigTargetPath>),
    Ignore {
        fields: Vec<OwnedTargetPath>,
        ids: FieldIds,
    },
}

impl From<FieldMatchConfig> for FieldMatcher {
    fn from(value: FieldMatchConfig) -> Self {
        match value {
            FieldMatchConfig::MatchFields(fields) => Self::Match(fields),
            FieldMatchConfig::IgnoreFields(fields) => Self::Ignore {
                fields: fields.into_iter().map(|field| field.0).collect(),
                ids: FieldIds::default(),
            },
        }
    }
}

impl FieldMatcher {
    /// Takes in an Event and returns a `CacheEntry` to place into the LRU cache
    /// containing all relevant information for the fields that need matching
    /// against according to the specified `FieldMatchConfig`.
    pub(crate) fn build_cache_entry(&mut self, event: &Event) -> CacheEntry {
        match self {
            FieldMatcher::Match(fields) => CacheEntry::Match(
                fields
                    .iter()
                    .map(|field| {
                        event.as_log().get(field).map(|value| CachedValue {
                            type_id: type_id_for_value(value),
                            bytes: value.coerce_to_bytes(),
                        })
                    })
                    .collect(),
            ),
            FieldMatcher::Ignore { fields, ids } => CacheEntry::Ignore(
                if let Some(event_fields) = event.as_log().all_event_fields()
                    && let Some(metadata_fields) = event.as_log().all_metadata_fields()
                {
                    event_fields
                        .chain(metadata_fields)
                        .filter_map(|(field_name, value)| {
                            ids.get(field_name, fields).map(|id| CachedField {
                                id,
                                value: CachedValue {
                                    type_id: type_id_for_value(value),
                                    bytes: value.coerce_to_bytes(),
                                },
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            ),
        }
    }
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

#[derive(Clone)]
pub struct Dedupe {
    fields: FieldMatcher,
    cache: LruCache<CacheEntry, bool>,
}

impl Dedupe {
    #[must_use]
    pub fn new(num_entries: NonZeroUsize, fields: FieldMatchConfig) -> Self {
        Self {
            fields: fields.into(),
            cache: LruCache::new(num_entries),
        }
    }

    pub fn transform_one(&mut self, event: Event) -> Option<Event> {
        let cache_entry = self.fields.build_cache_entry(&event);
        if self.cache.put(cache_entry, true).is_some() {
            emit(DedupeEventsDropped { count: 1 });
            None
        } else {
            Some(event)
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

    #[test]
    fn dedupes_field_names_with_the_same_path() {
        let mut transform = Dedupe::new(
            NonZeroUsize::new(2).unwrap(),
            FieldMatchConfig::IgnoreFields(vec![]),
        );
        let mut quoted = LogEvent::default();
        quoted.insert(event_path!("x\".\"y"), 1);
        let mut nested = LogEvent::default();
        nested.insert(event_path!("x", "y"), 1);
        assert!(transform.transform_one(quoted.into()).is_some());
        assert!(transform.transform_one(nested.into()).is_none());
    }

    fn assert_accounted(field_ids: &FieldIds) {
        let name_bytes: usize = field_ids
            .by_name
            .iter()
            .map(|(name, _)| name_entry_bytes(name))
            .sum();
        assert_eq!(field_ids.used_bytes, name_bytes);
        assert!(field_ids.used_bytes <= field_ids.max_bytes);
    }

    #[test]
    fn keeps_the_id_of_an_evicted_name() {
        let mut field_ids = FieldIds::new(name_entry_bytes(&"x.y".into()));
        let id = field_ids.get("x.y".into(), &[]);
        assert!(id.is_some());
        assert_ne!(field_ids.get("b".into(), &[]), id);
        assert!(!field_ids.by_name.contains("x.y"));
        assert_eq!(field_ids.get("x.y".into(), &[]), id);
        assert_eq!(field_ids.get("\"x\".\"y\"".into(), &[]), id);
        assert_accounted(&field_ids);
    }

    #[test]
    fn skips_ignored_and_unparsable_field_names() {
        let mut field_ids = FieldIds::default();
        assert_eq!(
            field_ids.get("c".into(), &[ConfigTargetPath::from("c").0]),
            None
        );
        assert_eq!(field_ids.get("\"x y".into(), &[]), None);
        assert_eq!(field_ids.by_name.len(), 2);
        assert_accounted(&field_ids);
    }

    #[test]
    fn counts_the_entry_overhead_of_each_name() {
        let mut field_ids = FieldIds::new(1024);
        for name in 'a'..='z' {
            field_ids.get(name.to_string().as_str().into(), &[]);
        }
        let entry_bytes = size_of::<KeyString>()
            + size_of::<Option<FieldId>>()
            + LRU_ENTRY_OVERHEAD_BYTES
            + "a".len();
        assert_eq!(field_ids.by_name.len(), 26.min(1024 / entry_bytes));
        assert_accounted(&field_ids);
    }

    #[test]
    fn evicts_a_name_larger_than_the_budget() {
        let mut field_ids = FieldIds::new(name_entry_bytes(&"x.y".into()));
        let long = "l".repeat(64);
        let id = field_ids.get(long.as_str().into(), &[]);
        assert!(id.is_some());
        assert!(field_ids.by_name.is_empty());
        assert_eq!(field_ids.used_bytes, 0);
        assert_eq!(field_ids.get(long.as_str().into(), &[]), id);
    }

    #[test]
    fn caps_retained_bytes_for_long_field_names() {
        let mut field_ids = FieldIds::default();
        let names: Vec<String> = (0..300)
            .map(|i| format!("{i:03}{}", "n".repeat(64 * 1024)))
            .collect();
        for name in &names {
            field_ids.get(name.as_str().into(), &[]);
        }

        let name_bytes: usize = field_ids.by_name.iter().map(|(name, _)| name.len()).sum();
        assert!(name_bytes <= MAX_FIELD_MEMO_BYTES);
        assert!(field_ids.by_name.len() < names.len());
        assert!(field_ids.by_name.contains(names.last().unwrap().as_str()));
        assert_accounted(&field_ids);
    }

    fn reference_ignore_entry(
        event: &Event,
        ignore: &[ConfigTargetPath],
    ) -> Vec<(OwnedTargetPath, TypeId, Bytes)> {
        let log = event.as_log();
        let mut entry = Vec::new();
        if let Some(event_fields) = log.all_event_fields()
            && let Some(metadata_fields) = log.all_metadata_fields()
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

    const KEYS: &[&str] = &[
        "message", "host", "a", "a.b", "a\"b", "a\".\"b", "[0]", "é", "", "x y", "n", "%m",
    ];
    const IGNORE: &[&str] = &["host", "\"a.b\"", "n.c", "%n"];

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
                    prop::sample::select(vec!["b", "c", "d.e"]),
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

        #[test]
        fn ignore_entries_match_reference(
            events in prop::collection::vec(event_strategy(), 1..12),
            max_bytes in 0usize..1024,
        ) {
            let ignore: Vec<ConfigTargetPath> =
                IGNORE.iter().map(|p| ConfigTargetPath::from(*p)).collect();
            let mut matcher = FieldMatcher::Ignore {
                fields: ignore.iter().map(|path| path.0.clone()).collect(),
                ids: FieldIds::new(max_bytes),
            };
            let events: Vec<&Event> = events.iter().chain(&events).collect();
            let entries: Vec<CacheEntry> = events
                .iter()
                .map(|event| matcher.build_cache_entry(event))
                .collect();
            let expected: Vec<_> = events
                .iter()
                .map(|event| reference_ignore_entry(event, &ignore))
                .collect();
            for (i, j) in (0..entries.len()).flat_map(|i| (0..entries.len()).map(move |j| (i, j))) {
                prop_assert_eq!(entries[i] == entries[j], expected[i] == expected[j]);
            }
            for (entry, expected) in entries.iter().zip(&expected) {
                let CacheEntry::Ignore(entry) = entry else { unreachable!() };
                prop_assert_eq!(entry.len(), expected.len());
            }
            let FieldMatcher::Ignore { ids, .. } = &matcher else { unreachable!() };
            assert_accounted(ids);
        }
    }
}
