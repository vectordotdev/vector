use std::{collections::HashMap, future::ready, num::NonZeroUsize, pin::Pin};
use vector_lib::internal_event::emit;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use lru::LruCache;
use vector_lib::lookup::lookup_v2::ConfigTargetPath;
use vrl::path::{OwnedSegment, OwnedTargetPath};

use super::common::FieldMatchConfig;
use crate::{
    event::{Event, KeyString, Value},
    internal_events::DedupeEventsDropped,
    transforms::TaskTransform,
};

#[derive(Clone)]
pub struct Dedupe {
    fields: FieldMatchConfig,
    field_ids: FieldIds,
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
    Match(Vec<Option<(TypeId, Bytes)>>),
    Ignore(Vec<(FieldKey, TypeId, Bytes)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FieldId(usize);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FieldKey {
    Id(FieldId),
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
            fields,
            field_ids: FieldIds::default(),
            cache: LruCache::new(num_entries),
        }
    }

    pub fn transform_one(&mut self, event: Event) -> Option<Event> {
        let cache_entry = build_cache_entry(&event, &self.fields, &mut self.field_ids);
        if self.cache.put(cache_entry, true).is_some() {
            emit(DedupeEventsDropped { count: 1 });
            None
        } else {
            Some(event)
        }
    }
}

/// Takes in an Event and returns a `CacheEntry` to place into the LRU cache
/// containing all relevant information for the fields that need matching
/// against according to the specified `FieldMatchConfig`.
pub(crate) fn build_cache_entry(
    event: &Event,
    fields: &FieldMatchConfig,
    field_ids: &mut FieldIds,
) -> CacheEntry {
    match &fields {
        FieldMatchConfig::MatchFields(fields) => {
            let mut entry = Vec::new();
            for field_name in fields {
                if let Some(value) = event.as_log().get(field_name) {
                    entry.push(Some((type_id_for_value(value), value.coerce_to_bytes())));
                } else {
                    entry.push(None);
                }
            }
            CacheEntry::Match(entry)
        }
        FieldMatchConfig::IgnoreFields(fields) => {
            let mut entry = Vec::new();

            if let Some(event_fields) = event.as_log().all_event_fields()
                && let Some(metadata_fields) = event.as_log().all_metadata_fields()
            {
                for (field_name, value) in event_fields.chain(metadata_fields) {
                    if let Some(key) = field_ids.get(field_name, fields) {
                        entry.push((key, type_id_for_value(value), value.coerce_to_bytes()));
                    }
                }
            }

            CacheEntry::Ignore(entry)
        }
    }
}

const MAX_FIELD_NAMES: usize = 4096;
const MAX_RETAINED_BYTES: usize = 1 << 20;

#[derive(Clone)]
pub(crate) struct FieldIds {
    max_names: usize,
    remaining_bytes: usize,
    by_name: HashMap<KeyString, Option<FieldId>>,
    by_path: HashMap<OwnedTargetPath, FieldId>,
}

impl Default for FieldIds {
    fn default() -> Self {
        Self::new(MAX_FIELD_NAMES, MAX_RETAINED_BYTES)
    }
}

impl FieldIds {
    fn new(max_names: usize, max_bytes: usize) -> Self {
        Self {
            max_names,
            remaining_bytes: max_bytes,
            by_name: HashMap::new(),
            by_path: HashMap::new(),
        }
    }

    fn get(&mut self, field_name: KeyString, ignore: &[ConfigTargetPath]) -> Option<FieldKey> {
        if let Some(&id) = self.by_name.get(&field_name) {
            return id.map(FieldKey::Id);
        }
        let path = match field_name.parse::<OwnedTargetPath>().map(ConfigTargetPath) {
            Ok(path) if !ignore.contains(&path) => Some(path.0),
            _ => None,
        };
        let known = path
            .as_ref()
            .and_then(|path| self.by_path.get(path).copied());
        let new_path_bytes = match (&path, known) {
            (Some(path), None) => path_bytes(path),
            _ => 0,
        };
        if !self.reserve(field_name.len() + new_path_bytes) {
            return path.map(|path| known.map_or(FieldKey::Path(path), FieldKey::Id));
        }
        let id = known.or_else(|| {
            path.map(|path| {
                let id = FieldId(self.by_path.len());
                self.by_path.insert(path, id);
                id
            })
        });
        self.by_name.insert(field_name, id);
        id.map(FieldKey::Id)
    }

