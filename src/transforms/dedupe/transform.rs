use std::{collections::HashMap, future::ready, num::NonZeroUsize, pin::Pin};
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
    key: FieldKey,
    value: CachedValue,
}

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
/// The tuples will each contain the field name, `TypeId`, and data as Bytes for
/// the corresponding field (in that order). Since the set of fields that might
/// go into `CacheEntries` is not known at startup, we must store the field names
/// as part of `CacheEntries`. Since Event objects store their field in alphabetic
/// order (as they are backed by a `BTreeMap`), and we build `CacheEntries` by
/// iterating over the fields of the incoming Events, we know that the
/// `CacheEntries` for 2 equivalent events will always contain the fields in the
/// same order.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheEntry {
    Match(Vec<Option<CachedValue>>),
    Ignore(Vec<CachedField>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FieldId(usize);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FieldKey {
    Id(FieldId),
    Path(OwnedTargetPath),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoBudget {
    Open { remaining: usize },
    Frozen,
}

impl MemoBudget {
    fn charge(&mut self, bytes: impl FnOnce() -> usize) -> bool {
        let Self::Open { remaining } = *self else {
            return false;
        };

        if let Some(remaining) = remaining.checked_sub(bytes()) {
            *self = Self::Open { remaining };
            true
        } else {
            *self = Self::Frozen;
            false
        }
    }
}

fn name_entry_bytes(field_name: &KeyString) -> usize {
    field_name.size_of() + size_of::<Option<FieldId>>()
}

fn path_entry_bytes(path: &OwnedTargetPath) -> usize {
    path.size_of() + size_of::<FieldId>()
}

#[derive(Clone)]
pub(crate) struct FieldIds {
    budget: MemoBudget,
    by_name: HashMap<KeyString, Option<FieldId>>,
    by_path: HashMap<OwnedTargetPath, FieldId>,
}

impl Default for FieldIds {
    fn default() -> Self {
        Self::new(MAX_FIELD_MEMO_BYTES)
    }
}

impl FieldIds {
    fn new(max_bytes: usize) -> Self {
        Self {
            budget: MemoBudget::Open {
                remaining: max_bytes,
            },
            by_name: HashMap::new(),
            by_path: HashMap::new(),
        }
    }

    fn get(&mut self, field_name: KeyString, ignore: &[OwnedTargetPath]) -> Option<FieldKey> {
        if let Some(&id) = self.by_name.get(&field_name) {
            return id.map(FieldKey::Id);
        }

        let path = field_name
            .parse::<OwnedTargetPath>()
            .ok()
            .filter(|parsed_field_name| !ignore.contains(parsed_field_name));
        let known_id = path
            .as_ref()
            .and_then(|path| self.by_path.get(path).copied());

        // Closure rather than a value to avoid computing the entry size if MemoBudget is frozen
        let entry_bytes = || {
            name_entry_bytes(&field_name)
                + path
                    .as_ref()
                    .filter(|_| known_id.is_none())
                    .map_or(0, path_entry_bytes)
        };

        if !self.budget.charge(entry_bytes) {
            return path.map(|path| known_id.map_or(FieldKey::Path(path), FieldKey::Id));
        }

        let id = known_id.or_else(|| {
            path.map(|path| {
                let id = FieldId(self.by_path.len());
                self.by_path.insert(path, id);
                id
            })
        });

        self.by_name.insert(field_name, id);
        id.map(FieldKey::Id)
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
                            ids.get(field_name, fields).map(|key| CachedField {
                                key,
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
    use vrl::{event_path, path::OwnedSegment};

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

    fn entry_bytes(field_name: &str) -> usize {
        name_entry_bytes(&field_name.into())
            + path_entry_bytes(&ConfigTargetPath::from(field_name).0)
    }

    fn retained_string_bytes(field_ids: &FieldIds) -> usize {
        let name_bytes: usize = field_ids.by_name.keys().map(KeyString::len).sum();
        let path_bytes: usize = field_ids
            .by_path
            .keys()
            .flat_map(|path| &path.path.segments)
            .map(|segment| match segment {
                OwnedSegment::Field(field) => field.len(),
                OwnedSegment::Index(_) => 0,
            })
            .sum();
        name_bytes + path_bytes
    }

    #[test]
    fn keys_new_paths_by_path_past_the_limit() {
        let mut field_ids = FieldIds::new(entry_bytes("x.y"));
        let b = ConfigTargetPath::from("b").0;
        assert_eq!(
            field_ids.get("x.y".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(
            field_ids.get("\"x\".\"y\"".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(
            field_ids.get("b".into(), &[]),
            Some(FieldKey::Path(b.clone()))
        );
        assert_eq!(field_ids.get("b".into(), &[]), Some(FieldKey::Path(b)));
        assert_eq!(
            field_ids.get("x.y".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(
            field_ids.get("c".into(), &[ConfigTargetPath::from("c").0]),
            None
        );
        assert_eq!(field_ids.get("\"x y".into(), &[]), None);
        assert_eq!(field_ids.by_name.len(), 1);
        assert_eq!(field_ids.budget, MemoBudget::Frozen);
    }

    #[test]
    fn stays_frozen_after_an_entry_that_does_not_fit() {
        let mut field_ids = FieldIds::new(entry_bytes("x.y") + entry_bytes("b"));
        let long = "l".repeat(64);
        assert_eq!(
            field_ids.get("x.y".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(
            field_ids.get(long.as_str().into(), &[]),
            Some(FieldKey::Path(ConfigTargetPath::from(long.as_str()).0))
        );
        assert_eq!(
            field_ids.get("b".into(), &[]),
            Some(FieldKey::Path(ConfigTargetPath::from("b").0))
        );
        assert_eq!(field_ids.by_name.len(), 1);
        assert_eq!(field_ids.budget, MemoBudget::Frozen);
    }

    #[test]
    fn caps_retained_bytes_for_long_field_names() {
        let mut field_ids = FieldIds::default();
        let names: Vec<String> = (0..300)
            .map(|i| format!("{i:03}{}", "n".repeat(64 * 1024)))
            .collect();
        let keys: Vec<_> = names
            .iter()
            .map(|name| field_ids.get(name.as_str().into(), &[]))
            .collect();

        assert!(retained_string_bytes(&field_ids) <= MAX_FIELD_MEMO_BYTES);
        assert!(field_ids.by_name.len() < names.len());
        assert_eq!(field_ids.budget, MemoBudget::Frozen);
        for (name, key) in names.iter().zip(keys) {
            assert_eq!(field_ids.get(name.as_str().into(), &[]), key);
        }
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
        }
    }
}
