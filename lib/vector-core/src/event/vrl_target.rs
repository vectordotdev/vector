use std::{
    borrow::Cow, collections::BTreeMap, convert::TryFrom, fmt, marker::PhantomData, num::NonZero,
};

use chrono::{DateTime, Utc};
use lookup::{OwnedTargetPath, OwnedValuePath, PathPrefix, lookup_v2::OwnedSegment};
use smallvec::SmallVec;
use vrl::{
    compiler::{ProgramInfo, SecretTarget, Target},
    prelude::Collection,
    value::{Kind, ObjectMap, Value},
};

use super::{
    Event, EventMetadata, LogEvent, Metric, MetricKind, MetricValue, TraceEvent,
    metric::{
        Bucket, MetricSketch, MetricTags, Quantile, Sample, StatisticKind, TagValue, TagValueSet,
    },
};
use crate::{
    config::{LogNamespace, log_schema},
    schema::Definition,
};

/// The fields that hold a metric's value, one per metric type.
///
/// These match the JSON encoding of metrics, which is what `vector tap` shows. Only the
/// field for the metric's current type is present; the others read as `null`.
const METRIC_VALUE_FIELDS: [&str; 7] = [
    "counter",
    "gauge",
    "set",
    "distribution",
    "aggregated_histogram",
    "aggregated_summary",
    "sketch",
];

/// The other fields of a metric, in the order that edits to them are checked.
const METRIC_FIELDS: [&str; 7] = [
    "name",
    "kind",
    "namespace",
    "timestamp",
    "interval_ms",
    "tags",
    "type",
];

/// How metric tags are exposed to VRL or Lua.
///
/// VRL accepts the same tag values in every mode: a string, `null` for a bare tag, or an array of
/// strings and nulls.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum MetricTagMode {
    /// Tags are exposed as single strings (last value wins for multi-value
    /// tags).
    #[default]
    Single,
    /// Tags are always exposed as arrays.
    Full,
    /// Tags are exposed using their underlying shape: single-value tags as
    /// strings, multi-value tags as arrays.
    ///
    /// A length-1 array is normalised to a single-value tag by the metric
    /// storage layer (`TagValueSet::Set` is never reduced below 2 elements),
    /// so an assignment like `.tags.region = ["us-east-1"]` round-trips as
    /// a scalar on the next read. Use `Full` to force array shape regardless
    /// of length.
    Auto,
}

/// An adapter to turn `Event`s into `vrl_lib::Target`s.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum VrlTarget {
    // `LogEvent` is essentially just a destructured `event::LogEvent`, but without the semantics
    // that `fields` must always be a `Map` variant.
    LogEvent(Value, EventMetadata),
    // The program edits `value`, a plain object. `metric` doesn't change until `into_events`
    // checks the edits.
    Metric {
        metric: Metric,
        value: Value,
        tag_mode: MetricTagMode,
        edits: MetricEdits,
    },
    Trace(Value, EventMetadata),
}

/// What a program changed in the object of a metric.
///
/// The object is built lazily, so a field that it doesn't have might be one that the program
/// never read. Only a field in `fields` can be missing because the program deleted it.
#[derive(Clone, Debug, Default)]
pub struct MetricEdits {
    /// Whether the program assigned or deleted anything in the event, including fields that
    /// metrics don't have.
    changed: bool,
    /// The top-level fields other than `tags` that the program assigned or deleted.
    fields: SmallVec<[&'static str; 4]>,
    tags: TagEdits,
    /// Whether the object got all the tags that the program sees, when it was built or since. After
    /// that, the tags aren't filled again, so that `.tags` stays deleted, for example by
    /// `del(.tags.host, compact: true)` on the last tag.
    tags_filled: bool,
}

/// What a program changed in the tags of a metric.
///
/// Unlike the other fields, the tags depend on how the program assigned them, because in `single`
/// mode, the program doesn't see every tag.
#[derive(Clone, Debug, Default)]
enum TagEdits {
    /// The program didn't change the tags.
    #[default]
    Unchanged,
    /// The program assigned or deleted these tags by name. The other tags stay as they are.
    Keys(Vec<String>),
    /// The program assigned or deleted `.tags`, or assigned `.` with different tags.
    All,
}

/// Whether a program assigns a path or deletes it.
///
/// The same path can have different effects: `.[0] = 1` replaces the object with an array, and
/// `del(.[0])` does nothing to an object.
#[derive(Clone, Copy)]
enum EditKind {
    Assign,
    Delete,
}

pub enum TargetEvents {
    One(Event),
    Logs(TargetIter<LogEvent>),
    Traces(TargetIter<TraceEvent>),
}

pub struct TargetIter<T> {
    iter: std::vec::IntoIter<Value>,
    metadata: EventMetadata,
    _marker: PhantomData<T>,
    log_namespace: LogNamespace,
}

fn create_log_event(value: Value, metadata: EventMetadata) -> LogEvent {
    let mut log = LogEvent::new_with_metadata(metadata);
    log.maybe_insert(log_schema().message_key_target_path(), value);
    log
}

impl Iterator for TargetIter<LogEvent> {
    type Item = Event;

    fn next(&mut self) -> Option<Self::Item> {
        self.iter.next().map(|v| {
            match self.log_namespace {
                LogNamespace::Legacy => match v {
                    value @ Value::Object(_) => LogEvent::from_parts(value, self.metadata.clone()),
                    value => create_log_event(value, self.metadata.clone()),
                },
                LogNamespace::Vector => LogEvent::from_parts(v, self.metadata.clone()),
            }
            .into()
        })
    }
}

impl Iterator for TargetIter<TraceEvent> {
    type Item = Event;

    fn next(&mut self) -> Option<Self::Item> {
        self.iter.next().map(|v| {
            match v {
                value @ Value::Object(_) => {
                    TraceEvent::from(LogEvent::from_parts(value, self.metadata.clone()))
                }
                value => TraceEvent::from(create_log_event(value, self.metadata.clone())),
            }
            .into()
        })
    }
}

impl VrlTarget {
    pub fn new(event: Event, info: &ProgramInfo, tag_mode: MetricTagMode) -> Self {
        match event {
            Event::Log(event) => {
                let (value, metadata) = event.into_parts();
                VrlTarget::LogEvent(value, metadata)
            }
            Event::Metric(metric) => {
                // We pre-generate [`Value`] types for the metric fields accessed in
                // the event. This allows us to then return references to those
                // values, even if the field is accessed more than once.
                let value = precompute_metric_value(&metric, info, tag_mode);
                let edits = MetricEdits {
                    tags_filled: value
                        .as_object()
                        .is_some_and(|value| value.contains_key("tags")),
                    ..MetricEdits::default()
                };

                VrlTarget::Metric {
                    metric,
                    value,
                    tag_mode,
                    edits,
                }
            }
            Event::Trace(event) => {
                let (fields, metadata) = event.into_parts();
                VrlTarget::Trace(Value::Object(fields), metadata)
            }
        }
    }

    /// Modifies a schema in the same way that the `into_events` function modifies the event
    pub fn modify_schema_definition_for_into_events(input: Definition) -> Definition {
        let log_namespaces = input.log_namespaces().clone();

        // both namespaces merge arrays, but only `Legacy` moves field definitions into a "message" field.
        let merged_arrays = merge_array_definitions(input);
        Definition::combine_log_namespaces(
            &log_namespaces,
            move_field_definitions_into_message(merged_arrays.clone()),
            merged_arrays,
        )
    }

    /// Turn the target back into events.
    ///
    /// This returns an iterator of events as one event can be turned into multiple by assigning an
    /// array to `.` in VRL.
    ///
    /// # Errors
    ///
    /// Returns an error if the program changed a metric in a way that doesn't make a valid metric.
    pub fn into_events(self, log_namespace: LogNamespace) -> Result<TargetEvents, String> {
        Ok(match self {
            VrlTarget::LogEvent(value, metadata) => match value {
                value @ Value::Object(_) => {
                    TargetEvents::One(LogEvent::from_parts(value, metadata).into())
                }

                Value::Array(values) => TargetEvents::Logs(TargetIter {
                    iter: values.into_iter(),
                    metadata,
                    _marker: PhantomData,
                    log_namespace,
                }),

                v => match log_namespace {
                    LogNamespace::Vector => {
                        TargetEvents::One(LogEvent::from_parts(v, metadata).into())
                    }
                    LogNamespace::Legacy => TargetEvents::One(create_log_event(v, metadata).into()),
                },
            },
            VrlTarget::Trace(value, mut metadata) => match value {
                value @ Value::Object(_) => {
                    let log = LogEvent::from_parts(value, metadata);
                    TargetEvents::One(TraceEvent::from(log).into())
                }

                Value::Array(values) => TargetEvents::Traces(TargetIter {
                    iter: values.into_iter(),
                    metadata,
                    _marker: PhantomData,
                    log_namespace,
                }),

                v => {
                    metadata.clear_trace_layout();
                    TargetEvents::One(create_log_event(v, metadata).into())
                }
            },
            VrlTarget::Metric {
                mut metric,
                value,
                edits,
                ..
            } => {
                // A program that only reads leaves the object as it was built from the metric.
                if edits.changed {
                    let changes = check_metric_edits(&metric, &value, &edits)
                        .map_err(|error| error.to_string())?;
                    apply_metric_changes(&mut metric, changes);
                }
                TargetEvents::One(Event::Metric(metric))
            }
        })
    }

    fn metadata(&self) -> &EventMetadata {
        match self {
            VrlTarget::LogEvent(_, metadata) | VrlTarget::Trace(_, metadata) => metadata,
            VrlTarget::Metric { metric, .. } => metric.metadata(),
        }
    }

    fn metadata_mut(&mut self) -> &mut EventMetadata {
        match self {
            VrlTarget::LogEvent(_, metadata) | VrlTarget::Trace(_, metadata) => metadata,
            VrlTarget::Metric { metric, .. } => metric.metadata_mut(),
        }
    }
}

/// If the VRL returns a value that is not an array (see [`merge_array_definitions`]),
/// or an object, that data is moved into the `message` field.
fn move_field_definitions_into_message(mut definition: Definition) -> Definition {
    let mut message = definition.event_kind().clone();
    message.remove_object();
    message.remove_array();

    if !message.is_never()
        && let Some(message_key) = log_schema().message_key()
    {
        // We need to add the given message type to a field called `message`
        // in the event.
        let message = Kind::object(Collection::from(BTreeMap::from([(
            message_key.to_string().into(),
            message,
        )])));

        definition.event_kind_mut().remove_bytes();
        definition.event_kind_mut().remove_integer();
        definition.event_kind_mut().remove_float();
        definition.event_kind_mut().remove_boolean();
        definition.event_kind_mut().remove_timestamp();
        definition.event_kind_mut().remove_regex();
        definition.event_kind_mut().remove_null();

        *definition.event_kind_mut() = definition.event_kind().union(message);
    }

    definition
}

/// If the transform returns an array, the elements of this array will be separated
/// out into it's individual elements and passed downstream.
///
/// The potential types that the transform can output are any of the arrays
/// elements or any non-array elements that are within the definition. All these
/// definitions need to be merged together.
fn merge_array_definitions(mut definition: Definition) -> Definition {
    if let Some(array) = definition.event_kind().as_array() {
        let array_kinds = array.reduced_kind();

        let kind = definition.event_kind_mut();
        kind.remove_array();
        *kind = kind.union(array_kinds);
    }

    definition
}

impl MetricEdits {
    /// Records that the program assigns or deletes `path`, which isn't `.`, before it does.
    ///
    /// A path under a field, such as `.tags.env` or `.gauge.value`, first fills in the field from
    /// the metric, so that the rest of the field stays as the program reads it.
    fn record(
        &mut self,
        path: &OwnedValuePath,
        kind: EditKind,
        metric: &Metric,
        tag_mode: MetricTagMode,
        object: &mut Value,
    ) {
        let Some(OwnedSegment::Field(field)) = path.segments.first() else {
            // An index at the top level, such as `.[0] = 1`, replaces the object with an array.
            if matches!(kind, EditKind::Assign) || object.contains(path) {
                self.record_root(None, metric, tag_mode, object);
            }
            return;
        };
        let field = metric_field_name(field);
        let tag = match (field, path.segments.get(1)) {
            (Some("tags"), Some(OwnedSegment::Field(tag))) => Some(tag),
            _ => None,
        };
        match (field, tag) {
            // Assigning one tag needs only that tag, which keeps edits on metrics with many tags
            // cheap. A deletion needs all of them, because `compact` removes `.tags` only if no
            // other tag is left.
            (_, Some(tag)) if matches!(kind, EditKind::Assign) => {
                self.fill_tags(Some(tag), metric, tag_mode, object);
            }
            (_, Some(_)) => self.fill_tags(None, metric, tag_mode, object),
            (Some(field), None) => self.fill(field, metric, tag_mode, object),
            (None, None) => {}
        }
        // Deleting a path that doesn't exist changes nothing. Deleting a tag still removes it, even
        // if the program can't see it, such as a bare tag in `single` mode.
        if matches!(kind, EditKind::Delete)
            && !(tag.is_some() && path.segments.len() == 2)
            && !object.contains(path)
        {
            return;
        }
        self.changed = true;
        match (field, tag) {
            (_, Some(tag)) => self.tags.add(tag),
            // `.tags` itself, or an index, which replaces the tags with an array.
            (Some("tags"), None) => self.tags = TagEdits::All,
            (Some(field), None) => {
                if !self.fields.contains(&field) {
                    self.fields.push(field);
                }
            }
            // The check fails at a field that metrics don't have.
            (None, None) => {}
        }
    }

    /// Records that the program replaces `.` with `new`, before it does. `None` stands for any
    /// other change to `.`, such as deleting it.
    ///
    /// Every field changes. The tags change only if `new` has other tags than the ones that the
    /// program sees, so that `. = merge(., {"name": "x"})` keeps the tags that `single` mode
    /// doesn't show.
    fn record_root(
        &mut self,
        new: Option<&Value>,
        metric: &Metric,
        tag_mode: MetricTagMode,
        object: &mut Value,
    ) {
        self.changed = true;
        for field in METRIC_FIELDS.into_iter().chain(METRIC_VALUE_FIELDS) {
            if field != "tags" && !self.fields.contains(&field) {
                self.fields.push(field);
            }
        }
        if let Some(new) = new {
            self.fill("tags", metric, tag_mode, object);
            let old_tags = object.as_object().and_then(|object| object.get("tags"));
            let new_tags = new.as_object().and_then(|new| new.get("tags"));
            let unchanged = match (old_tags, new_tags) {
                (Some(old), Some(new)) => same_value(old, new),
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                return;
            }
        }
        self.tags = TagEdits::All;
    }

    /// Fills in a field from the metric, so that the object holds the whole field as the program
    /// reads it. A field that the program already changed isn't filled again.
    fn fill(
        &mut self,
        field: &'static str,
        metric: &Metric,
        tag_mode: MetricTagMode,
        object: &mut Value,
    ) {
        if field == "tags" {
            self.fill_tags(None, metric, tag_mode, object);
            return;
        }
        let Value::Object(object) = object else {
            return;
        };
        if self.fields.contains(&field) {
            return;
        }
        // A value field might hold only the subfields that the program read, so it's filled again.
        // The program reads the other fields whole.
        if METRIC_VALUE_FIELDS.contains(&field) {
            object.remove(field);
        }
        insert_metric_field(object, metric, field, tag_mode);
    }

    /// Fills in the tags that the object doesn't have, or only the tag `only`, as the program reads
    /// them. The tags may be partly filled in, because assigning one tag fills only that tag.
    /// Tags that the program changed aren't filled again, and nothing is once all the tags are.
    fn fill_tags(
        &mut self,
        only: Option<&str>,
        metric: &Metric,
        tag_mode: MetricTagMode,
        object: &mut Value,
    ) {
        if self.tags_filled {
            return;
        }
        let edited: &[String] = match &self.tags {
            TagEdits::Unchanged => &[],
            TagEdits::Keys(names) => names,
            TagEdits::All => return,
        };
        let (Value::Object(object), Some(tags)) = (object, metric.tags()) else {
            return;
        };
        // An edit to one tag looks up only that tag, so its cost doesn't grow with the number of
        // tags.
        let only = if let Some(name) = only {
            let Some(values) = tags.0.get(name) else {
                return;
            };
            Some((name, values))
        } else {
            self.tags_filled = true;
            None
        };
        let Value::Object(filled) = object
            .entry("tags".into())
            .or_insert_with(|| Value::Object(ObjectMap::new()))
        else {
            return;
        };
        let mut fill = |name: &str, values: &TagValueSet| {
            if !edited.iter().any(|edited| edited == name)
                && !filled.contains_key(name)
                && let Some(value) = tag_to_vrl_value(values, tag_mode)
            {
                filled.insert(name.into(), value);
            }
        };
        match only {
            Some((name, values)) => fill(name, values),
            None => tags
                .iter_sets()
                .for_each(|(name, values)| fill(name, values)),
        }
    }
}

impl TagEdits {
    fn add(&mut self, tag: &str) {
        match self {
            TagEdits::Unchanged => *self = TagEdits::Keys(vec![tag.to_owned()]),
            TagEdits::Keys(tags) => {
                if !tags.iter().any(|name| name == tag) {
                    tags.push(tag.to_owned());
                }
            }
            TagEdits::All => {}
        }
    }
}

impl Target for VrlTarget {
    fn target_insert(&mut self, target_path: &OwnedTargetPath, value: Value) -> Result<(), String> {
        let path = &target_path.path;
        match target_path.prefix {
            PathPrefix::Event => match self {
                VrlTarget::LogEvent(log, _) | VrlTarget::Trace(log, _) => {
                    log.insert(path, value);
                    Ok(())
                }
                VrlTarget::Metric {
                    metric,
                    value: object,
                    tag_mode,
                    edits,
                } => {
                    if path.is_root() {
                        edits.record_root(Some(&value), metric, *tag_mode, object);
                    } else {
                        edits.record(path, EditKind::Assign, metric, *tag_mode, object);
                    }
                    object.insert(path, value);
                    Ok(())
                }
            },
            PathPrefix::Metadata => {
                self.metadata_mut()
                    .value_mut()
                    .insert(&target_path.path, value);
                Ok(())
            }
        }
    }