    fn reserve(&mut self, bytes: usize) -> bool {
        if self.by_name.len() >= self.max_names
            || self.remaining_bytes == 0
            || bytes > self.remaining_bytes
        {
            self.remaining_bytes = 0;
            return false;
        }
        self.remaining_bytes -= bytes;
        true
    }
}

fn path_bytes(path: &OwnedTargetPath) -> usize {
    path.path
        .segments
        .iter()
        .map(|segment| match segment {
            OwnedSegment::Field(field) => size_of::<OwnedSegment>() + field.len(),
            OwnedSegment::Index(_) => size_of::<OwnedSegment>(),
        })
        .sum()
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

    #[test]
    fn keys_new_paths_by_path_past_the_limit() {
        let mut field_ids = FieldIds::new(1, MAX_RETAINED_BYTES);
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
            field_ids.get("c".into(), &[ConfigTargetPath::from("c")]),
            None
        );
        assert_eq!(field_ids.get("\"x y".into(), &[]), None);
        assert_eq!(field_ids.by_name.len(), 1);
        assert_eq!(field_ids.remaining_bytes, 0);
    }

    fn x_y_bytes() -> usize {
        "x.y".len() + path_bytes(&ConfigTargetPath::from("x.y").0)
    }

    #[test]
    fn refuses_names_past_the_byte_limit_and_stays_closed() {
        let mut field_ids = FieldIds::new(MAX_FIELD_NAMES, x_y_bytes() + 1);
        let c = ConfigTargetPath::from("c");
        assert_eq!(
            field_ids.get("x.y".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(
            field_ids.get("bb".into(), &[]),
            Some(FieldKey::Path(ConfigTargetPath::from("bb").0))
        );
        assert_eq!(field_ids.get("c".into(), &[c]), None);
        assert_eq!(field_ids.get("".into(), &[]), None);
        assert_eq!(
            field_ids.get("\"x\".\"y\"".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(field_ids.by_name.len(), 1);
        assert!(field_ids.by_name.contains_key("x.y"));
        assert_eq!(field_ids.remaining_bytes, 0);
    }

    #[test]
    fn accepts_a_name_that_fills_the_byte_limit() {
        let mut field_ids = FieldIds::new(MAX_FIELD_NAMES, x_y_bytes());
        assert_eq!(
            field_ids.get("x.y".into(), &[]),
            Some(FieldKey::Id(FieldId(0)))
        );
        assert_eq!(field_ids.get("".into(), &[]), None);
        assert_eq!(field_ids.by_name.len(), 1);
        assert_eq!(field_ids.remaining_bytes, 0);
    }

    fn retained_bytes(field_ids: &FieldIds) -> usize {
        field_ids.by_name.keys().map(KeyString::len).sum::<usize>()
            + field_ids.by_path.keys().map(path_bytes).sum::<usize>()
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
            max_names in 0usize..6,
            max_bytes in prop_oneof![Just(0usize), 1usize..160, Just(usize::MAX)],
        ) {
            let ignore: Vec<ConfigTargetPath> =
                IGNORE.iter().map(|p| ConfigTargetPath::from(*p)).collect();
            let fields = FieldMatchConfig::IgnoreFields(ignore.clone());
            let mut field_ids = FieldIds::new(max_names, max_bytes);
            let events: Vec<&Event> = events.iter().chain(&events).collect();
            let entries: Vec<CacheEntry> = events
                .iter()
                .map(|event| build_cache_entry(event, &fields, &mut field_ids))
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
            prop_assert!(field_ids.by_name.len() <= max_names);
            prop_assert!(field_ids.by_path.len() <= field_ids.by_name.len());
            prop_assert!(retained_bytes(&field_ids) <= max_bytes);
        }
    }
}
