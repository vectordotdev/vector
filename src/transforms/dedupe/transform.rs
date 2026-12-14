use std::{collections::HashMap, future::ready, num::NonZeroUsize, pin::Pin};
use vector_lib::internal_event::emit;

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
/// The tuples will each contain the field id, `TypeId`, and data as Bytes for
/// the corresponding field (in that order). Since the set of fields that might
/// go into `CacheEntries` is not known at startup, we must store the field ids
/// as part of `CacheEntries`. Since Event objects store their field in alphabetic
/// order (as they are backed by a `BTreeMap`), and we build `CacheEntries` by
/// iterating over the fields of the incoming Events, we know that the
/// `CacheEntries` for 2 equivalent events will always contain the fields in the
/// same order.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheEntry {
    Match(Vec<Option<(TypeId, Bytes)>>),
    Ignore(Vec<(usize, TypeId, Bytes)>),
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
                    if let Some(id) = field_ids.get(field_name, fields) {
                        entry.push((id, type_id_for_value(value), value.coerce_to_bytes()));
                    }
                }
            }

            CacheEntry::Ignore(entry)
        }
    }
}

/// Ids of the field names seen in ignore mode, so that each field name is parsed into a path and
/// checked against the ignore list once, instead of on every event.
#[derive(Clone, Default)]
pub(crate) struct FieldIds {
    /// Shortcut from each field name to its id, or `None` if the field is ignored or its name
    /// does not parse.
    by_name: HashMap<KeyString, Option<usize>>,
    /// Ids are assigned per path, not per name: a top-level key named `x"."y` and the nested
    /// field `x.y` both parse to the path `[x, y]`, so they must share one id.
    by_path: HashMap<OwnedTargetPath, usize>,
}

impl FieldIds {
    fn get(&mut self, field_name: KeyString, ignore: &[ConfigTargetPath]) -> Option<usize> {
        if let Some(&id) = self.by_name.get(&field_name) {
            return id;
        }
        let id = ConfigTargetPath::try_from(field_name.clone())
            .ok()
            .filter(|path| !ignore.contains(path))
            .map(|path| {
                let next_id = self.by_path.len();
                *self.by_path.entry(path.0).or_insert(next_id)
            });
        self.by_name.insert(field_name, id);
        id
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
        // The key `x"."y` is rendered as `"x"."y"`, which parses to the same path as `x.y`.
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

    /// Ignore mode cache entry as built before field ids, used as the reference.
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

    // Plain, dotted, quoted, bracketed, unicode, empty and spaced names, so that the rendered
    // field names take every quoting branch, some fail to parse, and some collide.
    const KEYS: &[&str] = &[
        "message", "host", "a.b", "a\"b", "a\".\"b", "[0]", "é", "", "x y", "n", "%m",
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

        // Two events get equal ignore mode cache entries if and only if their reference entries
        // are equal, and both keep the same fields.
        #[test]
        fn ignore_entries_match_reference(events in prop::collection::vec(event_strategy(), 1..12)) {
            let ignore: Vec<ConfigTargetPath> =
                IGNORE.iter().map(|p| ConfigTargetPath::from(*p)).collect();
            let fields = FieldMatchConfig::IgnoreFields(ignore.clone());
            let mut field_ids = FieldIds::default();
            // Build every entry twice, so that later entries come from known field names.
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
        }
    }
}