    fn target_get(&self, target_path: &OwnedTargetPath) -> Result<Option<&Value>, String> {
        match target_path.prefix {
            PathPrefix::Event => match self {
                VrlTarget::LogEvent(log, _) | VrlTarget::Trace(log, _) => {
                    Ok(log.get(&target_path.path))
                }
                VrlTarget::Metric { value, .. } => Ok(value.get(&target_path.path)),
            },
            PathPrefix::Metadata => Ok(self.metadata().value().get(&target_path.path)),
        }
    }

    fn target_get_mut(
        &mut self,
        target_path: &OwnedTargetPath,
    ) -> Result<Option<&mut Value>, String> {
        match target_path.prefix {
            PathPrefix::Event => match self {
                VrlTarget::LogEvent(log, _) | VrlTarget::Trace(log, _) => {
                    Ok(log.get_mut(&target_path.path))
                }
                // VRL doesn't call this, but a caller can change the value through the reference,
                // so it counts as an assignment.
                VrlTarget::Metric {
                    metric,
                    value: object,
                    tag_mode,
                    edits,
                } => {
                    let path = &target_path.path;
                    if path.is_root() {
                        // The caller can change any field, so each one is filled in and changes.
                        for field in METRIC_FIELDS.into_iter().chain(METRIC_VALUE_FIELDS) {
                            edits.fill(field, metric, *tag_mode, object);
                        }
                        edits.record_root(None, metric, *tag_mode, object);
                    } else {
                        edits.record(path, EditKind::Assign, metric, *tag_mode, object);
                    }
                    Ok(object.get_mut(path))
                }
            },
            PathPrefix::Metadata => Ok(self.metadata_mut().value_mut().get_mut(&target_path.path)),
        }
    }

    fn target_remove(
        &mut self,
        target_path: &OwnedTargetPath,
        compact: bool,
    ) -> Result<Option<vrl::value::Value>, String> {
        match target_path.prefix {
            PathPrefix::Event => match self {
                VrlTarget::LogEvent(log, _) | VrlTarget::Trace(log, _) => {
                    Ok(log.remove(&target_path.path, compact))
                }
                VrlTarget::Metric {
                    metric,
                    value: object,
                    tag_mode,
                    edits,
                } => {
                    let path = &target_path.path;
                    if path.is_root() {
                        edits.record_root(None, metric, *tag_mode, object);
                    } else {
                        edits.record(path, EditKind::Delete, metric, *tag_mode, object);
                    }
                    Ok(object.remove(path, compact))
                }
            },
            PathPrefix::Metadata => Ok(self
                .metadata_mut()
                .value_mut()
                .remove(&target_path.path, compact)),
        }
    }

    fn event_type(&self) -> Option<&'static str> {
        Some(match self {
            VrlTarget::LogEvent(..) => "log",
            VrlTarget::Metric { .. } => "metric",
            VrlTarget::Trace(..) => "trace",
        })
    }
}

impl SecretTarget for VrlTarget {
    fn get_secret(&self, key: &str) -> Option<&str> {
        self.metadata().secrets().get_secret(key)
    }

    fn insert_secret(&mut self, key: &str, value: &str) {
        self.metadata_mut().secrets_mut().insert_secret(key, value);
    }

    fn remove_secret(&mut self, key: &str) {
        self.metadata_mut().secrets_mut().remove_secret(key);
    }
}

/// Returns the name of a top-level field of a metric, or `None` if metrics don't have it.
fn metric_field_name(field: &str) -> Option<&'static str> {
    METRIC_FIELDS
        .into_iter()
        .chain(METRIC_VALUE_FIELDS)
        .find(|name| *name == field)
}

/// Returns a top-level field of a metric as the program reads it, or `None` if the metric doesn't
/// have it, such as `.counter` on a gauge.
fn metric_field_to_vrl_value(
    metric: &Metric,
    field: &str,
    tag_mode: MetricTagMode,
) -> Option<Value> {
    match field {
        "name" => Some(metric.name().into()),
        "kind" => Some(metric.kind().into()),
        "namespace" => metric.namespace().map(Into::into),
        "timestamp" => metric.timestamp().map(Into::into),
        "interval_ms" => metric.interval_ms().map(Into::into),
        "tags" => metric
            .tags()
            .cloned()
            .map(|tags| metric_tags_to_vrl_value(tags, tag_mode)),
        "type" => Some(metric.value().as_name().into()),
        field => (field == metric_value_field(metric.value()))
            .then(|| metric_value_to_vrl_value(metric.value())),
    }
}

/// Inserts a top-level field of a metric into the object, unless the object already has it.
fn insert_metric_field(
    object: &mut ObjectMap,
    metric: &Metric,
    field: &str,
    tag_mode: MetricTagMode,
) {
    if !object.contains_key(field)
        && let Some(value) = metric_field_to_vrl_value(metric, field, tag_mode)
    {
        object.insert(field.into(), value);
    }
}

fn tag_ref_to_vrl_value(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

fn tag_value_set_to_vrl_value(tag_set: &TagValueSet, tag_mode: MetricTagMode) -> Value {
    match tag_mode {
        MetricTagMode::Single => tag_set.as_single().map_or(Value::Null, Value::from),
        MetricTagMode::Full => Value::Array(tag_set.iter().map(tag_ref_to_vrl_value).collect()),
        // `Auto` keeps the underlying shape: a tag with exactly one value renders as a scalar
        // (string for `Value(_)`, null for `Bare`), and a tag with two or more values renders as
        // an array. The discriminator must be `len()` -- `as_single()` deliberately collapses
        // multi-value sets to their last value to support `Single`-mode semantics, which is the
        // opposite of what we want here.
        MetricTagMode::Auto => match tag_set.len() {
            1 => match tag_set.iter().next() {
                Some(Some(s)) => Value::from(s),
                _ => Value::Null,
            },
            _ => Value::Array(tag_set.iter().map(tag_ref_to_vrl_value).collect()),
        },
    }
}

/// Converts one tag as the program reads it. `single` leaves out a tag without a string value, such
/// as a bare tag.
fn tag_to_vrl_value(values: &TagValueSet, tag_mode: MetricTagMode) -> Option<Value> {
    match tag_mode {
        MetricTagMode::Single => values.as_single().map(Value::from),
        MetricTagMode::Full | MetricTagMode::Auto => {
            Some(tag_value_set_to_vrl_value(values, tag_mode))
        }
    }
}

fn metric_tags_to_vrl_value(tags: MetricTags, tag_mode: MetricTagMode) -> Value {
    match tag_mode {
        MetricTagMode::Single => tags
            .into_iter_single()
            .map(|(tag, value)| (tag.into(), value.into()))
            .collect::<ObjectMap>()
            .into(),
        MetricTagMode::Full | MetricTagMode::Auto => tags
            .iter_sets()
            .map(|(tag, tag_set)| (tag.into(), tag_value_set_to_vrl_value(tag_set, tag_mode)))
            .collect::<ObjectMap>()
            .into(),
    }
}

/// Returns the field that holds the value of a metric of this type.
const fn metric_value_field(value: &MetricValue) -> &'static str {
    match value {
        MetricValue::Counter { .. } => "counter",
        MetricValue::Gauge { .. } => "gauge",
        MetricValue::Set { .. } => "set",
        MetricValue::Distribution { .. } => "distribution",
        MetricValue::AggregatedHistogram { .. } => "aggregated_histogram",
        MetricValue::AggregatedSummary { .. } => "aggregated_summary",
        MetricValue::Sketch { .. } => "sketch",
    }
}

/// Converts a float for VRL.
///
/// VRL floats can't hold NaN, so NaN is exposed as the string `"NaN"`. This matches how NaN is
/// written in the JSON encoding of histogram buckets. Infinities are kept as floats.
fn metric_float_to_vrl_value(value: f64) -> Value {
    if value.is_nan() {
        Value::from("NaN")
    } else {
        Value::from_f64_or_zero(value)
    }
}

/// Converts an unsigned count for VRL.
///
/// VRL integers are signed 64-bit, so counts above `i64::MAX` are exposed as exact decimal
/// strings rather than being truncated or rounded to a float.
fn metric_count_to_vrl_value(count: u64) -> Value {
    i64::try_from(count).map_or_else(|_| Value::from(count.to_string()), Value::from)
}

fn optional_metric_float_to_vrl_value(value: Option<f64>) -> Value {
    value.map_or(Value::Null, metric_float_to_vrl_value)
}

fn sample_to_vrl_value(sample: &Sample) -> Value {
    ObjectMap::from([
        ("value".into(), metric_float_to_vrl_value(sample.value)),
        ("rate".into(), Value::from(i64::from(sample.rate))),
    ])
    .into()
}

fn bucket_to_vrl_value(bucket: &Bucket) -> Value {
    ObjectMap::from([
        (
            "upper_limit".into(),
            metric_float_to_vrl_value(bucket.upper_limit),
        ),
        ("count".into(), metric_count_to_vrl_value(bucket.count)),
    ])
    .into()
}

fn quantile_to_vrl_value(quantile: &Quantile) -> Value {
    ObjectMap::from([
        (
            "quantile".into(),
            metric_float_to_vrl_value(quantile.quantile),
        ),
        ("value".into(), metric_float_to_vrl_value(quantile.value)),
    ])
    .into()
}

/// Converts a metric's value to the object VRL reads under the field for its type.
fn metric_value_to_vrl_value(value: &MetricValue) -> Value {
    metric_value_subfields_to_vrl_value(value, |_| true).into()
}

/// Converts the subfields of a metric's value that `wanted` accepts, and leaves out the rest.
///
/// Whole-value reads, such as `get!(.aggregated_histogram, ["count"])`, and subfield reads, such
/// as `.aggregated_histogram.count`, both use this function, so they can't disagree on which
/// subfields exist. Only wanted subfields are converted, so reading `count` doesn't convert the
/// buckets. A missing subfield, like the sum of a histogram that doesn't have one, is left out.
fn metric_value_subfields_to_vrl_value(
    value: &MetricValue,
    wanted: impl Fn(&str) -> bool,
) -> ObjectMap {
    let mut map = ObjectMap::new();
    let wanted = &wanted;
    match value {
        MetricValue::Counter { value } | MetricValue::Gauge { value } => {
            insert_if_wanted(&mut map, wanted, "value", || {
                metric_float_to_vrl_value(*value)
            });
        }
        MetricValue::Set { values } => {
            insert_if_wanted(&mut map, wanted, "values", || {
                Value::Array(values.iter().map(|value| value.as_str().into()).collect())
            });
        }
        MetricValue::Distribution { samples, statistic } => {
            insert_if_wanted(&mut map, wanted, "samples", || {
                Value::Array(samples.iter().map(sample_to_vrl_value).collect())
            });
            insert_if_wanted(&mut map, wanted, "statistic", || {
                match statistic {
                    StatisticKind::Histogram => "histogram",
                    StatisticKind::Summary => "summary",
                }
                .into()
            });
        }
        MetricValue::AggregatedHistogram {
            buckets,
            count,
            sum,
        } => {
            insert_if_wanted(&mut map, wanted, "buckets", || {
                Value::Array(buckets.iter().map(bucket_to_vrl_value).collect())
            });
            insert_if_wanted(&mut map, wanted, "count", || {
                metric_count_to_vrl_value(*count)
            });
            // Like the JSON encoding, a missing sum is left out, so `exists` can tell it apart
            // from a sum of zero.
            if let Some(sum) = sum {
                insert_if_wanted(&mut map, wanted, "sum", || metric_float_to_vrl_value(*sum));
            }
        }
        MetricValue::AggregatedSummary {
            quantiles,
            count,
            sum,
        } => {
            insert_if_wanted(&mut map, wanted, "quantiles", || {
                Value::Array(quantiles.iter().map(quantile_to_vrl_value).collect())
            });
            insert_if_wanted(&mut map, wanted, "count", || {
                metric_count_to_vrl_value(*count)
            });
            insert_if_wanted(&mut map, wanted, "sum", || metric_float_to_vrl_value(*sum));
        }
        // Only summary statistics are exposed. The bins are an internal representation and
        // shouldn't become part of the VRL interface.
        MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(sketch),
        } => {
            insert_if_wanted(&mut map, wanted, "count", || {
                Value::from(i64::from(sketch.count()))
            });
            insert_if_wanted(&mut map, wanted, "min", || {
                optional_metric_float_to_vrl_value(sketch.min())
            });
            insert_if_wanted(&mut map, wanted, "max", || {
                optional_metric_float_to_vrl_value(sketch.max())
            });
            insert_if_wanted(&mut map, wanted, "sum", || {
                optional_metric_float_to_vrl_value(sketch.sum())
            });
            insert_if_wanted(&mut map, wanted, "avg", || {
                optional_metric_float_to_vrl_value(sketch.avg())
            });
        }
    }
    map
}

/// Inserts a subfield if `wanted` accepts it. The value is only converted then.
fn insert_if_wanted(
    map: &mut ObjectMap,
    wanted: &impl Fn(&str) -> bool,
    subfield: &str,
    convert: impl FnOnce() -> Value,
) {
    if wanted(subfield) {
        map.insert(subfield.into(), convert());
    }
}

/// The changes that a program made to a metric, after they were checked.
#[allow(
    clippy::option_option,
    reason = "`Some(None)` removes an optional field"
)]
struct MetricChanges {
    name: Option<String>,
    kind: Option<MetricKind>,
    namespace: Option<Option<String>>,
    timestamp: Option<Option<DateTime<Utc>>>,
    interval_ms: Option<Option<NonZero<u32>>>,
    tags: TagChanges,
    /// The new value, possibly of another type.
    value: Option<MetricValue>,
}

/// The changes that a program made to the tags of a metric.
enum TagChanges {
    Unchanged,
    /// The tags to set, or to remove if the value is `None`. The other tags stay as they are.
    Keys(Vec<(String, Option<TagValueSet>)>),
    /// The new tags, or `None` to remove every tag.
    All(Option<MetricTags>),
}

/// Why the object that a program left isn't a valid metric.
#[derive(Debug)]
struct MetricEditError {
    /// The path of the field that's wrong.
    path: OwnedValuePath,
    reason: String,
}

impl MetricEditError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            path: OwnedValuePath::root(),
            reason: reason.into(),
        }
    }

    /// Puts a field in front of the path, for an error inside that field.
    fn in_field(mut self, field: &str) -> Self {
        self.path.segments.insert(0, OwnedSegment::field(field));
        self
    }

    /// Puts an index in front of the path, for an error inside that element.
    fn in_index(mut self, index: isize) -> Self {
        self.path.segments.insert(0, OwnedSegment::index(index));
        self
    }
}

impl fmt::Display for MetricEditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // VRL's formatting of the path, so that it can go back into the program as it is.
        let path = OwnedTargetPath::event(self.path.clone());
        write!(f, "invalid metric at {path}: {}", self.reason)
    }
}

const MISSING: &str = "required field is missing";

/// Checks the object that a program left for a metric, without changing anything. Returns the
/// changes, or the first error.
///
/// The fields are checked in a fixed order, so that a program always gets the same error.
fn check_metric_edits(
    metric: &Metric,
    object: &Value,
    edits: &MetricEdits,
) -> Result<MetricChanges, MetricEditError> {
    let object = object
        .as_object()
        .ok_or_else(|| wrong_type("an object", object))?;
    // The object is built from the fields of the metric, so any other field came from the program.
    if let Some(field) = object
        .keys()
        .find(|field| metric_field_name(field).is_none())
    {
        return Err(MetricEditError::new("unknown field").in_field(field));
    }
    let changed = |field: &'static str| edits.fields.contains(&field);
    Ok(MetricChanges {
        name: changed("name")
            .then(|| required(object, "name", string_from_vrl))
            .transpose()?,
        kind: changed("kind")
            .then(|| required(object, "kind", metric_kind_from_vrl))
            .transpose()?,
        namespace: changed("namespace")
            .then(|| optional(object, "namespace", string_from_vrl))
            .transpose()?,
        timestamp: changed("timestamp")
            .then(|| optional(object, "timestamp", timestamp_from_vrl))
            .transpose()?,
        interval_ms: changed("interval_ms")
            .then(|| optional(object, "interval_ms", interval_ms_from_vrl))
            .transpose()?,
        tags: check_tag_edits(object, &edits.tags)?,
        value: check_metric_value(metric, object, edits)?,
    })
}

/// Reads the tags that the program changed: the ones that it named, or all of them.
fn check_tag_edits(object: &ObjectMap, edits: &TagEdits) -> Result<TagChanges, MetricEditError> {
    Ok(match edits {
        TagEdits::Unchanged => TagChanges::Unchanged,
        TagEdits::Keys(names) => {
            let tags = object.get("tags").and_then(Value::as_object);
            let changes = names.iter().map(|name| {
                let value = tags.and_then(|tags| tags.get(name.as_str()));
                let values = value
                    .map(tag_value_set_from_vrl)
                    .transpose()
                    .map_err(|error| error.in_field(name).in_field("tags"))?;
                Ok((name.clone(), values))
            });
            TagChanges::Keys(changes.collect::<Result<_, _>>()?)
        }
        TagEdits::All => TagChanges::All(optional(object, "tags", metric_tags_from_vrl)?.flatten()),
    })
}

/// Reads the type and the value, if the program changed either. Returns `None` if the value stays
/// as it is.
fn check_metric_value(
    metric: &Metric,
    object: &ObjectMap,
    edits: &MetricEdits,
) -> Result<Option<MetricValue>, MetricEditError> {
    let original = metric.value();
    let original_field = metric_value_field(original);
    let changed = |field: &'static str| edits.fields.contains(&field);
    let get = |field: &str| object.get(field).filter(|value| !value.is_null());
    // A value field that the program didn't change is there if the metric has it, even if the
    // object doesn't, because the program never read it.
    let present = |field: &'static str| {
        if changed(field) {
            get(field).is_some()
        } else {
            field == original_field
        }
    };
    if !changed("type") && !METRIC_VALUE_FIELDS.into_iter().any(changed) {
        return Ok(None);
    }

    // A `type` that the program didn't change is the original type, even if the object doesn't
    // have it.
    let new_field = match (changed("type"), get("type")) {
        (false, _) => original_field,
        (true, Some(name)) => metric_type_from_vrl(name).map_err(|error| error.in_field("type"))?,
        (true, None) => only_value_field(
            METRIC_VALUE_FIELDS
                .into_iter()
                .filter(|&field| present(field)),
        )?,
    };

    if new_field == original_field {
        // Another value field is reported before a missing one, because it's the edit that's
        // wrong, such as in `.counter = del(.gauge)`.
        if let Some(field) = METRIC_VALUE_FIELDS
            .into_iter()
            .find(|&field| field != original_field && present(field))
        {
            return Err(extra_value_field(
                original_field,
                field,
                "set .type to change the type",
            ));
        }
        if !changed(original_field) {
            return Ok(None);
        }
        return required(object, original_field, |value| {
            metric_value_from_vrl(original_field, value, Some(original))
        })
        .map(Some);
    }

    // The object holds only the summary statistics of a sketch, which can't rebuild it.
    if new_field == "sketch" {
        return Err(MetricEditError::new(format!(
            "{} can't be changed to a sketch",
            metric_type_noun(original_field)
        ))
        .in_field("type"));
    }
    if let Some(field) = METRIC_VALUE_FIELDS
        .into_iter()
        .find(|&field| field != new_field && field != original_field && present(field))
    {
        return Err(extra_value_field(
            new_field,
            field,
            &format!("delete it with del(.{field})"),
        ));
    }
    if present(new_field) {
        // The field of the original type can stay only if it still holds the original value, and
        // is then dropped.
        if changed(original_field)
            && let Some(value) = get(original_field)
            && !same_value(value, &metric_value_to_vrl_value(original))
        {
            return Err(extra_value_field(
                new_field,
                original_field,
                &format!("delete it with del(.{original_field})"),
            ));
        }
        return required(object, new_field, |value| {
            metric_value_from_vrl(new_field, value, None)
        })
        .map(Some);
    }

    // A counter and a gauge hold their value the same way, so the field of the original type can
    // be read as the value of the new type.
    let (MetricValue::Counter { value } | MetricValue::Gauge { value }, "counter" | "gauge") =
        (original, new_field)
    else {
        return Err(MetricEditError::new(format!(
            "{MISSING}, {} value can't be read as {}",
            metric_type_noun(original_field),
            metric_type_noun(new_field)
        ))
        .in_field(new_field));
    };
    if !changed(original_field) {
        return Ok(Some(counter_or_gauge(new_field, *value)));
    }
    let Some(value) = get(original_field) else {
        return Err(MetricEditError::new(MISSING).in_field(new_field));
    };
    metric_value_from_vrl(new_field, value, Some(original))
        .map(Some)
        .map_err(|error| error.in_field(original_field))
}

/// Returns the only value field, which gives the type of an object without a `type`.
fn only_value_field(
    mut fields: impl Iterator<Item = &'static str>,
) -> Result<&'static str, MetricEditError> {
    let reason = match (fields.next(), fields.next()) {
        (Some(field), None) => return Ok(field),
        (None, _) => "the object has no value field",
        (Some(_), Some(_)) => "the object has more than one value field",
    };
    Err(MetricEditError::new(format!("{MISSING}, {reason}")).in_field("type"))
}

/// The error for a value field that a metric of the type of `type_field` can't have.
fn extra_value_field(type_field: &str, field: &str, hint: &str) -> MetricEditError {
    MetricEditError::new(format!(
        "{} can't have {} value, {hint}",
        metric_type_noun(type_field),
        metric_type_noun(field)
    ))
    .in_field(field)
}

/// Names a metric type, given by its value field, with an article, for error messages.
fn metric_type_noun(field: &str) -> &'static str {
    match field {
        "counter" => "a counter",
        "gauge" => "a gauge",
        "set" => "a set",
        "distribution" => "a distribution",
        "aggregated_histogram" => "an aggregated histogram",
        "aggregated_summary" => "an aggregated summary",
        _ => "a sketch",
    }
}

/// Applies the changes that `check_metric_edits` returned.
fn apply_metric_changes(metric: &mut Metric, changes: MetricChanges) {
    let MetricChanges {
        name,
        kind,
        namespace,
        timestamp,
        interval_ms,
        tags,
        value,
    } = changes;
    if let Some(name) = name {
        metric.series.name.name = name;
    }
    if let Some(kind) = kind {
        metric.data.kind = kind;
    }
    if let Some(namespace) = namespace {
        metric.series.name.namespace = namespace;
    }
    if let Some(timestamp) = timestamp {
        metric.data.time.timestamp = timestamp;
    }
    if let Some(interval_ms) = interval_ms {
        metric.data.time.interval_ms = interval_ms;
    }
    match tags {
        TagChanges::Unchanged => {}
        // Each named tag changes in place, so the other tags keep all their values.
        TagChanges::Keys(tags) => {
            for (name, values) in tags {
                match values {
                    Some(values) => metric.set_multi_value_tag(name, values),
                    None => {
                        metric.remove_tag_set(&name);
                    }
                }
            }
        }
        TagChanges::All(tags) => metric.series.tags = tags,
    }
    if let Some(value) = value {
        *metric.value_mut() = value;
    }
}

/// Parses a required field of an object. `null` counts as missing.
fn required<T>(
    object: &ObjectMap,
    field: &str,
    parse: impl FnOnce(&Value) -> Result<T, MetricEditError>,
) -> Result<T, MetricEditError> {
    match object.get(field) {
        None | Some(Value::Null) => Err(MetricEditError::new(MISSING)),
        Some(value) => parse(value),
    }
    .map_err(|error| error.in_field(field))
}

/// Parses an optional field of an object. `null` counts as missing.
fn optional<T>(
    object: &ObjectMap,
    field: &str,
    parse: impl FnOnce(&Value) -> Result<T, MetricEditError>,
) -> Result<Option<T>, MetricEditError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse(value)
            .map(Some)
            .map_err(|error| error.in_field(field)),
    }
}

/// Returns the value as an object, which can only have the fields in `fields`.
fn object_from_vrl<'a>(
    value: &'a Value,
    fields: &[&str],
) -> Result<&'a ObjectMap, MetricEditError> {
    let object = value
        .as_object()
        .ok_or_else(|| wrong_type("an object", value))?;
    match object.keys().find(|key| !fields.contains(&key.as_str())) {
        Some(key) => Err(MetricEditError::new("unknown field").in_field(key)),
        None => Ok(object),
    }
}

/// Parses each element of an array.
fn array_from_vrl<T>(
    value: &Value,
    parse: impl Fn(&Value) -> Result<T, MetricEditError>,
) -> Result<Vec<T>, MetricEditError> {
    let array = value
        .as_array()
        .ok_or_else(|| wrong_type("an array", value))?;
    array
        .iter()
        .zip(0..)
        .map(|(element, index)| parse(element).map_err(|error| error.in_index(index)))
        .collect()
}

/// Returns the bytes of a string, or `None` if the value isn't a string.
fn vrl_bytes(value: &Value) -> Option<&[u8]> {
    value.as_bytes().map(AsRef::as_ref)
}

/// Parses a string. Strings that aren't valid UTF-8 are converted with replacement characters.
fn string_from_vrl(value: &Value) -> Result<String, MetricEditError> {
    value
        .to_str_lossy()
        .map(Cow::into_owned)
        .ok_or_else(|| wrong_type("a string", value))
}

fn metric_kind_from_vrl(value: &Value) -> Result<MetricKind, MetricEditError> {
    const EXPECTED: &str = r#""absolute" or "incremental""#;
    match vrl_bytes(value) {
        Some(b"absolute") => Ok(MetricKind::Absolute),
        Some(b"incremental") => Ok(MetricKind::Incremental),
        Some(_) => Err(wrong_value(EXPECTED, value)),
        None => Err(wrong_type(EXPECTED, value)),
    }
}

fn timestamp_from_vrl(value: &Value) -> Result<DateTime<Utc>, MetricEditError> {
    value
        .as_timestamp()
        .copied()
        .ok_or_else(|| wrong_type("a timestamp", value))
}

/// Parses an interval. A float is truncated.
fn interval_ms_from_vrl(value: &Value) -> Result<NonZero<u32>, MetricEditError> {
    const EXPECTED: &str = "an integer from 1 to 4294967295";
    let interval = value
        .try_into_i64()
        .map_err(|_| wrong_type(EXPECTED, value))?;
    u32::try_from(interval)
        .ok()
        .and_then(NonZero::new)
        .ok_or_else(|| wrong_value(EXPECTED, value))
}

/// Parses all the tags of a metric. Returns `None` if there are none.
fn metric_tags_from_vrl(value: &Value) -> Result<Option<MetricTags>, MetricEditError> {
    let tags = value
        .as_object()
        .ok_or_else(|| wrong_type("an object", value))?
        .iter()
        .map(|(name, value)| {
            let values = tag_value_set_from_vrl(value).map_err(|error| error.in_field(name))?;
            Ok((name.to_string(), values))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok((!tags.is_empty()).then_some(MetricTags(tags)))
}

/// Parses a tag value: a string, `null` for a bare tag, or an array of strings and nulls for a tag
/// with several values.
fn tag_value_set_from_vrl(value: &Value) -> Result<TagValueSet, MetricEditError> {
    match value {
        Value::Array(values) => values
            .iter()
            .zip(0..)
            .map(|(value, index)| {
                tag_value_from_vrl(value)
                    .ok_or_else(|| wrong_type("a string or null", value).in_index(index))
            })
            .collect(),
        value => tag_value_from_vrl(value)
            .map(|value| TagValueSet::from([value]))
            .ok_or_else(|| wrong_type("a string, null, or an array of strings and nulls", value)),
    }
}

fn tag_value_from_vrl(value: &Value) -> Option<TagValue> {
    match value {
        Value::Null => Some(TagValue::Bare),
        value => value
            .to_str_lossy()
            .map(|value| TagValue::Value(value.into_owned())),
    }
}

/// Returns the value field of the type that `.type` names. A type can be named as it reads, such
/// as `aggregated histogram`, or by its value field, such as `aggregated_histogram`.
fn metric_type_from_vrl(value: &Value) -> Result<&'static str, MetricEditError> {
    const EXPECTED: &str = r#""counter", "gauge", "set", "distribution", "aggregated_histogram", "aggregated_summary", or "sketch""#;
    match vrl_bytes(value) {
        Some(b"aggregated histogram") => Ok("aggregated_histogram"),
        Some(b"aggregated summary") => Ok("aggregated_summary"),
        Some(b"agent dd sketch") => Ok("sketch"),
        Some(name) => METRIC_VALUE_FIELDS
            .into_iter()
            .find(|field| field.as_bytes() == name)
            .ok_or_else(|| wrong_value(EXPECTED, value)),
        None => Err(wrong_type(EXPECTED, value)),
    }
}

/// Parses a value field. `original` is the metric's value when `value` comes from the field of the
/// metric's type. Then each subfield that's the same as the program read it keeps its original
/// data, such as the exact bits of a NaN, and only the changed subfields are parsed and checked.
fn metric_value_from_vrl(
    field: &str,
    value: &Value,
    original: Option<&MetricValue>,
) -> Result<MetricValue, MetricEditError> {
    let subfields = |names: &[&str]| Subfields::new(value, names, original);
    match field {
        "counter" | "gauge" => {
            let original = match original {
                Some(MetricValue::Counter { value } | MetricValue::Gauge { value }) => Some(value),
                _ => None,
            };
            let value = subfields(&["value"])?.required("value", original, number_from_vrl)?;
            Ok(counter_or_gauge(field, value))
        }
        "set" => {
            let original = match original {
                Some(MetricValue::Set { values }) => Some(values),
                _ => None,
            };
            let values = subfields(&["values"])?.required("values", original, |values| {
                Ok(array_from_vrl(values, string_from_vrl)?
                    .into_iter()
                    .collect())
            })?;
            Ok(MetricValue::Set { values })
        }
        "distribution" => {
            let (samples, statistic) = match original {
                Some(MetricValue::Distribution { samples, statistic }) => {
                    (Some(samples), Some(statistic))
                }
                _ => (None, None),
            };
            let subfields = subfields(&["samples", "statistic"])?;
            Ok(MetricValue::Distribution {
                samples: subfields.required("samples", samples, samples_from_vrl)?,
                statistic: subfields.required("statistic", statistic, statistic_from_vrl)?,
            })
        }
        "aggregated_histogram" => {
            let (buckets, count, sum) = match original {
                Some(MetricValue::AggregatedHistogram {
                    buckets,
                    count,
                    sum,
                }) => (Some(buckets), Some(count), Some(sum)),
                _ => (None, None, None),
            };
            let subfields = subfields(&["buckets", "count", "sum"])?;
            Ok(MetricValue::AggregatedHistogram {
                buckets: subfields.required("buckets", buckets, |buckets| {
                    array_from_vrl(buckets, bucket_from_vrl)
                })?,
                count: subfields.required("count", count, count_from_vrl)?,
                sum: subfields.optional("sum", sum, number_from_vrl)?,
            })
        }
        "aggregated_summary" => {
            let (quantiles, count, sum) = match original {
                Some(MetricValue::AggregatedSummary {
                    quantiles,
                    count,
                    sum,
                }) => (Some(quantiles), Some(count), Some(sum)),
                _ => (None, None, None),
            };
            let subfields = subfields(&["quantiles", "count", "sum"])?;
            Ok(MetricValue::AggregatedSummary {
                quantiles: subfields.required("quantiles", quantiles, |quantiles| {
                    array_from_vrl(quantiles, quantile_from_vrl)
                })?,
                count: subfields.required("count", count, count_from_vrl)?,
                sum: subfields.required("sum", sum, number_from_vrl)?,
            })
        }
        // A sketch, whose object holds only the summary statistics, which can't rebuild it.
        _ => original
            .filter(|original| same_value(value, &metric_value_to_vrl_value(original)))
            .cloned()
            .ok_or_else(|| MetricEditError::new("can't be changed")),
    }
}

/// The subfields of a value field, compared with the original value as the program read it.
struct Subfields<'a> {
    object: &'a ObjectMap,
    original: Option<ObjectMap>,
}

impl<'a> Subfields<'a> {
    /// Fails if `value` isn't an object, or has a subfield that isn't in `names`.
    fn new(
        value: &'a Value,
        names: &[&str],
        original: Option<&MetricValue>,
    ) -> Result<Self, MetricEditError> {
        Ok(Self {
            object: object_from_vrl(value, names)?,
            original: original
                .map(|original| metric_value_subfields_to_vrl_value(original, |_| true)),
        })
    }

    /// Returns the original data of a subfield that didn't change, and otherwise parses the new
    /// value.
    fn required<T: Clone>(
        &self,
        name: &str,
        original: Option<&T>,
        parse: impl FnOnce(&Value) -> Result<T, MetricEditError>,
    ) -> Result<T, MetricEditError> {
        match original {
            Some(original) if self.unchanged(name) => Ok(original.clone()),
            _ => required(self.object, name, parse),
        }
    }

    /// Like `required`, for a subfield that can be missing.
    fn optional<T: Clone>(
        &self,
        name: &str,
        original: Option<&Option<T>>,
        parse: impl FnOnce(&Value) -> Result<T, MetricEditError>,
    ) -> Result<Option<T>, MetricEditError> {
        match original {
            Some(original) if self.unchanged(name) => Ok(original.clone()),
            _ => optional(self.object, name, parse),
        }
    }

    /// Whether the subfield is the same as in the original value, including when neither has it.
    fn unchanged(&self, name: &str) -> bool {
        self.original.as_ref().is_some_and(|original| {
            match (self.object.get(name), original.get(name)) {
                (Some(new), Some(old)) => same_value(new, old),
                (None, None) => true,
                _ => false,
            }
        })
    }
}

/// Returns a counter or a gauge, whichever `field` names, with the value.
fn counter_or_gauge(field: &str, value: f64) -> MetricValue {
    if field == "counter" {
        MetricValue::Counter { value }
    } else {
        MetricValue::Gauge { value }
    }
}

/// Parses a number: an integer, a float, or `"NaN"`.
fn number_from_vrl(value: &Value) -> Result<f64, MetricEditError> {
    const EXPECTED: &str = r#"a number or "NaN""#;
    match vrl_bytes(value) {
        Some(b"NaN") => Ok(f64::NAN),
        Some(_) => Err(wrong_value(EXPECTED, value)),
        None => value
            .try_into_f64()
            .map_err(|_| wrong_type(EXPECTED, value)),
    }
}

/// Parses a count: an integer from 0, or a decimal string, which holds counts that VRL integers
/// can't.
fn count_from_vrl(value: &Value) -> Result<u64, MetricEditError> {
    const EXPECTED: &str = "an integer from 0 to 18446744073709551615";
    let count = match value {
        Value::Integer(count) => u64::try_from(*count).ok(),
        value => value
            .to_str_lossy()
            .ok_or_else(|| wrong_type(EXPECTED, value))?
            .parse()
            .ok(),
    };
    count.ok_or_else(|| wrong_value(EXPECTED, value))
}

/// Parses a sample, which must have exactly a `value` and a `rate`.
///
/// The rate must be an integer of at least 1. A rate of 0 would be skipped by statistics but
/// written as `@inf` by the StatsD encoder.
fn sample_from_vrl_value(value: &Value) -> Result<Sample, MetricEditError> {
    const EXPECTED_RATE: &str = "an integer from 1 to 4294967295";
    let sample = object_from_vrl(value, &["value", "rate"])?;
    Ok(Sample {
        value: required(sample, "value", number_from_vrl)?,
        rate: required(sample, "rate", |rate| match rate {
            Value::Integer(integer) => u32::try_from(*integer)
                .ok()
                .filter(|rate| *rate > 0)
                .ok_or_else(|| wrong_value(EXPECTED_RATE, rate)),
            rate => Err(wrong_type(EXPECTED_RATE, rate)),
        })?,
    })
}

/// Parses the samples of a distribution.
fn samples_from_vrl(value: &Value) -> Result<Vec<Sample>, MetricEditError> {
    let samples = array_from_vrl(value, sample_from_vrl_value)?;
    // Statistics add up the rates as a `u32`, so the total must fit too.
    samples
        .iter()
        .try_fold(0_u32, |total, sample| total.checked_add(sample.rate))
        .ok_or_else(|| {
            MetricEditError::new("the sample rates must add up to at most 4294967295")
        })?;
    Ok(samples)
}

fn statistic_from_vrl(value: &Value) -> Result<StatisticKind, MetricEditError> {
    const EXPECTED: &str = r#""histogram" or "summary""#;
    match vrl_bytes(value) {
        Some(b"histogram") => Ok(StatisticKind::Histogram),
        Some(b"summary") => Ok(StatisticKind::Summary),
        Some(_) => Err(wrong_value(EXPECTED, value)),
        None => Err(wrong_type(EXPECTED, value)),
    }
}

fn bucket_from_vrl(value: &Value) -> Result<Bucket, MetricEditError> {
    let bucket = object_from_vrl(value, &["upper_limit", "count"])?;
    Ok(Bucket {
        upper_limit: required(bucket, "upper_limit", number_from_vrl)?,
        count: required(bucket, "count", count_from_vrl)?,
    })
}

fn quantile_from_vrl(value: &Value) -> Result<Quantile, MetricEditError> {
    let quantile = object_from_vrl(value, &["quantile", "value"])?;
    Ok(Quantile {
        quantile: required(quantile, "quantile", |value| {
            Some(number_from_vrl(value)?)
                .filter(|quantile| (0.0..=1.0).contains(quantile))
                .ok_or_else(|| wrong_value("a number from 0 to 1", value))
        })?,
        value: required(quantile, "value", number_from_vrl)?,
    })
}

/// Compares two values like `==`, except that floats are compared bit for bit, so that `-0.0`
/// differs from `0.0`.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a.into_inner().to_bits() == b.into_inner().to_bits(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((a_key, a), (b_key, b))| a_key == b_key && same_value(a, b))
        }
        _ => a == b,
    }
}

/// The error for a value of a type that the field doesn't accept.
fn wrong_type(expected: &str, value: &Value) -> MetricEditError {
    let kind = match value {
        Value::Object(_) => "object",
        value => value.kind_str(),
    };
    MetricEditError::new(format!("expected {expected}, got {kind}"))
}

/// The error for a value of an accepted type that the field doesn't accept, such as a rate of 0.
fn wrong_value(expected: &str, value: &Value) -> MetricEditError {
    MetricEditError::new(format!("expected {expected}, got {value}"))
}

/// pre-compute the `Value` structure of the metric.
///
/// This structure is partially populated based on the fields accessed by
/// the VRL program as informed by `ProgramInfo`.
fn precompute_metric_value(metric: &Metric, info: &ProgramInfo, tag_mode: MetricTagMode) -> Value {
    let mut map = ObjectMap::default();
    let value_field = metric_value_field(metric.value());
    // Whether the program reads the whole value, or only some of its subfields, such as `count`
    // for `.aggregated_histogram.count`.
    let mut value_full = false;
    let mut value_subfields: SmallVec<[&str; 4]> = SmallVec::new();

    for target_path in &info.target_queries {
        // Metadata paths, such as `%distribution`, don't read the event.
        if target_path.prefix != PathPrefix::Event {
            continue;
        }

        // Accessing a root path requires us to pre-populate all fields, including the value. VRL
        // records a root query for functions that read the whole event, such as `unnest`, which
        // copies the rest of the event around each element.
        //
        // The root can't be built lazily on the first read instead, because the VRL runtime reads
        // the root before running every program to check that the target exists.
        if target_path.path.is_root() {
            for field in METRIC_FIELDS {
                insert_metric_field(&mut map, metric, field, tag_mode);
            }
            value_full = true;
            continue;
        }

        // For non-root paths, we continuously populate the value with the
        // relevant data.
        if let Some(OwnedSegment::Field(field)) = target_path.path.segments.first() {
            // Reading the field for the current type prepares the value. Fields for other types
            // read as `null`, so they don't.
            if METRIC_VALUE_FIELDS.contains(&field.as_ref()) {
                if field.as_ref() == value_field {
                    match target_path.path.segments.get(1) {
                        None => value_full = true,
                        // Each subfield is recorded once, however many paths read it, such
                        // as several `.distribution.samples[i]`.
                        Some(OwnedSegment::Field(subfield)) => {
                            if !value_subfields.contains(&subfield.as_ref()) {
                                value_subfields.push(subfield.as_ref());
                            }
                        }
                        // An index, such as `.distribution[0]`, reads as `null`.
                        Some(_) => {}
                    }
                }
                continue;
            }
            insert_metric_field(&mut map, metric, field, tag_mode);
        }
    }

    if value_full {
        map.insert(
            value_field.into(),
            metric_value_to_vrl_value(metric.value()),
        );
    } else if !value_subfields.is_empty() {
        // Subfields that this type doesn't have, such as `.distribution.buckets`, convert nothing.
        let subfields = metric_value_subfields_to_vrl_value(metric.value(), |subfield| {
            value_subfields.contains(&subfield)
        });
        if !subfields.is_empty() {
            map.insert(value_field.into(), subfields.into());
        }
    }

    map.into()
}

#[cfg(test)]
mod test {
    use chrono::{Utc, offset::TimeZone};
    use lookup::owned_value_path;
    use quickcheck::TestResult;
    use quickcheck_macros::quickcheck;
    use similar_asserts::assert_eq;
    use vrl::{btreemap, event_path, objectmap, value::kind::Index};

    use super::*;
    use crate::{
        event::metric::{MetricSketch, StatisticKind},
        metric_tags,
        metrics::AgentDDSketch,
    };

    #[test]
    fn test_field_definitions_in_message() {
        let definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Legacy]);
        assert_eq!(
            Definition::new_with_default_metadata(
                Kind::object(BTreeMap::from([("message".into(), Kind::bytes())])),
                [LogNamespace::Legacy]
            ),
            move_field_definitions_into_message(definition)
        );

        // Test when a message field already exists.
        let definition = Definition::new_with_default_metadata(
            Kind::object(BTreeMap::from([("message".into(), Kind::integer())])).or_bytes(),
            [LogNamespace::Legacy],
        );
        assert_eq!(
            Definition::new_with_default_metadata(
                Kind::object(BTreeMap::from([(
                    "message".into(),
                    Kind::bytes().or_integer()
                )])),
                [LogNamespace::Legacy]
            ),
            move_field_definitions_into_message(definition)
        );
    }

    #[test]
    fn test_merged_array_definitions_simple() {
        // Test merging the array definitions where the schema definition
        // is simple, containing only one possible type in the array.
        let object: BTreeMap<vrl::value::kind::Field, Kind> = [
            ("carrot".into(), Kind::bytes()),
            ("potato".into(), Kind::integer()),
        ]
        .into();

        let kind = Kind::array(Collection::from_unknown(Kind::object(object)));

        let definition = Definition::new_with_default_metadata(kind, [LogNamespace::Legacy]);

        let kind = Kind::object(BTreeMap::from([
            ("carrot".into(), Kind::bytes()),
            ("potato".into(), Kind::integer()),
        ]));

        let wanted = Definition::new_with_default_metadata(kind, [LogNamespace::Legacy]);
        let merged = merge_array_definitions(definition);

        assert_eq!(wanted, merged);
    }

    #[test]
    fn test_merged_array_definitions_complex() {
        // Test merging the array definitions where the schema definition
        // is fairly complex containing multiple different possible types.
        let object: BTreeMap<vrl::value::kind::Field, Kind> = [
            ("carrot".into(), Kind::bytes()),
            ("potato".into(), Kind::integer()),
        ]
        .into();

        let array: BTreeMap<Index, Kind> = [
            (Index::from(0), Kind::integer()),
            (Index::from(1), Kind::boolean()),
            (
                Index::from(2),
                Kind::object(BTreeMap::from([("peas".into(), Kind::bytes())])),
            ),
        ]
        .into();

        let mut kind = Kind::bytes();
        kind.add_object(object);
        kind.add_array(array);

        let definition = Definition::new_with_default_metadata(kind, [LogNamespace::Legacy]);

        let mut kind = Kind::bytes();
        kind.add_integer();
        kind.add_boolean();
        kind.add_object(BTreeMap::from([
            ("carrot".into(), Kind::bytes().or_undefined()),
            ("potato".into(), Kind::integer().or_undefined()),
            ("peas".into(), Kind::bytes().or_undefined()),
        ]));

        let wanted = Definition::new_with_default_metadata(kind, [LogNamespace::Legacy]);
        let merged = merge_array_definitions(definition);

        assert_eq!(wanted, merged);
    }

    #[test]
    fn log_get() {
        let cases = vec![
            (
                ObjectMap::new(),
                owned_value_path!(),
                Ok(Some(ObjectMap::new().into())),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!(),
                Ok(Some(ObjectMap::from([("foo".into(), "bar".into())]).into())),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("foo"),
                Ok(Some("bar".into())),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("bar"),
                Ok(None),
            ),
            (
                objectmap! { "foo" => vec![objectmap! { "bar" => true }] },
                owned_value_path!("foo", 0, "bar"),
                Ok(Some(true.into())),
            ),
            (
                objectmap! { "foo" => objectmap! { "bar baz" => objectmap! { "baz" => 2 } } },
                owned_value_path!("foo", r"bar baz", "baz"),
                Ok(Some(2.into())),
            ),
        ];

        for (value, path, expect) in cases {
            let info = ProgramInfo {
                fallible: false,
                abortable: false,
                target_queries: vec![],
                target_assignments: vec![],
            };
            let target = VrlTarget::new(
                Event::Log(LogEvent::from(value)),
                &info,
                MetricTagMode::Single,
            );
            let path = OwnedTargetPath::event(path);

            assert_eq!(
                Target::target_get(&target, &path).map(Option::<&Value>::cloned),
                expect
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn log_insert() {
        let cases = vec![
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!(0),
                objectmap! { "baz" => "qux" }.into(),
                objectmap! { "baz" => "qux" },
                Ok(()),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("foo"),
                "baz".into(),
                objectmap! { "foo" => "baz" },
                Ok(()),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("foo", 2, "bar baz", "a", "b"),
                true.into(),
                objectmap! {
                    "foo" => vec![
                        Value::Null,
                        Value::Null,
                        objectmap! {
                            "bar baz" => objectmap! { "a" => objectmap! { "b" => true } },
                        }.into()
                    ]
                },
                Ok(()),
            ),
            (
                objectmap! { "foo" => vec![0, 1, 2] },
                owned_value_path!("foo", 5),
                "baz".into(),
                objectmap! {
                    "foo" => vec![
                        0.into(),
                        1.into(),
                        2.into(),
                        Value::Null,
                        Value::Null,
                        Value::from("baz"),
                    ],
                },
                Ok(()),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("foo", 0),
                "baz".into(),
                objectmap! { "foo" => vec!["baz"] },
                Ok(()),
            ),
            (
                objectmap! { "foo" => Value::Array(vec![]) },
                owned_value_path!("foo", 0),
                "baz".into(),
                objectmap! { "foo" => vec!["baz"] },
                Ok(()),
            ),
            (
                objectmap! { "foo" => Value::Array(vec![0.into()]) },
                owned_value_path!("foo", 0),
                "baz".into(),
                objectmap! { "foo" => vec!["baz"] },
                Ok(()),
            ),
            (
                objectmap! { "foo" => Value::Array(vec![0.into(), 1.into()]) },
                owned_value_path!("foo", 0),
                "baz".into(),
                objectmap! { "foo" => Value::Array(vec!["baz".into(), 1.into()]) },
                Ok(()),
            ),
            (
                objectmap! { "foo" => Value::Array(vec![0.into(), 1.into()]) },
                owned_value_path!("foo", 1),
                "baz".into(),
                objectmap! { "foo" => Value::Array(vec![0.into(), "baz".into()]) },
                Ok(()),
            ),
        ];

        for (object, path, value, expect, result) in cases {
            let info = ProgramInfo {
                fallible: false,
                abortable: false,
                target_queries: vec![],
                target_assignments: vec![],
            };
            let mut target = VrlTarget::new(
                Event::Log(LogEvent::from(object)),
                &info,
                MetricTagMode::Single,
            );
            let expect = LogEvent::from(expect);
            let value: Value = value;
            let path = OwnedTargetPath::event(path);

            assert_eq!(
                Target::target_insert(&mut target, &path, value.clone()),
                result
            );
            assert_eq!(
                Target::target_get(&target, &path).map(Option::<&Value>::cloned),
                Ok(Some(value))
            );
            assert_eq!(
                match target.into_events(LogNamespace::Legacy).unwrap() {
                    TargetEvents::One(event) => vec![event],
                    TargetEvents::Logs(events) => events.collect::<Vec<_>>(),
                    TargetEvents::Traces(events) => events.collect::<Vec<_>>(),
                }
                .first()
                .cloned()
                .unwrap(),
                Event::Log(expect)
            );
        }
    }

    #[test]
    fn log_remove() {
        let cases = vec![
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!("foo"),
                false,
                Some(ObjectMap::new().into()),
            ),
            (
                ObjectMap::from([("foo".into(), "bar".into())]),
                owned_value_path!(r"foo bar", "foo"),
                false,
                Some(objectmap! { "foo" => "bar"}.into()),
            ),
            (
                objectmap! { "foo" => "bar", "baz" => "qux" },
                owned_value_path!(),
                false,
                Some(ObjectMap::new().into()),
            ),
            (
                objectmap! { "foo" => "bar", "baz" => "qux" },
                owned_value_path!(),
                true,
                Some(ObjectMap::new().into()),
            ),
            (
                objectmap! { "foo" => vec![0] },
                owned_value_path!("foo", 0),
                false,
                Some(objectmap! { "foo" => Value::Array(vec![]) }.into()),
            ),
            (
                objectmap! { "foo" => vec![0] },
                owned_value_path!("foo", 0),
                true,
                Some(ObjectMap::new().into()),
            ),
            (
                objectmap! {
                    "foo" => objectmap! { "bar baz" => vec![0] },
                    "bar" => "baz",
                },
                owned_value_path!("foo", r"bar baz", 0),
                false,
                Some(
                    objectmap! {
                        "foo" => objectmap! { "bar baz" => Value::Array(vec![]) },
                        "bar" => "baz",
                    }
                    .into(),
                ),
            ),
            (
                objectmap! {
                    "foo" => objectmap! { "bar baz" => vec![0] },
                    "bar" => "baz",
                },
                owned_value_path!("foo", r"bar baz", 0),
                true,
                Some(objectmap! { "bar" => "baz" }.into()),
            ),
        ];

        for (object, path, compact, expect) in cases {
            let info = ProgramInfo {
                fallible: false,
                abortable: false,
                target_queries: vec![],
                target_assignments: vec![],
            };
            let mut target = VrlTarget::new(
                Event::Log(LogEvent::from(object)),
                &info,
                MetricTagMode::Single,
            );
            let path = OwnedTargetPath::event(path);
            let removed = Target::target_get(&target, &path).unwrap().cloned();

            assert_eq!(
                Target::target_remove(&mut target, &path, compact),
                Ok(removed)
            );
            assert_eq!(
                Target::target_get(&target, &OwnedTargetPath::event_root())
                    .map(Option::<&Value>::cloned),
                Ok(expect)
            );
        }
    }

    #[test]
    fn log_into_events() {
        let cases = vec![
            (
                Value::from(objectmap! {"foo" => "bar"}),
                vec![objectmap! {"foo" => "bar"}],
            ),
            (Value::from(1), vec![objectmap! {"message" => 1}]),
            (Value::from("2"), vec![objectmap! {"message" => "2"}]),
            (Value::from(true), vec![objectmap! {"message" => true}]),
            (
                Value::from(vec![
                    Value::from(1),
                    Value::from("2"),
                    Value::from(true),
                    Value::from(objectmap! {"foo" => "bar"}),
                ]),
                vec![
                    objectmap! {"message" => 1},
                    objectmap! {"message" => "2"},
                    objectmap! {"message" => true},
                    objectmap! {"foo" => "bar"},
                ],
            ),
        ];

        for (value, expect) in cases {
            let metadata = EventMetadata::default();
            let info = ProgramInfo {
                fallible: false,
                abortable: false,
                target_queries: vec![],
                target_assignments: vec![],
            };
            let mut target = VrlTarget::new(
                Event::Log(LogEvent::new_with_metadata(metadata.clone())),
                &info,
                MetricTagMode::Single,
            );

            Target::target_insert(&mut target, &OwnedTargetPath::event_root(), value).unwrap();

            assert_eq!(
                match target.into_events(LogNamespace::Legacy).unwrap() {
                    TargetEvents::One(event) => vec![event],
                    TargetEvents::Logs(events) => events.collect::<Vec<_>>(),
                    TargetEvents::Traces(events) => events.collect::<Vec<_>>(),
                },
                expect
                    .into_iter()
                    .map(|v| Event::Log(LogEvent::from_map(v, metadata.clone())))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn trace_scalar_root_into_log_drops_trace_layout() {
        let mut trace = TraceEvent::from(objectmap! {"foo" => "bar"});
        trace
            .metadata_mut()
            .set_trace_layout(super::super::TraceLayout::Datadog);

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let mut target = VrlTarget::new(Event::Trace(trace), &info, MetricTagMode::Single);
        Target::target_insert(
            &mut target,
            &OwnedTargetPath::event_root(),
            Value::from("message"),
        )
        .unwrap();

        match target.into_events(LogNamespace::Legacy).unwrap() {
            TargetEvents::One(Event::Log(log)) => {
                assert_eq!(log.namespace(), LogNamespace::Legacy);
                assert_eq!(log.metadata().trace_layout(), None);
                assert_eq!(
                    log.get(event_path!("message")),
                    Some(&Value::from("message"))
                );
            }
            _ => panic!("expected one log event"),
        }
    }

    #[test]
    fn metric_all_fields() {
        let metric = Metric::new(
            "zub",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        )
        .with_namespace(Some("zoob"))
        .with_tags(Some(metric_tags!("tig" => "tog")))
        .with_timestamp(Some(
            Utc.with_ymd_and_hms(2020, 12, 10, 12, 0, 0)
                .single()
                .expect("invalid timestamp"),
        ))
        .with_interval_ms(Some(NonZero::<u32>::new(507).unwrap()));

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![
                OwnedTargetPath::event(owned_value_path!("name")),
                OwnedTargetPath::event(owned_value_path!("namespace")),
                OwnedTargetPath::event(owned_value_path!("interval_ms")),
                OwnedTargetPath::event(owned_value_path!("timestamp")),
                OwnedTargetPath::event(owned_value_path!("kind")),
                OwnedTargetPath::event(owned_value_path!("type")),
                OwnedTargetPath::event(owned_value_path!("tags")),
            ],
            target_assignments: vec![],
        };
        let target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);

        assert_eq!(
            Ok(Some(
                btreemap! {
                    "name" => "zub",
                    "namespace" => "zoob",
                    "interval_ms" => 507,
                    "timestamp" => Utc.with_ymd_and_hms(2020, 12, 10, 12, 0, 0).single().expect("invalid timestamp"),
                    "tags" => btreemap! { "tig" => "tog" },
                    "kind" => "absolute",
                    "type" => "counter",
                }
                .into()
            )),
            target
                .target_get(&OwnedTargetPath::event_root())
                .map(Option::<&Value>::cloned)
        );
    }

    #[test]
    fn metric_fields() {
        struct Case {
            path: OwnedValuePath,
            current: Option<Value>,
            new: Value,
            delete: bool,
        }

        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        )
        .with_tags(Some(metric_tags!("tig" => "tog")));

        let cases = vec![
            Case {
                path: owned_value_path!("name"),
                current: Some(Value::from("name")),
                new: Value::from("namefoo"),
                delete: false,
            },
            Case {
                path: owned_value_path!("namespace"),
                current: None,
                new: "namespacefoo".into(),
                delete: true,
            },
            Case {
                path: owned_value_path!("timestamp"),
                current: None,
                new: Utc
                    .with_ymd_and_hms(2020, 12, 8, 12, 0, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into(),
                delete: true,
            },
            Case {
                path: owned_value_path!("interval_ms"),
                current: None,
                new: 123_456.into(),
                delete: true,
            },
            Case {
                path: owned_value_path!("kind"),
                current: Some(Value::from("absolute")),
                new: "incremental".into(),
                delete: false,
            },
            Case {
                path: owned_value_path!("tags", "thing"),
                current: None,
                new: "footag".into(),
                delete: true,
            },
        ];

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![
                OwnedTargetPath::event(owned_value_path!("name")),
                OwnedTargetPath::event(owned_value_path!("namespace")),
                OwnedTargetPath::event(owned_value_path!("timestamp")),
                OwnedTargetPath::event(owned_value_path!("interval_ms")),
                OwnedTargetPath::event(owned_value_path!("kind")),
            ],
            target_assignments: vec![],
        };
        let mut target =
            VrlTarget::new(Event::Metric(metric.clone()), &info, MetricTagMode::Single);

        for Case {
            path,
            current,
            new,
            delete,
        } in cases
        {
            let path = OwnedTargetPath::event(path);

            assert_eq!(
                Ok(current),
                target.target_get(&path).map(Option::<&Value>::cloned)
            );
            assert_eq!(Ok(()), target.target_insert(&path, new.clone()));
            assert_eq!(
                Ok(Some(new.clone())),
                target.target_get(&path).map(Option::<&Value>::cloned)
            );

            if delete {
                assert_eq!(Ok(Some(new)), target.target_remove(&path, true));
                assert_eq!(
                    Ok(None),
                    target.target_get(&path).map(Option::<&Value>::cloned)
                );
            }
        }

        // The metric changes when the program ends.
        let mut expected = metric.with_name("namefoo");
        expected.data.kind = MetricKind::Incremental;
        assert_eq!(into_metric(target), expected);
    }

    #[test]
    fn metric_set_tags() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        )
        .with_tags(Some(metric_tags!("tig" => "tog")));

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);
        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags")),
                Value::Object(ObjectMap::from([("a".into(), "b".into())])),
            )
            .unwrap();

        assert_eq!(
            into_metric(target).tags(),
            Some(&crate::metric_tags!("a" => "b"))
        );
    }

    #[test]
    fn metric_unknown_fields() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        );

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);

        // Reads and writes work like on a log event, and the object is checked when the program
        // ends.
        let zork = OwnedTargetPath::event(owned_value_path!("zork"));
        assert_eq!(target.target_get(&zork), Ok(None));
        assert_eq!(
            target.target_get(&OwnedTargetPath::event(owned_value_path!(
                "tags", "foo", "flork"
            ))),
            Ok(None)
        );
        assert_eq!(target.target_insert(&zork, "thing".into()), Ok(()));
        assert_eq!(target.target_get(&zork), Ok(Some(&Value::from("thing"))));
        assert_eq!(
            target.into_events(LogNamespace::Legacy).err(),
            Some("invalid metric at .zork: unknown field".to_owned())
        );
    }

    #[test]
    fn event_type() {
        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let metric = Metric::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        for (event, expected) in [
            (Event::Log(LogEvent::default()), "log"),
            (Event::Metric(metric), "metric"),
            (Event::Trace(TraceEvent::default()), "trace"),
        ] {
            let target = VrlTarget::new(event, &info, MetricTagMode::Single);
            assert_eq!(target.event_type(), Some(expected));
        }
    }

    #[test]
    fn event_type_ignores_edits() {
        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let type_path = OwnedTargetPath::event(owned_value_path!("type"));

        let mut log = VrlTarget::new(
            Event::Log(LogEvent::default()),
            &info,
            MetricTagMode::Single,
        );
        log.target_insert(
            &OwnedTargetPath::event_root(),
            Value::Object(objectmap! {"type" => "metric"}),
        )
        .unwrap();
        assert_eq!(
            log.target_get(&type_path).unwrap(),
            Some(&Value::from("metric"))
        );
        assert_eq!(log.event_type(), Some("log"));

        let counter = Metric::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let (metric, result) = set_type(counter, Value::from("gauge"));
        result.unwrap();
        assert_eq!(
            metric.target_get(&type_path).unwrap(),
            Some(&Value::from("gauge"))
        );
        assert_eq!(metric.event_type(), Some("metric"));
    }

    /// A program that sets `.type` and reads the value of either type afterwards.
    fn type_program_info() -> ProgramInfo {
        ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![
                OwnedTargetPath::event(owned_value_path!("type")),
                OwnedTargetPath::event(owned_value_path!("counter", "value")),
                OwnedTargetPath::event(owned_value_path!("gauge", "value")),
            ],
            target_assignments: vec![OwnedTargetPath::event(owned_value_path!("type"))],
        }
    }

    fn set_type(metric: Metric, new_type: Value) -> (VrlTarget, Result<(), String>) {
        let mut target = VrlTarget::new(
            Event::Metric(metric),
            &type_program_info(),
            MetricTagMode::Single,
        );
        let result =
            target.target_insert(&OwnedTargetPath::event(owned_value_path!("type")), new_type);
        (target, result)
    }

    fn into_metric(target: VrlTarget) -> Metric {
        match target.into_events(LogNamespace::Legacy).unwrap() {
            TargetEvents::One(Event::Metric(metric)) => metric,
            _ => panic!("must be a metric"),
        }
    }

    #[test]
    fn metric_set_type_converts_between_counter_and_gauge() {
        let cases = [
            (
                MetricValue::Gauge { value: 4.5 },
                "counter",
                MetricValue::Counter { value: 4.5 },
            ),
            (
                MetricValue::Counter { value: 4.5 },
                "gauge",
                MetricValue::Gauge { value: 4.5 },
            ),
            (
                MetricValue::Counter { value: 4.5 },
                "counter",
                MetricValue::Counter { value: 4.5 },
            ),
            (
                MetricValue::Gauge { value: 4.5 },
                "gauge",
                MetricValue::Gauge { value: 4.5 },
            ),
        ];

        for kind in [MetricKind::Absolute, MetricKind::Incremental] {
            for (value, new_type, expected) in cases.clone() {
                let original_field = metric_value_field(&value);
                let metric =
                    Metric::new("name", kind, value).with_tags(Some(metric_tags!("host" => "a")));
                let (target, result) = set_type(metric, new_type.into());
                assert_eq!(result, Ok(()));

                // Later reads in the same program see the new type, and the value stays under the
                // original type until the program ends.
                assert_eq!(
                    target.target_get(&OwnedTargetPath::event(owned_value_path!("type"))),
                    Ok(Some(&Value::from(new_type)))
                );
                assert_eq!(
                    get(&target, owned_value_path!(original_field, "value")),
                    Some(Value::from(4.5))
                );

                let metric = into_metric(target);
                assert_eq!(metric.value(), &expected);
                assert_eq!(metric.kind(), kind);
                assert_eq!(metric.name(), "name");
                assert_eq!(metric.tag_value("host"), Some("a".into()));
            }
        }
    }

    #[test]
    fn metric_set_type_fails_for_invalid_types() {
        let types = r#""counter", "gauge", "set", "distribution", "aggregated_histogram", "aggregated_summary", or "sketch""#;
        for (new_type, error) in [
            (
                Value::from("distribution"),
                ".distribution: required field is missing, a gauge value can't be read as a distribution"
                    .to_owned(),
            ),
            (
                Value::from("Counter"),
                format!(r#".type: expected {types}, got "Counter""#),
            ),
            (Value::from(""), format!(r#".type: expected {types}, got """#)),
            (Value::from(1), format!(".type: expected {types}, got integer")),
        ] {
            let metric = Metric::new(
                "name",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            );
            let (target, result) = set_type(metric, new_type.clone());
            // The program reads what it wrote, and the type is checked when it ends.
            assert_eq!(result, Ok(()));
            assert_eq!(
                target.target_get(&OwnedTargetPath::event(owned_value_path!("type"))),
                Ok(Some(&new_type))
            );
            assert_eq!(
                target.into_events(LogNamespace::Legacy).err(),
                Some(format!("invalid metric at {error}")),
                "{new_type:?}"
            );
        }

        // A missing type is read from the only value field, so a `null` type changes nothing.
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        let (target, result) = set_type(metric.clone(), Value::Null);
        assert_eq!(result, Ok(()));
        assert_eq!(into_metric(target), metric);
    }

    #[test]
    fn metric_set_type_needs_a_value_of_the_new_type() {
        let values = [
            MetricValue::Set {
                values: ["a".to_owned()].into(),
            },
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 1],
                statistic: StatisticKind::Histogram,
            },
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 1],
                count: 1,
                sum: Some(1.0),
            },
            MetricValue::AggregatedSummary {
                quantiles: crate::quantiles![0.5 => 1.0],
                count: 1,
                sum: 1.0,
            },
            MetricValue::Sketch {
                sketch: MetricSketch::AgentDDSketch(AgentDDSketch::with_agent_defaults()),
            },
        ];

        for value in values {
            let noun = metric_type_noun(metric_value_field(&value));
            let metric = Metric::new("name", MetricKind::Absolute, value.clone());

            // Naming the type that the metric already has changes nothing.
            let (target, result) = set_type(metric.clone(), value.as_name().into());
            assert_eq!(result, Ok(()));
            assert_eq!(into_metric(target), metric);

            for new_type in ["counter", "gauge"] {
                let (target, _) = set_type(metric.clone(), new_type.into());
                assert_eq!(
                    target.into_events(LogNamespace::Legacy).err(),
                    Some(format!(
                        "invalid metric at .{new_type}: required field is missing, {noun} value can't be read as a {new_type}"
                    ))
                );
            }
        }
    }

    #[test]
    fn metric_delete_type_reads_the_type_from_the_value() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let mut target = VrlTarget::new(
            Event::Metric(metric.clone()),
            &type_program_info(),
            MetricTagMode::Single,
        );

        assert_eq!(
            target.target_remove(&OwnedTargetPath::event(owned_value_path!("type")), true),
            Ok(Some(Value::from("counter")))
        );
        assert_eq!(into_metric(target), metric);
    }

    #[test]
    fn test_metric_insert_get_multi_value_tag() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        );
        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };

        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Full);

        let value = Value::Array(vec!["a".into(), "".into(), Value::Null, "b".into()]);
        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags", "foo")),
                value,
            )
            .unwrap();

        let vrl_tags_value = target
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap();

        assert_eq!(
            vrl_tags_value,
            &Value::Object(ObjectMap::from([(
                "foo".into(),
                Value::Array(vec!["a".into(), "".into(), Value::Null, "b".into()])
            )]))
        );

        // get single value (should be the last one)
        assert_eq!(into_metric(target).tag_value("foo"), Some("b".into()));
    }

    fn auto_mode_program_info() -> ProgramInfo {
        ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![OwnedTargetPath::event(owned_value_path!("tags"))],
            target_assignments: vec![],
        }
    }

    /// Auto exposes a single-value tag as a plain string -- the same shape
    /// `Single` would produce -- so existing VRL programs that read scalar
    /// tags work unchanged.
    #[test]
    fn metric_auto_read_single_value_tag_returns_string() {
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(metric_tags!("env" => "prod")));

        let info = auto_mode_program_info();
        let target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let tags = target
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap()
            .clone();

        assert_eq!(
            tags,
            Value::Object(ObjectMap::from([("env".into(), Value::from("prod"))])),
        );
    }

    /// Auto exposes a multi-value tag as an array -- the same shape `Full`
    /// would produce -- so multi-value information survives the round trip
    /// instead of being collapsed to the last value.
    #[test]
    fn metric_auto_read_multi_value_tag_returns_array() {
        use super::super::metric::{MetricTags, TagValueSet};
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(BTreeMap::from([(
            "shard".to_string(),
            TagValueSet::from(vec![
                TagValue::from("a".to_string()),
                TagValue::from("b".to_string()),
            ]),
        )]))));

        let info = auto_mode_program_info();
        let target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let tags = target
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap()
            .clone();

        assert_eq!(
            tags,
            Value::Object(ObjectMap::from([(
                "shard".into(),
                Value::Array(vec!["a".into(), "b".into()])
            )])),
        );
    }

    /// Auto reads a mixed metric (one single, one multi) preserving both
    /// shapes -- the property the new mode exists for.
    #[test]
    fn metric_auto_read_mixed_tags_preserves_both_shapes() {
        use super::super::metric::{MetricTags, TagValueSet};
        let mut tags = BTreeMap::new();
        tags.insert(
            "env".to_string(),
            TagValueSet::from(vec!["prod".to_string()]),
        );
        tags.insert(
            "shard".to_string(),
            TagValueSet::from(vec!["a".to_string(), "b".to_string()]),
        );
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(tags)));

        let info = auto_mode_program_info();
        let target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let tags = target
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap()
            .clone();

        assert_eq!(
            tags,
            Value::Object(ObjectMap::from([
                ("env".into(), Value::from("prod")),
                ("shard".into(), Value::Array(vec!["a".into(), "b".into()])),
            ])),
        );
    }

    /// Auto write: assigning a scalar produces a single-value tag (so a VRL
    /// program that did `.tags.env = "staging"` round-trips as `Single`-style).
    #[test]
    fn metric_auto_write_string_creates_single_tag() {
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let info = auto_mode_program_info();
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags", "env")),
                Value::from("staging"),
            )
            .unwrap();

        let metric = into_metric(target);
        let metric_tags = metric.tags().expect("tag should be set");
        let tag_set = metric_tags
            .iter_sets()
            .find(|(k, _)| *k == "env")
            .expect("env tag missing")
            .1;
        assert_eq!(
            tag_set.len(),
            1,
            "scalar assignment must produce a 1-element set"
        );
        assert_eq!(tag_set.as_single(), Some("staging"));
    }

    /// Auto write: assigning an array produces a multi-value tag (the
    /// behaviour `Single` would silently drop and `Full` would force on
    /// every other tag).
    #[test]
    fn metric_auto_write_array_creates_multi_value_tag() {
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let info = auto_mode_program_info();
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags", "shard")),
                Value::Array(vec!["a".into(), "b".into(), "c".into()]),
            )
            .unwrap();

        let metric = into_metric(target);
        let metric_tags = metric.tags().expect("tag should be set");
        let tag_set = metric_tags
            .iter_sets()
            .find(|(k, _)| *k == "shard")
            .expect("shard tag missing")
            .1;
        assert_eq!(tag_set.len(), 3);
        let collected: Vec<Option<&str>> = tag_set.iter().collect();
        assert_eq!(
            collected,
            vec![Some("a"), Some("b"), Some("c")],
            "array assignment must preserve every element"
        );
    }

    /// Auto round-trip across two passes: a length-1 array write reaches the
    /// metric storage as `TagValueSet::Single` (the storage layer never holds
    /// a `Set` with fewer than 2 elements), so when a *subsequent* VRL pass
    /// constructs a new `VrlTarget` around that metric, the tag surfaces as a
    /// scalar string rather than a 1-element array. This pins that behaviour
    /// as intentional -- a true array-shape preserving round-trip needs
    /// `MetricTagMode::Full`.
    ///
    /// Within a single pass, the `VrlTarget` caches writes verbatim in its
    /// precomputed `Value`, so an intra-pass `.tags.region` read sees the
    /// original array; the collapse is observable only across passes.
    #[test]
    fn metric_auto_one_element_array_normalises_to_scalar() {
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let info = auto_mode_program_info();
        let mut first_pass = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        first_pass
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags", "region")),
                Value::Array(vec!["us-east-1".into()]),
            )
            .unwrap();

        let metric = into_metric(first_pass);
        let tag_set = metric
            .tags()
            .expect("tag should be set")
            .iter_sets()
            .find(|(k, _)| *k == "region")
            .expect("region tag missing")
            .1;
        assert_eq!(
            tag_set.len(),
            1,
            "storage layer must collapse a 1-element multi-value tag to a Single",
        );

        let second_pass = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);
        let tags = second_pass
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap()
            .clone();

        assert_eq!(
            tags,
            Value::Object(ObjectMap::from([(
                "region".into(),
                Value::from("us-east-1"),
            )])),
            "a length-1 array written in one Auto pass must read back as a \
             scalar on the next pass",
        );
    }

    /// Auto read: an empty tag set (`len() == 0`) keeps its array shape so a
    /// noop `.tags = .tags` round-trip preserves it. Without this guarantee
    /// an empty multi-value tag would silently morph into a bare single-value
    /// tag through one Auto round-trip.
    #[test]
    fn metric_auto_read_empty_tag_set_returns_array() {
        use super::super::metric::{MetricTags, TagValueSet};
        let mut tags = BTreeMap::new();
        tags.insert("empty".to_string(), TagValueSet::default());
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(tags)));

        let info = auto_mode_program_info();
        let target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let tags = target
            .target_get(&OwnedTargetPath::event(owned_value_path!("tags")))
            .unwrap()
            .unwrap()
            .clone();

        assert_eq!(
            tags,
            Value::Object(ObjectMap::from([("empty".into(), Value::Array(vec![]))])),
            "empty tag set must surface as an empty array, not as null",
        );
    }

    /// Auto write: assigning `null` falls through the scalar path, producing
    /// a single bare tag (matches `Single` semantics so the two modes agree
    /// on the unambiguous case).
    #[test]
    fn metric_auto_write_null_creates_single_bare_tag() {
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let info = auto_mode_program_info();
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("tags", "bare")),
                Value::Null,
            )
            .unwrap();

        let metric = into_metric(target);
        let metric_tags = metric.tags().expect("tag should be set");
        let tag_set = metric_tags
            .iter_sets()
            .find(|(k, _)| *k == "bare")
            .expect("bare tag missing")
            .1;
        assert_eq!(tag_set.len(), 1);
        let collected: Vec<Option<&str>> = tag_set.iter().collect();
        assert_eq!(
            collected,
            vec![None],
            "null must produce a single bare value"
        );
    }

    /// `del(.tags.<field>)` must return the same shape that a read would have
    /// exposed, so moving multi-value tags in `Auto` mode does not silently
    /// drop values.
    #[test]
    fn metric_auto_remove_multi_value_tag_returns_array() {
        use super::super::metric::{MetricTags, TagValue, TagValueSet};
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(BTreeMap::from([(
            "shard".to_string(),
            TagValueSet::from(vec![
                TagValue::from("a".to_string()),
                TagValue::from("b".to_string()),
            ]),
        )]))));

        let info = auto_mode_program_info();
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let removed = target
            .target_remove(
                &OwnedTargetPath::event(owned_value_path!("tags", "shard")),
                true,
            )
            .unwrap()
            .expect("shard tag should be removed");

        assert_eq!(removed, Value::Array(vec!["a".into(), "b".into()]));

        assert!(into_metric(target).tags().is_none());
    }

    /// `del(.tags)` in `Auto` mode must preserve mixed single/multi shapes.
    #[test]
    fn metric_auto_remove_all_tags_preserves_shapes() {
        use super::super::metric::{MetricTags, TagValueSet};
        let mut tags = BTreeMap::new();
        tags.insert(
            "env".to_string(),
            TagValueSet::from(vec!["prod".to_string()]),
        );
        tags.insert(
            "shard".to_string(),
            TagValueSet::from(vec!["a".to_string(), "b".to_string()]),
        );
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(tags)));

        let info = auto_mode_program_info();
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Auto);

        let removed = target
            .target_remove(&OwnedTargetPath::event(owned_value_path!("tags")), true)
            .unwrap()
            .expect("tags should be removed");

        assert_eq!(
            removed,
            Value::Object(ObjectMap::from([
                ("env".into(), Value::from("prod")),
                ("shard".into(), Value::Array(vec!["a".into(), "b".into()]))
            ]))
        );
    }

    /// `del(.tags.<field>)` in `Full` mode must return the full value array.
    #[test]
    fn metric_full_remove_multi_value_tag_returns_array() {
        use super::super::metric::{MetricTags, TagValue, TagValueSet};
        let metric = Metric::new(
            "m",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        )
        .with_tags(Some(MetricTags(BTreeMap::from([(
            "shard".to_string(),
            TagValueSet::from(vec![
                TagValue::from("a".to_string()),
                TagValue::from("b".to_string()),
            ]),
        )]))));

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Full);

        let removed = target
            .target_remove(
                &OwnedTargetPath::event(owned_value_path!("tags", "shard")),
                true,
            )
            .unwrap()
            .expect("shard tag should be removed");

        assert_eq!(removed, Value::Array(vec!["a".into(), "b".into()]));
    }
    fn metric_target_with_queries(value: MetricValue, queries: &[OwnedTargetPath]) -> VrlTarget {
        let metric = Metric::new("m", MetricKind::Absolute, value);
        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: queries.to_vec(),
            target_assignments: vec![],
        };
        VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single)
    }

    fn get(target: &VrlTarget, path: OwnedValuePath) -> Option<Value> {
        target
            .target_get(&OwnedTargetPath::event(path))
            .unwrap()
            .cloned()
    }

    /// One metric of each type, with the VRL field for its value and the expected object.
    ///
    /// The expected objects are written by hand rather than built by the conversion code, so tests
    /// catch a subfield that is missing or converted incorrectly.
    fn metric_value_cases() -> Vec<(MetricValue, &'static str, Value)> {
        let mut sketch = AgentDDSketch::with_agent_defaults();
        sketch.insert_many(&[1.0, 3.0]);

        vec![
            (
                MetricValue::Counter { value: 1.5 },
                "counter",
                Value::from(objectmap! { "value" => 1.5 }),
            ),
            (
                MetricValue::Gauge { value: -2.0 },
                "gauge",
                Value::from(objectmap! { "value" => -2.0 }),
            ),
            (
                MetricValue::Set {
                    values: ["b".to_owned(), "a".to_owned()].into(),
                },
                "set",
                Value::from(objectmap! { "values" => vec!["a", "b"] }),
            ),
            (
                MetricValue::Distribution {
                    samples: crate::samples![1.0 => 2, 4.0 => 1],
                    statistic: StatisticKind::Summary,
                },
                "distribution",
                Value::from(objectmap! {
                    "samples" => vec![
                        Value::from(objectmap! { "value" => 1.0, "rate" => 2 }),
                        Value::from(objectmap! { "value" => 4.0, "rate" => 1 }),
                    ],
                    "statistic" => "summary",
                }),
            ),
            (
                MetricValue::AggregatedHistogram {
                    buckets: crate::buckets![1.0 => 2, f64::INFINITY => 3],
                    count: 5,
                    sum: Some(7.5),
                },
                "aggregated_histogram",
                Value::from(objectmap! {
                    "buckets" => vec![
                        Value::from(objectmap! { "upper_limit" => 1.0, "count" => 2 }),
                        Value::from(objectmap! { "upper_limit" => f64::INFINITY, "count" => 3 }),
                    ],
                    "count" => 5,
                    "sum" => 7.5,
                }),
            ),
            (
                MetricValue::AggregatedSummary {
                    quantiles: crate::quantiles![0.5 => 2.0, 0.99 => 3.0],
                    count: 4,
                    sum: 9.0,
                },
                "aggregated_summary",
                Value::from(objectmap! {
                    "quantiles" => vec![
                        Value::from(objectmap! { "quantile" => 0.5, "value" => 2.0 }),
                        Value::from(objectmap! { "quantile" => 0.99, "value" => 3.0 }),
                    ],
                    "count" => 4,
                    "sum" => 9.0,
                }),
            ),
            (
                MetricValue::Sketch {
                    sketch: MetricSketch::AgentDDSketch(sketch.clone()),
                },
                "sketch",
                Value::from(objectmap! {
                    "count" => 2,
                    "min" => sketch.min().unwrap(),
                    "max" => sketch.max().unwrap(),
                    "sum" => sketch.sum().unwrap(),
                    "avg" => sketch.avg().unwrap(),
                }),
            ),
        ]
    }

    #[test]
    fn metric_value_read_by_type() {
        let cases = metric_value_cases();
        let fields: Vec<_> = cases.iter().map(|(_, field, _)| *field).collect();

        for (value, field, expected) in cases {
            let queries: Vec<_> = fields
                .iter()
                .map(|field| OwnedTargetPath::event(owned_value_path!(*field)))
                .collect();
            let target = metric_target_with_queries(value, &queries);

            assert_eq!(
                get(&target, owned_value_path!(field)),
                Some(expected),
                "{field}"
            );

            // The fields for other types are missing, so they read as `null`.
            for other in fields.iter().filter(|other| **other != field) {
                assert_eq!(get(&target, owned_value_path!(*other)), None, "{field}");
            }
        }
    }

    #[test]
    fn metric_value_direct_and_dynamic_reads_match() {
        // Each read runs in its own program. In one program, `get!(., ...)` would prepare the
        // whole event and hide a subfield that the direct path misses.
        for (value, field, expected) in metric_value_cases() {
            let Value::Object(expected) = expected else {
                panic!("expected an object for {field}");
            };
            for (subfield, expected) in expected {
                for source in [
                    format!(".{field}.{subfield}"),
                    format!(r#"get!(.{field}, ["{subfield}"])"#),
                    format!(r#"get!(., ["{field}", "{subfield}"])"#),
                ] {
                    let (_, result) = run_metric_program(value.clone(), &source);
                    assert_eq!(result, expected, "{source}");
                }
                let source = format!("exists(.{field}.{subfield})");
                let (_, result) = run_metric_program(value.clone(), &source);
                assert_eq!(result, Value::from(true), "{source}");
            }
        }
    }

    #[test]
    fn metric_value_empty_sketch_statistics_are_null() {
        // Unlike a missing histogram sum, the statistics of an empty sketch are present but
        // `null`.
        let empty = MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(AgentDDSketch::with_agent_defaults()),
        };
        let (_, result) = run_metric_program(empty.clone(), ".sketch.min");
        assert_eq!(result, Value::Null);
        let (_, result) = run_metric_program(empty, "exists(.sketch.min)");
        assert_eq!(result, Value::from(true));
    }

    #[test]
    fn metric_value_merges_reads_of_the_same_array() {
        let indexed = [
            OwnedTargetPath::event(owned_value_path!("distribution", "samples", 0, "value")),
            OwnedTargetPath::event(owned_value_path!("distribution", "samples", 1, "rate")),
        ];
        let whole = OwnedTargetPath::event(owned_value_path!("distribution"));

        // Only the indexed reads: only the samples are prepared.
        let target = metric_target_with_queries(distribution_with_samples(), &indexed);
        let cached = cached_field(&target, "distribution").unwrap();
        assert_eq!(
            cached.get(&owned_value_path!("statistic")),
            None,
            "{cached:?}"
        );
        assert_eq!(
            get(
                &target,
                owned_value_path!("distribution", "samples", 1, "rate")
            ),
            Some(Value::from(1))
        );

        // Mixed with a read of the whole value, in either order.
        let full = metric_value_to_vrl_value(&distribution_with_samples());
        for queries in [
            vec![indexed[0].clone(), indexed[1].clone(), whole.clone()],
            vec![whole, indexed[0].clone(), indexed[1].clone()],
        ] {
            let target = metric_target_with_queries(distribution_with_samples(), &queries);
            assert_eq!(cached_field(&target, "distribution"), Some(full.clone()));
        }
    }

    #[test]
    fn metric_value_read_nested_paths() {
        let target = metric_target_with_queries(
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 2],
                count: 2,
                sum: None,
            },
            &[OwnedTargetPath::event(owned_value_path!(
                "aggregated_histogram",
                "buckets"
            ))],
        );

        assert_eq!(
            get(
                &target,
                owned_value_path!("aggregated_histogram", "buckets", 0, "count")
            ),
            Some(Value::from(2))
        );
        // A missing sum is left out, as in the JSON encoding, so it reads as `null` and
        // `exists` is `false`.
        assert_eq!(
            get(&target, owned_value_path!("aggregated_histogram", "sum")),
            None
        );
    }

    #[test]
    fn metric_value_special_numbers() {
        // VRL floats can't hold NaN, so it reads as the string "NaN". Infinities stay floats.
        let floats = [
            (1.5, Value::from(1.5)),
            (f64::NAN, Value::from("NaN")),
            (f64::INFINITY, Value::from(f64::INFINITY)),
            (f64::NEG_INFINITY, Value::from(f64::NEG_INFINITY)),
        ];
        for (input, expected) in floats {
            assert_eq!(metric_float_to_vrl_value(input), expected, "{input}");
        }

        // Counts that don't fit in a VRL integer read as exact decimal strings.
        let counts = [
            (5, Value::from(5)),
            (i64::MAX as u64, Value::from(i64::MAX)),
            (i64::MAX as u64 + 1, Value::from("9223372036854775808")),
            (u64::MAX, Value::from("18446744073709551615")),
        ];
        for (input, expected) in counts {
            assert_eq!(metric_count_to_vrl_value(input), expected, "{input}");
        }

        // Nested fields use these conversions, and a missing sum reads as `null`, not `0`.
        let target = metric_target_with_queries(
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![f64::NAN => u64::MAX],
                count: 1,
                sum: None,
            },
            &[OwnedTargetPath::event(owned_value_path!(
                "aggregated_histogram"
            ))],
        );
        assert_eq!(
            get(
                &target,
                owned_value_path!("aggregated_histogram", "buckets", 0)
            ),
            Some(Value::from(objectmap! {
                "upper_limit" => "NaN",
                "count" => "18446744073709551615",
            }))
        );
        assert_eq!(
            get(&target, owned_value_path!("aggregated_histogram", "sum")),
            None
        );
    }

    #[test]
    fn metric_value_not_computed_for_other_types() {
        // `exists(.gauge)` on a large distribution shouldn't convert every sample.
        let target = metric_target_with_queries(
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 1, 2.0 => 1],
                statistic: StatisticKind::Histogram,
            },
            &[OwnedTargetPath::event(owned_value_path!("gauge"))],
        );
        assert_eq!(get(&target, owned_value_path!("gauge")), None);
        let VrlTarget::Metric { value, .. } = &target else {
            panic!("must be a metric");
        };
        assert_eq!(value.get(&owned_value_path!("distribution")), None);
    }

    #[test]
    fn metric_value_conversion_reading_only_new_type() {
        // The value moves to the field of the new type only when the program ends, so the field of
        // the new type reads as `null` before and after `.type` changes.
        let metric = Metric::new("m", MetricKind::Absolute, MetricValue::Gauge { value: 3.0 });
        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![OwnedTargetPath::event(owned_value_path!(
                "counter", "value"
            ))],
            target_assignments: vec![OwnedTargetPath::event(owned_value_path!("type"))],
        };
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);
        assert_eq!(get(&target, owned_value_path!("counter")), None);

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("type")),
                "counter".into(),
            )
            .unwrap();

        assert_eq!(get(&target, owned_value_path!("counter", "value")), None);
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Counter { value: 3.0 }
        );
    }

    fn cached_field(target: &VrlTarget, field: &str) -> Option<Value> {
        let VrlTarget::Metric { value, .. } = target else {
            panic!("must be a metric");
        };
        value
            .get(&OwnedValuePath::from(vec![OwnedSegment::field(field)]))
            .cloned()
    }

    fn distribution_with_samples() -> MetricValue {
        MetricValue::Distribution {
            samples: crate::samples![1.0 => 1, 2.0 => 1, 3.0 => 1],
            statistic: StatisticKind::Histogram,
        }
    }

    /// Runs a program through the VRL runtime, which also reads the root before running it.
    fn run_metric_program(value: MetricValue, source: &str) -> (VrlTarget, Value) {
        run_metric_program_with_tags(
            value,
            metric_tags!("region" => "eu"),
            MetricTagMode::Single,
            source,
        )
    }

    fn run_metric_program_with_tags(
        value: MetricValue,
        tags: MetricTags,
        tag_mode: MetricTagMode,
        source: &str,
    ) -> (VrlTarget, Value) {
        let program = compile(source);
        let metric = Metric::new("m", MetricKind::Absolute, value).with_tags(Some(tags));
        let mut target = VrlTarget::new(Event::Metric(metric), program.info(), tag_mode);
        let result = vrl::compiler::runtime::Runtime::default()
            .resolve(&mut target, &program, &vrl::compiler::TimeZone::default())
            .unwrap();
        (target, result)
    }

    /// Compiles a program with only the functions these tests use, since `vector_vrl_functions`
    /// depends on this crate.
    fn compile(source: &str) -> vrl::compiler::Program {
        let fns: Vec<Box<dyn vrl::compiler::Function>> = vec![
            Box::new(vrl::stdlib::Contains),
            Box::new(vrl::stdlib::Del),
            Box::new(vrl::stdlib::EncodeJson),
            Box::new(vrl::stdlib::Exists),
            Box::new(vrl::stdlib::Get),
            Box::new(vrl::stdlib::Merge),
            Box::new(vrl::stdlib::Unnest),
        ];
        vrl::compiler::compile(source, &fns).unwrap().program
    }

    /// Runs a program on a metric, and returns the metric that comes out, or the error.
    fn edit_metric(
        metric: Metric,
        tag_mode: MetricTagMode,
        source: &str,
    ) -> Result<Metric, String> {
        let program = compile(source);
        let mut target = VrlTarget::new(Event::Metric(metric), program.info(), tag_mode);
        vrl::compiler::runtime::Runtime::default()
            .resolve(&mut target, &program, &vrl::compiler::TimeZone::default())
            .unwrap();
        match target.into_events(LogNamespace::Legacy)? {
            TargetEvents::One(Event::Metric(metric)) => Ok(metric),
            _ => panic!("must be a metric"),
        }
    }

    #[test]
    fn metric_value_runtime_get_on_tags_skips_value() {
        // `get` records only the path it reads from, so reading a tag doesn't convert the samples.
        for source in [
            r#"get!(.tags, ["region"])"#,
            r#"tags = .tags; get!(tags, ["region"])"#,
        ] {
            let (target, result) = run_metric_program(distribution_with_samples(), source);
            assert_eq!(result, Value::from("eu"), "{source}");
            assert_eq!(cached_field(&target, "distribution"), None, "{source}");
        }
    }

    #[test]
    fn metric_value_runtime_unnest_local_object_skips_value() {
        // Unnesting a local copy of the tags reads only the tags, so the rows don't carry the
        // samples.
        let (target, result) = run_metric_program_with_tags(
            distribution_with_samples(),
            metric_tags!("region" => "eu", "region" => "us"),
            MetricTagMode::Full,
            r#"tag_view = {"tags": .tags}; unnest!(tag_view.tags.region)"#,
        );
        assert_eq!(
            result,
            Value::from(vec![
                Value::from(objectmap! { "tags" => objectmap! { "region" => "eu" } }),
                Value::from(objectmap! { "tags" => objectmap! { "region" => "us" } }),
            ])
        );
        assert_eq!(cached_field(&target, "distribution"), None);
    }

    #[test]
    fn metric_value_runtime_unnest_keeps_metric_fields() {
        // `unnest` records the root, so each row keeps the rest of the metric.
        let (_, result) = run_metric_program_with_tags(
            MetricValue::Gauge { value: 3.0 },
            metric_tags!("region" => "eu", "region" => "us"),
            MetricTagMode::Full,
            "rows = unnest!(.tags.region); [rows[0].name, rows[0].gauge.value]",
        );
        assert_eq!(
            result,
            Value::from(vec![Value::from("m"), Value::from(3.0)])
        );

        let (_, result) = run_metric_program(
            distribution_with_samples(),
            "rows = unnest!(.distribution.samples); [rows[0].name, rows[0].type, rows[0].distribution.samples.value]",
        );
        assert_eq!(
            result,
            Value::from(vec![
                Value::from("m"),
                Value::from("distribution"),
                Value::from(1.0)
            ])
        );
    }

    #[test]
    fn metric_value_runtime_reads_only_what_the_program_reads() {
        // Only a metadata field: the samples aren't converted.
        let (target, result) = run_metric_program(distribution_with_samples(), r#".name == "m""#);
        assert_eq!(result, Value::from(true));
        assert_eq!(cached_field(&target, "distribution"), None);

        // A metadata path with the same name as a value field.
        let (target, result) =
            run_metric_program(distribution_with_samples(), "exists(%distribution)");
        assert_eq!(result, Value::from(false));
        assert_eq!(cached_field(&target, "distribution"), None);

        // A scalar field next to an array: the buckets aren't converted.
        let (target, result) = run_metric_program(
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 1, 2.0 => 2],
                count: 3,
                sum: Some(4.0),
            },
            ".aggregated_histogram.count == 3",
        );
        assert_eq!(result, Value::from(true));
        assert_eq!(
            cached_field(&target, "aggregated_histogram"),
            Some(Value::from(objectmap! { "count" => 3 }))
        );

        // A field that the type doesn't have: nothing is converted.
        let (target, result) =
            run_metric_program(distribution_with_samples(), "exists(.distribution.buckets)");
        assert_eq!(result, Value::from(false));
        assert_eq!(cached_field(&target, "distribution"), None);

        // A missing sum doesn't exist, unlike a sum of zero.
        let histogram = |sum| MetricValue::AggregatedHistogram {
            buckets: crate::buckets![1.0 => 1],
            count: 1,
            sum,
        };
        let (_, result) = run_metric_program(histogram(None), "exists(.aggregated_histogram.sum)");
        assert_eq!(result, Value::from(false));
        let (_, result) =
            run_metric_program(histogram(Some(0.0)), "exists(.aggregated_histogram.sum)");
        assert_eq!(result, Value::from(true));

        // Reading `.` includes the value.
        let (_, result) = run_metric_program(
            distribution_with_samples(),
            r#"contains(encode_json(.), "\"samples\"")"#,
        );
        assert_eq!(result, Value::from(true));
        let (_, result) = run_metric_program(
            MetricValue::Gauge { value: 2.0 },
            r#"get!(., ["gauge", "value"])"#,
        );
        assert_eq!(result, Value::from(2.0));
    }

    #[test]
    fn metric_value_scalar_reads_skip_arrays() {
        let target = metric_target_with_queries(
            distribution_with_samples(),
            &[OwnedTargetPath::event(owned_value_path!(
                "distribution",
                "statistic"
            ))],
        );
        assert_eq!(
            cached_field(&target, "distribution"),
            Some(Value::from(objectmap! { "statistic" => "histogram" }))
        );

        let target = metric_target_with_queries(
            MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 2, 2.0 => 3],
                count: 5,
                sum: None,
            },
            &[
                OwnedTargetPath::event(owned_value_path!("aggregated_histogram", "count")),
                OwnedTargetPath::event(owned_value_path!("aggregated_histogram", "sum")),
            ],
        );
        assert_eq!(
            cached_field(&target, "aggregated_histogram"),
            Some(Value::from(objectmap! { "count" => 5 }))
        );
        assert_eq!(
            get(&target, owned_value_path!("aggregated_histogram", "count")),
            Some(Value::from(5))
        );

        // Reading the samples as well converts them next to the statistic.
        let target = metric_target_with_queries(
            distribution_with_samples(),
            &[
                OwnedTargetPath::event(owned_value_path!("distribution", "statistic")),
                OwnedTargetPath::event(owned_value_path!("distribution", "samples")),
            ],
        );
        assert_eq!(
            get(
                &target,
                owned_value_path!("distribution", "samples", 0, "value")
            ),
            Some(Value::from(1.0))
        );
    }

    #[test]
    fn metric_value_moves_to_the_new_type_when_the_program_ends() {
        let queries = [
            OwnedTargetPath::event(owned_value_path!("type")),
            OwnedTargetPath::event(owned_value_path!("counter", "value")),
            OwnedTargetPath::event(owned_value_path!("gauge", "value")),
            OwnedTargetPath::event_root(),
        ];
        let mut target = metric_target_with_queries(MetricValue::Gauge { value: 3.0 }, &queries);

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("name")),
                "n".into(),
            )
            .unwrap();
        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("type")),
                "counter".into(),
            )
            .unwrap();

        // While the program runs, the object holds what the program wrote.
        let root = target
            .target_get(&OwnedTargetPath::event_root())
            .unwrap()
            .cloned()
            .unwrap();
        assert_eq!(
            root.get(&owned_value_path!("gauge")).cloned(),
            Some(Value::from(objectmap! { "value" => 3.0 }))
        );
        assert_eq!(root.get(&owned_value_path!("counter")), None);
        assert_eq!(
            root.get(&owned_value_path!("type")).cloned(),
            Some(Value::from("counter"))
        );
        assert_eq!(
            root.get(&owned_value_path!("name")).cloned(),
            Some(Value::from("n"))
        );

        let metric = into_metric(target);
        assert_eq!(metric.name(), "n");
        assert_eq!(metric.value(), &MetricValue::Counter { value: 3.0 });
    }

    #[test]
    fn metric_value_write_sets_counter_value() {
        // A negative value on an incremental counter: the metric changes, the next read sees the
        // new float, and the kind is kept.
        let metric = Metric::new(
            "m",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        );
        let mut target = VrlTarget::new(
            Event::Metric(metric),
            &type_program_info(),
            MetricTagMode::Single,
        );

        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("counter", "value")),
                Value::from(-2.5),
            )
            .unwrap();

        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(-2.5))
        );
        let metric = into_metric(target);
        assert_eq!(metric.value(), &MetricValue::Counter { value: -2.5 });
        assert_eq!(metric.kind(), MetricKind::Incremental);
    }

    fn sample(value: impl Into<Value>, rate: impl Into<Value>) -> Value {
        Value::from(objectmap! { "value" => value.into(), "rate" => rate.into() })
    }

    #[test]
    fn metric_value_write_replaces_distribution_samples() {
        let distribution = || {
            metric_target_with_queries(
                MetricValue::Distribution {
                    samples: crate::samples![1.0 => 1],
                    statistic: StatisticKind::Summary,
                },
                &[
                    OwnedTargetPath::event(owned_value_path!("distribution", "samples")),
                    OwnedTargetPath::event(owned_value_path!("distribution", "statistic")),
                ],
            )
        };
        let samples = OwnedTargetPath::event(owned_value_path!("distribution", "samples"));

        // The program reads back what it wrote. When it ends, the integer becomes a float, and
        // rates that add up to exactly the largest total are accepted.
        let mut target = distribution();
        let new_samples = Value::from(vec![sample(2, 1), sample(4.5, i64::from(u32::MAX - 1))]);
        target.target_insert(&samples, new_samples.clone()).unwrap();
        assert_eq!(
            get(&target, owned_value_path!("distribution", "samples")),
            Some(new_samples)
        );
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: crate::samples![2.0 => 1, 4.5 => u32::MAX - 1],
                statistic: StatisticKind::Summary,
            }
        );

        // An empty array removes the samples and keeps the statistic.
        let mut target = distribution();
        target
            .target_insert(&samples, Value::from(Vec::<Value>::new()))
            .unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: vec![],
                statistic: StatisticKind::Summary,
            }
        );
    }

    /// A gauge with a tag, for the edit tests.
    fn gauge() -> Metric {
        Metric::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 42.0 },
        )
        .with_tags(Some(metric_tags!("env" => "prod")))
    }

    /// The bits of the floats in a value, in order, which tell NaNs apart.
    fn float_bits(value: &MetricValue) -> Vec<u64> {
        let floats: Vec<f64> = match value {
            MetricValue::Counter { value } | MetricValue::Gauge { value } => vec![*value],
            MetricValue::Set { .. } | MetricValue::Sketch { .. } => vec![],
            MetricValue::Distribution { samples, .. } => {
                samples.iter().map(|sample| sample.value).collect()
            }
            MetricValue::AggregatedHistogram { buckets, sum, .. } => buckets
                .iter()
                .map(|bucket| bucket.upper_limit)
                .chain(*sum)
                .collect(),
            MetricValue::AggregatedSummary { quantiles, sum, .. } => quantiles
                .iter()
                .flat_map(|quantile| [quantile.quantile, quantile.value])
                .chain([*sum])
                .collect(),
        };
        floats.into_iter().map(f64::to_bits).collect()
    }

    /// Whether two metrics are the same bit for bit. Metric equality treats all NaNs, and floats one
    /// ULP apart, as equal, and ignores the order of tag values. The debug output shows all of these
    /// except the bits of a NaN.
    fn same_bits(a: &Metric, b: &Metric) -> bool {
        format!("{a:?}") == format!("{b:?}") && float_bits(a.value()) == float_bits(b.value())
    }

    /// A sketch with the tag of `gauge()`.
    fn sketch() -> Metric {
        let mut sketch = AgentDDSketch::with_agent_defaults();
        sketch.insert_many(&[1.0, 3.0]);
        gauge().with_value(MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(sketch),
        })
    }

    /// Runs each program on its metric in `single` mode, and checks the metric or the error.
    fn assert_edits(cases: Vec<(Metric, &str, Result<Metric, &str>)>) {
        for (metric, source, expected) in cases {
            let expected = expected.map_err(|error| format!("invalid metric at {error}"));
            assert_eq!(
                edit_metric(metric, MetricTagMode::Single, source),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn metric_edit_errors_name_the_field() {
        // The examples in the docs.
        assert_edits(vec![
            (
                gauge(),
                r#".gauge.value = "abc""#,
                Err(r#".gauge.value: expected a number or "NaN", got "abc""#),
            ),
            (
                gauge(),
                ".tags.code = 200",
                Err(
                    ".tags.code: expected a string, null, or an array of strings and nulls, got integer",
                ),
            ),
            (
                gauge(),
                "del(.name)",
                Err(".name: required field is missing"),
            ),
            (gauge(), ".foo = 1", Err(".foo: unknown field")),
            (
                gauge(),
                ".gauge.vaue = 1",
                Err(".gauge.vaue: unknown field"),
            ),
            (
                gauge(),
                ".counter = del(.gauge)",
                Err(".counter: a gauge can't have a counter value, set .type to change the type"),
            ),
            (
                gauge(),
                r#".type = "counter"; .counter.value = 1; .gauge.value = 2"#,
                Err(".gauge: a counter can't have a gauge value, delete it with del(.gauge)"),
            ),
            (
                gauge(),
                r#".type = "set""#,
                Err(".set: required field is missing, a gauge value can't be read as a set"),
            ),
            (
                sketch(),
                ".sketch.count = 1",
                Err(".sketch: can't be changed"),
            ),
            (
                gauge(),
                ".interval_ms = 0",
                Err(".interval_ms: expected an integer from 1 to 4294967295, got 0"),
            ),
            (gauge(), ". = [.]", Err(".: expected an object, got array")),
        ]);
    }

    #[test]
    fn metric_edits_apply_the_final_object() {
        let with_namespace = gauge().with_namespace(Some("ns"));
        let renamed_counter = gauge()
            .with_name("x")
            .with_value(MetricValue::Counter { value: 5.0 });
        assert_edits(vec![
            (
                gauge(),
                ".name = null",
                Err(".name: required field is missing"),
            ),
            (
                gauge(),
                r#".kind = "gauge""#,
                Err(r#".kind: expected "absolute" or "incremental", got "gauge""#),
            ),
            (with_namespace.clone(), ".namespace = null", Ok(gauge())),
            (with_namespace, "del(.namespace)", Ok(gauge())),
            // A float is truncated, as before.
            (
                gauge(),
                ".interval_ms = 1.9",
                Ok(gauge().with_interval_ms(NonZero::new(1))),
            ),
            // Only the final object counts.
            (
                gauge(),
                r#".foo = 1; .gauge.value = "abc"; .gauge.value = 7; del(.foo)"#,
                Ok(gauge().with_value(MetricValue::Gauge { value: 7.0 })),
            ),
            (gauge(), ".foo = 1; del(.foo)", Ok(gauge())),
            (
                gauge(),
                r#".tags[0] = "x""#,
                Err(".tags: expected an object, got array"),
            ),
            // The same object, built three ways.
            (
                gauge(),
                r#".name = "x"; .type = "counter"; .counter.value = 5; del(.gauge)"#,
                Ok(renamed_counter.clone()),
            ),
            (
                gauge(),
                r#"o = .; o.name = "x"; o.type = "counter"; o.counter = {"value": 5}; del(o.gauge); . = o"#,
                Ok(renamed_counter.clone()),
            ),
            (
                gauge(),
                r#". = merge(., {"name": "x", "type": "counter", "counter": {"value": 5}}); del(.gauge)"#,
                Ok(renamed_counter.clone()),
            ),
            // Without tags and a type, the tags are removed, and the type comes from the value field.
            (
                gauge(),
                r#". = {"name": "x", "kind": "absolute", "counter": {"value": 5}}"#,
                Ok(renamed_counter.with_tags(None)),
            ),
        ]);
    }

    #[test]
    fn metric_edits_change_the_type() {
        let counter = |value| gauge().with_value(MetricValue::Counter { value });
        let histogram = gauge().with_value(MetricValue::AggregatedHistogram {
            buckets: crate::buckets![1.0 => 2],
            count: 2,
            sum: None,
        });
        assert_edits(vec![
            (
                gauge(),
                r#".gauge.value = 43; .type = "counter""#,
                Ok(counter(43.0)),
            ),
            (
                gauge(),
                r#".type = "counter"; .counter.value = 1"#,
                Ok(counter(1.0)),
            ),
            (
                gauge(),
                r#"del(.gauge); .type = "counter""#,
                Err(".counter: required field is missing"),
            ),
            (
                gauge(),
                r#".type = "distribution"; .distribution = {"statistic": "histogram", "samples": [{"value": .gauge.value, "rate": 1}]}"#,
                Ok(gauge().with_value(MetricValue::Distribution {
                    samples: crate::samples![42.0 => 1],
                    statistic: StatisticKind::Histogram,
                })),
            ),
            (
                gauge(),
                r#".type = "sketch""#,
                Err(".type: a gauge can't be changed to a sketch"),
            ),
            // Another name of the same type changes nothing.
            (sketch(), r#".type = "sketch""#, Ok(sketch())),
            (
                histogram.clone(),
                r#".type = "aggregated_histogram""#,
                Ok(histogram),
            ),
            // `del(.type)` reads the type from the only value field.
            (
                gauge(),
                r#".counter = {"value": 1}; del(.gauge)"#,
                Err(".counter: a gauge can't have a counter value, set .type to change the type"),
            ),
            (
                gauge(),
                r#".counter = {"value": 1}; del(.gauge); del(.type)"#,
                Ok(counter(1.0)),
            ),
        ]);
    }

    #[test]
    fn metric_edits_change_the_value() {
        let histogram = |sum| {
            gauge().with_value(MetricValue::AggregatedHistogram {
                buckets: crate::buckets![1.0 => 2, 5.0 => 3],
                count: 5,
                sum,
            })
        };
        let distribution = gauge().with_value(MetricValue::Distribution {
            samples: crate::samples![1.0 => 1, 2.0 => 3],
            statistic: StatisticKind::Histogram,
        });
        // A summary from a source that doesn't check its quantiles.
        let summary = |count| {
            gauge().with_value(MetricValue::AggregatedSummary {
                quantiles: crate::quantiles![0.5 => 2.0, 1.5 => 3.0],
                count,
                sum: 9.0,
            })
        };
        assert_edits(vec![
            // A program can read part of a value and change another part.
            (
                histogram(Some(9.0)),
                ".aggregated_histogram.sum = .aggregated_histogram.count",
                Ok(histogram(Some(5.0))),
            ),
            (
                histogram(Some(9.0)),
                "del(.aggregated_histogram.sum)",
                Ok(histogram(None)),
            ),
            (
                distribution.clone(),
                ".distribution.samples[0].rate = 0",
                Err(
                    ".distribution.samples[0].rate: expected an integer from 1 to 4294967295, got 0",
                ),
            ),
            (
                distribution,
                ".distribution.samples[0].rate = 4294967293",
                Err(".distribution.samples: the sample rates must add up to at most 4294967295"),
            ),
            // Values that didn't change aren't checked again, but each element of a changed array is.
            (
                summary(4),
                ".aggregated_summary.count = 100",
                Ok(summary(100)),
            ),
            (
                summary(4),
                ".aggregated_summary.quantiles[0].value = 1",
                Err(
                    ".aggregated_summary.quantiles[1].quantile: expected a number from 0 to 1, got 1.5",
                ),
            ),
        ]);
    }

    #[test]
    fn metric_tag_edits_in_single_mode() {
        // The program reads `{"env": "b", "host": "h1"}`.
        let metric = gauge().with_tags(Some(metric_tags!(
            "env" => "a",
            "env" => "b",
            "flag" => None::<String>,
            "host" => "h1",
        )));
        let with_tags = |tags| metric.clone().with_tags(Some(tags));
        let service = gauge().with_tags(Some(metric_tags!(
            "service" => "api",
            "flag" => None::<String>,
        )));

        for (metric, source, expected) in [
            (
                &metric,
                r#".tags.host = "h2""#,
                with_tags(metric_tags!(
                    "env" => "a",
                    "env" => "b",
                    "flag" => None::<String>,
                    "host" => "h2",
                )),
            ),
            (
                &metric,
                r#".tags.env = "b""#,
                with_tags(metric_tags!("env" => "b", "flag" => None::<String>, "host" => "h1")),
            ),
            (
                &metric,
                r#".tags = {"host": "h2"}"#,
                with_tags(metric_tags!("host" => "h2")),
            ),
            (
                &metric,
                ".tags = .tags",
                with_tags(metric_tags!("env" => "b", "host" => "h1")),
            ),
            (
                &service,
                r#".tags = {"service": .tags.service}"#,
                gauge().with_tags(Some(metric_tags!("service" => "api"))),
            ),
            (
                &metric,
                "del(.tags.flag)",
                with_tags(metric_tags!("env" => "a", "env" => "b", "host" => "h1")),
            ),
            // Deleting a path that doesn't exist changes nothing.
            (&metric, "del(.[0])", metric.clone()),
            (&metric, "del(.tags[0])", metric.clone()),
            // The old tags don't come back.
            (
                &metric,
                r#"del(.tags); .tags.env = "prod""#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            // Assigning `.` keeps the tags when the new object has the tags that the program sees.
            (
                &metric,
                r#".tags.env = "prod"; . = merge(., {"name": "x"})"#,
                with_tags(metric_tags!("env" => "prod", "flag" => None::<String>, "host" => "h1"))
                    .with_name("x"),
            ),
            (
                &metric,
                r#". = merge(., {"tags": {"env": "prod"}})"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            // An edit to one tag fills in only that tag, but `.` is compared with all the tags.
            (
                &metric,
                r#".tags.env = "prod"; . = {"name": "requests", "kind": "absolute", "gauge": {"value": 42.0}, "tags": {"env": "prod"}}"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            (
                &metric,
                r#".tags.env = "prod"; .tags = {"env": "prod"}"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            (
                &metric,
                "del(.tags.env, compact: true)",
                with_tags(metric_tags!("flag" => None::<String>, "host" => "h1")),
            ),
            (
                &metric,
                r#"del(.tags.missing); . = merge(., {"name": "x"})"#,
                metric.clone().with_name("x"),
            ),
        ] {
            assert_eq!(
                edit_metric(metric.clone(), MetricTagMode::Single, source),
                Ok(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn metric_tag_index_reads_follow_the_tag_mode() {
        let tags = metric_tags!("env" => "a", "env" => "b");
        for (tag_mode, first, exists) in [
            (MetricTagMode::Single, Value::Null, false),
            (MetricTagMode::Full, Value::from("a"), true),
            (MetricTagMode::Auto, Value::from("a"), true),
        ] {
            let (target, result) = run_metric_program_with_tags(
                MetricValue::Gauge { value: 1.0 },
                tags.clone(),
                tag_mode,
                "[.tags.env[0], exists(.tags.env[0])]",
            );
            assert_eq!(
                result,
                Value::from(vec![first, Value::from(exists)]),
                "{tag_mode:?}"
            );
            assert_eq!(into_metric(target).tags(), Some(&tags), "{tag_mode:?}");
        }
    }

    #[test]
    fn metric_tag_edits_keep_the_tags_removed_by_compact() {
        // Deleting the last tag that the program sees removes `.tags`, and the bare tag stays.
        let metric = gauge().with_tags(Some(metric_tags!(
            "host" => "h1",
            "flag" => None::<String>,
        )));
        let flag_only = metric
            .clone()
            .with_tags(Some(metric_tags!("flag" => None::<String>)));
        for (source, expected) in [
            (
                r#"del(.tags.host, compact: true); . = merge(., {"name": "renamed"})"#,
                flag_only.clone().with_name("renamed"),
            ),
            ("del(.tags.host, compact: true); . = .", flag_only.clone()),
            (
                r#"del(.tags.host, compact: true); . = {"name": "renamed", "kind": "absolute", "gauge": {"value": 42.0}}"#,
                flag_only.with_name("renamed"),
            ),
        ] {
            assert_eq!(
                edit_metric(metric.clone(), MetricTagMode::Single, source),
                Ok(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn metric_tag_edits_under_one_tag_in_full_mode() {
        let metric = gauge().with_tags(Some(metric_tags!(
            "env" => "a",
            "env" => "b",
            "host" => "h1",
        )));
        for (source, expected) in [
            (
                "del(.tags.env[0])",
                metric_tags!("env" => "b", "host" => "h1"),
            ),
            (
                r#".tags.env[1] = "c""#,
                metric_tags!("env" => "a", "env" => "c", "host" => "h1"),
            ),
            ("del(.tags.env[5])", metric.tags().unwrap().clone()),
        ] {
            let edited = edit_metric(metric.clone(), MetricTagMode::Full, source).unwrap();
            assert_eq!(edited.tags(), Some(&expected), "{source}");
        }
    }

    #[test]
    fn metric_tag_edits_leave_the_value_out() {
        let (target, _) = run_metric_program(distribution_with_samples(), r#".tags.region = "us""#);
        assert_eq!(cached_field(&target, "distribution"), None);

        let metric = into_metric(target);
        assert_eq!(metric.value(), &distribution_with_samples());
        assert_eq!(metric.tag_value("region"), Some("us".into()));
    }

    #[test]
    fn metric_edits_keep_the_bits_of_unchanged_nans() {
        // Prometheus marks stale samples with this NaN.
        let stale = f64::from_bits(0x7ff0_0000_0000_0002);
        let gauge_with = |value| gauge().with_value(MetricValue::Gauge { value });
        let histogram = gauge().with_value(MetricValue::AggregatedHistogram {
            buckets: crate::buckets![1.0 => 1],
            count: 1,
            sum: Some(stale),
        });
        let distribution = gauge().with_value(MetricValue::Distribution {
            samples: crate::samples![stale => 1, 2.0 => 1],
            statistic: StatisticKind::Histogram,
        });

        for (metric, source, expected) in [
            (gauge_with(stale), r#".tags.env = "x""#, vec![stale]),
            (gauge_with(stale), ". = .", vec![stale]),
            (gauge_with(stale), r#".type = "counter""#, vec![stale]),
            // The program writes what it read, so the value doesn't change.
            (gauge_with(stale), r#".gauge.value = "NaN""#, vec![stale]),
            (gauge_with(1.0), r#".gauge.value = "NaN""#, vec![f64::NAN]),
            (
                histogram,
                ".aggregated_histogram.count = 2",
                vec![1.0, stale],
            ),
            // A changed array is read as a whole.
            (
                distribution,
                ".distribution.samples[1].rate = 2",
                vec![f64::NAN, 2.0],
            ),
        ] {
            let metric = edit_metric(metric, MetricTagMode::Single, source).unwrap();
            let expected: Vec<_> = expected.into_iter().map(f64::to_bits).collect();
            assert_eq!(float_bits(metric.value()), expected, "{source}");
        }
    }

    #[quickcheck]
    fn metric_round_trips_through_vrl(metric: Metric, tags: MetricTags) -> bool {
        // `Arbitrary` for `Metric` only makes tags with one value.
        let metric = metric.with_tags(tags.as_option());
        [
            (MetricTagMode::Single, ". = ."),
            (MetricTagMode::Full, ". = ."),
            (MetricTagMode::Auto, ". = ."),
            (MetricTagMode::Full, ".tags = .tags"),
            (MetricTagMode::Auto, ".tags = .tags"),
        ]
        .into_iter()
        .all(|(tag_mode, source)| {
            edit_metric(metric.clone(), tag_mode, source)
                .is_ok_and(|edited| same_bits(&edited, &metric))
        })
    }

    #[quickcheck]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "quickcheck passes arguments by value"
    )]
    fn metric_value_parses_back(value: MetricValue) -> TestResult {
        // The object of a sketch holds only its summary statistics.
        if matches!(value, MetricValue::Sketch { .. }) {
            return TestResult::discard();
        }
        let parsed = metric_value_from_vrl(
            metric_value_field(&value),
            &metric_value_to_vrl_value(&value),
            None,
        );
        // `Arbitrary` makes values that new values can't have.
        let breaks_rules = match &value {
            MetricValue::Distribution { samples, .. } => {
                samples.iter().any(|sample| sample.rate == 0)
                    || samples
                        .iter()
                        .try_fold(0_u32, |total, sample| total.checked_add(sample.rate))
                        .is_none()
            }
            MetricValue::AggregatedSummary { quantiles, .. } => quantiles
                .iter()
                .any(|quantile| !(0.0..=1.0).contains(&quantile.quantile)),
            _ => false,
        };
        TestResult::from_bool(match parsed {
            Err(_) => breaks_rules,
            // NaNs become plain NaNs.
            Ok(parsed) => {
                let expected: Vec<_> = float_bits(&value)
                    .into_iter()
                    .map(|bits| {
                        if f64::from_bits(bits).is_nan() {
                            f64::NAN.to_bits()
                        } else {
                            bits
                        }
                    })
                    .collect();
                !breaks_rules
                    && format!("{parsed:?}") == format!("{value:?}")
                    && float_bits(&parsed) == expected
            }
        })
    }
}
