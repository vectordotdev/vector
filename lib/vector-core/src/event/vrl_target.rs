use std::{collections::BTreeMap, convert::TryFrom, marker::PhantomData};

use lookup::{OwnedTargetPath, PathPrefix, lookup_v2::OwnedSegment};
use smallvec::SmallVec;
use vrl::{
    compiler::{ProgramInfo, SecretTarget, Target},
    prelude::Collection,
    value::{Kind, ObjectMap, Value},
};

use super::{
    Event, EventMetadata, LogEvent, Metric, MetricValue, TraceEvent,
    metric::{Bucket, MetricSketch, MetricTags, Quantile, Sample, StatisticKind, TagValueSet},
};
use crate::{
    config::{LogNamespace, log_schema},
    schema::Definition,
};

mod metric_edits;

pub use metric_edits::MetricEdits;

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

/// How metric tags are exposed to and accepted from VRL or Lua.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum MetricTagMode {
    /// Tags are exposed as single strings (last value wins for multi-value
    /// tags); writes always produce single-value tags.
    #[default]
    Single,
    /// Tags are always exposed as arrays; writes always produce multi-value
    /// tags regardless of whether the assigned value is scalar or array.
    Full,
    /// Tags are exposed using their underlying shape: single-value tags as
    /// strings, multi-value tags as arrays. Writes: scalar values produce
    /// single-value tags; arrays of length >= 2 produce multi-value tags.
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
    /// VRL edits a draft of the metric in `value`. `metric` stays unchanged until `commit`.
    Metric {
        metric: Metric,
        value: Value,
        tag_mode: MetricTagMode,
        edits: MetricEdits,
    },
    Trace(Value, EventMetadata),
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

                VrlTarget::Metric {
                    metric,
                    value,
                    tag_mode,
                    edits: MetricEdits::default(),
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
    pub fn into_events(self, log_namespace: LogNamespace) -> TargetEvents {
        match self {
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
            VrlTarget::Metric { metric, .. } => TargetEvents::One(Event::Metric(metric)),
        }
    }

    /// Applies the edits that the VRL program made to a metric.
    ///
    /// A metric keeps its original fields while the program runs, and its edits only reach it
    /// here, all together. Call this after the program succeeds and before `into_events`. Logs
    /// and traces are edited in place, so they have nothing to commit.
    ///
    /// # Errors
    ///
    /// Returns an error, and leaves the metric unchanged, if the edits don't produce a valid
    /// metric.
    pub fn commit(&mut self) -> Result<(), String> {
        match self {
            VrlTarget::Metric {
                metric,
                value,
                tag_mode,
                edits,
            } => {
                metric_edits::commit(metric, value, edits, *tag_mode)?;
                edits.clear();
                Ok(())
            }
            VrlTarget::LogEvent(..) | VrlTarget::Trace(..) => Ok(()),
        }
    }

    /// Returns the event as it was before the VRL program ran, if the target kept it.
    ///
    /// A metric target keeps the original metric until `commit`, so it can return it after a
    /// program fails, aborts, or makes invalid edits, without a copy made in advance. Logs and
    /// traces are edited in place, so this returns `None` for them.
    pub fn into_original_event(self) -> Option<Event> {
        match self {
            VrlTarget::Metric {
                mut metric,
                mut edits,
                ..
            } => {
                if let Some(metadata) = edits.take_original_metadata() {
                    *metric.metadata_mut() = metadata;
                }
                Some(Event::Metric(metric))
            }
            VrlTarget::LogEvent(..) | VrlTarget::Trace(..) => None,
        }
    }

    /// Keeps a copy of a metric's metadata before VRL first changes it, to restore on rollback.
    fn save_original_metadata(&mut self) {
        if let VrlTarget::Metric { metric, edits, .. } = self {
            edits.save_metadata(metric.metadata());
        }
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
                    value: draft,
                    tag_mode,
                    edits,
                } => {
                    metric_edits::touch(metric, draft, edits, *tag_mode, path);
                    if path.is_root() {
                        *draft = value;
                    } else {
                        draft.insert(path, value);
                    }
                    if is_metric_type_path(target_path) {
                        metric_edits::follow_type_change(metric, draft, edits, *tag_mode);
                    }
                    Ok(())
                }
            },
            PathPrefix::Metadata => {
                self.save_original_metadata();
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
                VrlTarget::Metric {
                    metric,
                    value: draft,
                    tag_mode,
                    edits,
                } => {
                    metric_edits::touch(metric, draft, edits, *tag_mode, &target_path.path);
                    Ok(draft.get_mut(&target_path.path))
                }
            },
            PathPrefix::Metadata => {
                self.save_original_metadata();
                Ok(self.metadata_mut().value_mut().get_mut(&target_path.path))
            }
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
                    value: draft,
                    tag_mode,
                    edits,
                } => {
                    metric_edits::touch(metric, draft, edits, *tag_mode, &target_path.path);
                    edits.record_deletion(&target_path.path);
                    if target_path.path.is_root() {
                        Ok(Some(std::mem::replace(
                            draft,
                            Value::Object(ObjectMap::default()),
                        )))
                    } else {
                        Ok(draft.remove(&target_path.path, compact))
                    }
                }
            },
            PathPrefix::Metadata => {
                self.save_original_metadata();
                Ok(self
                    .metadata_mut()
                    .value_mut()
                    .remove(&target_path.path, compact))
            }
        }
    }
}

impl SecretTarget for VrlTarget {
    fn get_secret(&self, key: &str) -> Option<&str> {
        self.metadata().secrets().get_secret(key)
    }

    fn insert_secret(&mut self, key: &str, value: &str) {
        self.save_original_metadata();
        self.metadata_mut().secrets_mut().insert_secret(key, value);
    }

    fn remove_secret(&mut self, key: &str) {
        self.save_original_metadata();
        self.metadata_mut().secrets_mut().remove_secret(key);
    }
}

struct MetricProperty {
    property: &'static str,
    getter: fn(&Metric) -> Option<Value>,
    set: bool,
}

impl MetricProperty {
    fn new(property: &'static str, getter: fn(&Metric) -> Option<Value>) -> Self {
        Self {
            property,
            getter,
            set: false,
        }
    }

    fn insert(&mut self, metric: &Metric, map: &mut ObjectMap) {
        if self.set {
            return;
        }
        if let Some(value) = (self.getter)(metric) {
            map.insert(self.property.into(), value);
            self.set = true;
        }
    }
}

fn get_single_value_tags(metric: &Metric) -> Option<Value> {
    metric
        .tags()
        .cloned()
        .map(|tags| metric_tags_to_vrl_value(tags, MetricTagMode::Single))
}

fn get_multi_value_tags(metric: &Metric) -> Option<Value> {
    metric
        .tags()
        .cloned()
        .map(|tags| metric_tags_to_vrl_value(tags, MetricTagMode::Full))
}

/// `Auto` keeps the underlying shape: a tag with exactly one value renders
/// as a scalar (string for `Value(_)`, null for `Bare`), and a tag with two
/// or more values renders as an array. The discriminator must be `len()` --
/// `as_single()` deliberately collapses multi-value sets to their last
/// value to support `Single`-mode semantics, which is the opposite of what
/// we want here.
fn get_auto_value_tags(metric: &Metric) -> Option<Value> {
    metric
        .tags()
        .cloned()
        .map(|tags| metric_tags_to_vrl_value(tags, MetricTagMode::Auto))
}

fn tag_ref_to_vrl_value(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

fn tag_value_set_to_vrl_value(tag_set: &TagValueSet, tag_mode: MetricTagMode) -> Value {
    match tag_mode {
        MetricTagMode::Single => tag_set.as_single().map_or(Value::Null, Value::from),
        MetricTagMode::Full => Value::Array(tag_set.iter().map(tag_ref_to_vrl_value).collect()),
        MetricTagMode::Auto => match tag_set.len() {
            1 => match tag_set.iter().next() {
                Some(Some(s)) => Value::from(s),
                _ => Value::Null,
            },
            _ => Value::Array(tag_set.iter().map(tag_ref_to_vrl_value).collect()),
        },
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

/// Returns `true` if the path is `.type`.
fn is_metric_type_path(target_path: &OwnedTargetPath) -> bool {
    target_path.prefix == PathPrefix::Event
        && matches!(target_path.path.segments.as_slice(), [OwnedSegment::Field(field)] if field.as_ref() == "type")
}

/// pre-compute the `Value` structure of the metric.
///
/// This structure is partially populated based on the fields accessed by
/// the VRL program as informed by `ProgramInfo`.
fn precompute_metric_value(metric: &Metric, info: &ProgramInfo, tag_mode: MetricTagMode) -> Value {
    let mut name = MetricProperty::new("name", |metric| Some(metric.name().to_owned().into()));
    let mut kind = MetricProperty::new("kind", |metric| Some(metric.kind().into()));
    let mut type_ = MetricProperty::new("type", |metric| Some(metric.value().as_name().into()));
    let mut namespace = MetricProperty::new("namespace", |metric| {
        metric.namespace().map(String::from).map(Into::into)
    });
    let mut interval_ms =
        MetricProperty::new("interval_ms", |metric| metric.interval_ms().map(Into::into));
    let mut timestamp =
        MetricProperty::new("timestamp", |metric| metric.timestamp().map(Into::into));
    let mut tags = MetricProperty::new(
        "tags",
        match tag_mode {
            MetricTagMode::Single => get_single_value_tags,
            MetricTagMode::Full => get_multi_value_tags,
            MetricTagMode::Auto => get_auto_value_tags,
        },
    );

    let mut map = ObjectMap::default();
    let value_field = metric_value_field(metric.value());
    // A counter or gauge can be converted to the other type with `.type`. In that case, reading
    // the field of either type needs the value, so that it can be moved on conversion.
    let convertible = matches!(
        metric.value(),
        MetricValue::Counter { .. } | MetricValue::Gauge { .. }
    ) && info.target_assignments.iter().any(is_metric_type_path);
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
            let mut properties = [
                &mut name,
                &mut kind,
                &mut type_,
                &mut namespace,
                &mut interval_ms,
                &mut timestamp,
                &mut tags,
            ];
            for property in &mut properties {
                property.insert(metric, &mut map);
            }
            value_full = true;
            continue;
        }

        // For non-root paths, we continuously populate the value with the
        // relevant data.
        if let Some(OwnedSegment::Field(field)) = target_path.path.segments.first() {
            // Reading the field for the current type prepares the value. Fields for other types
            // read as `null`, so they don't, unless the type can be converted to them.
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
                } else if convertible && matches!(field.as_ref(), "counter" | "gauge") {
                    value_full = true;
                }
                continue;
            }
            let property = match field.as_ref() {
                "name" => Some(&mut name),
                "kind" => Some(&mut kind),
                "type" => Some(&mut type_),
                "namespace" => Some(&mut namespace),
                "timestamp" => Some(&mut timestamp),
                "interval_ms" => Some(&mut interval_ms),
                "tags" => Some(&mut tags),
                _ => None,
            };
            if let Some(property) = property {
                property.insert(metric, &mut map);
            }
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
    use std::num::NonZero;

    use chrono::{Utc, offset::TimeZone};
    use lookup::{OwnedValuePath, owned_value_path};
    use similar_asserts::assert_eq;
    use vrl::{btreemap, event_path, objectmap, value::kind::Index};

    use super::{
        super::{MetricKind, metric::TagValue},
        *,
    };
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
                match target.into_events(LogNamespace::Legacy) {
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
                match target.into_events(LogNamespace::Legacy) {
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

        match target.into_events(LogNamespace::Legacy) {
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
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);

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
        target.commit().unwrap();

        match target {
            VrlTarget::Metric { metric, .. } => {
                assert!(metric.tags().is_some());
                assert_eq!(metric.tags().unwrap(), &crate::metric_tags!("a" => "b"));
            }
            _ => panic!("must be a metric"),
        }
    }

    #[test]
    fn metric_unknown_fields_are_temporary() {
        // A field that isn't part of a metric, such as one that a program shared with logs sets,
        // can be written and read back, and is dropped on commit.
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
        let mut target =
            VrlTarget::new(Event::Metric(metric.clone()), &info, MetricTagMode::Single);
        let zork = OwnedTargetPath::event(owned_value_path!("zork"));

        assert_eq!(target.target_get(&zork), Ok(None));
        target.target_insert(&zork, "thing".into()).unwrap();
        assert_eq!(target.target_get(&zork), Ok(Some(&Value::from("thing"))));
        assert_eq!(
            target.target_get(&OwnedTargetPath::event(owned_value_path!(
                "tags", "foo", "flork"
            ))),
            Ok(None)
        );

        target.commit().unwrap();
        assert_eq!(into_metric(target), metric);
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
        target
            .target_insert(&OwnedTargetPath::event(owned_value_path!("type")), new_type)
            .unwrap();
        let result = target.commit();
        (target, result)
    }

    fn into_metric(target: VrlTarget) -> Metric {
        match target.into_events(LogNamespace::Legacy) {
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
                let metric =
                    Metric::new("name", kind, value).with_tags(Some(metric_tags!("host" => "a")));
                let (target, result) = set_type(metric, new_type.into());
                assert_eq!(result, Ok(()));

                // Later reads in the same program see the new type, with the value under it.
                assert_eq!(
                    target.target_get(&OwnedTargetPath::event(owned_value_path!("type"))),
                    Ok(Some(&Value::from(new_type)))
                );
                assert_eq!(
                    get(&target, owned_value_path!(new_type, "value")),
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
    fn metric_set_type_rejects_invalid_values() {
        for new_type in [
            Value::from("distribution"),
            Value::from("set"),
            Value::from("Counter"),
            Value::from(""),
            Value::from(1),
            Value::Null,
        ] {
            let metric = Metric::new(
                "name",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            );
            let (target, result) = set_type(metric, new_type.clone());
            assert_eq!(
                result,
                Err(format!(
                    "`type` must be `counter` or `gauge`, got {}",
                    new_type.kind_str()
                )),
                "{new_type:?}"
            );
            // The program reads what it wrote, but the metric is left unchanged.
            assert_eq!(
                target.target_get(&OwnedTargetPath::event(owned_value_path!("type"))),
                Ok(Some(&new_type)),
                "{new_type:?}"
            );
            assert_eq!(
                into_metric(target).value(),
                &MetricValue::Gauge { value: 1.0 },
                "{new_type:?}"
            );
        }
    }

    #[test]
    fn metric_set_type_rejects_non_scalar_metrics() {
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
            let name = value.as_name();
            for new_type in ["counter", "gauge"] {
                let metric = Metric::new("name", MetricKind::Absolute, value.clone());
                let (target, result) = set_type(metric, new_type.into());
                assert_eq!(
                    result,
                    Err(format!(
                        "`type` can only change on a counter or a gauge, not on a {name} metric"
                    ))
                );
                assert_eq!(into_metric(target).value(), &value);
            }

            // Setting the current type leaves the metric unchanged.
            let metric = Metric::new("name", MetricKind::Absolute, value.clone());
            let (target, result) = set_type(metric, name.into());
            assert_eq!(result, Ok(()), "{name}");
            assert_eq!(into_metric(target).value(), &value);
        }
    }

    #[test]
    fn metric_remove_type_is_an_error() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        );
        let mut target = VrlTarget::new(
            Event::Metric(metric),
            &type_program_info(),
            MetricTagMode::Single,
        );

        assert_eq!(
            target.target_remove(&OwnedTargetPath::event(owned_value_path!("type")), true),
            Ok(Some(Value::from("counter")))
        );
        assert_eq!(target.commit(), Err("`type` is required".to_owned()));
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Counter { value: 1.0 }
        );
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

        target.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = target else {
            unreachable!()
        };

        // get single value (should be the last one)
        assert_eq!(metric.tag_value("foo"), Some("b".into()));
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

        target.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = target else {
            unreachable!()
        };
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

        target.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = target else {
            unreachable!()
        };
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

        first_pass.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = first_pass else {
            unreachable!()
        };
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

        target.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = target else {
            unreachable!()
        };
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

        target.commit().unwrap();
        let VrlTarget::Metric { metric, .. } = target else {
            unreachable!()
        };
        assert!(metric.tags().is_none());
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

        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(3.0))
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
        let metric = Metric::new("m", MetricKind::Absolute, value).with_tags(Some(tags));
        run_program_on_metric(metric, tag_mode, source)
    }

    fn run_program_on_metric(
        metric: Metric,
        tag_mode: MetricTagMode,
        source: &str,
    ) -> (VrlTarget, Value) {
        // Only the functions these tests use, since `vector_vrl_functions` depends on this crate.
        let fns: Vec<Box<dyn vrl::compiler::Function>> = vec![
            Box::new(vrl::stdlib::Contains),
            Box::new(vrl::stdlib::Del),
            Box::new(vrl::stdlib::EncodeJson),
            Box::new(vrl::stdlib::Exists),
            Box::new(vrl::stdlib::Get),
            Box::new(vrl::stdlib::Merge),
            Box::new(vrl::stdlib::Unnest),
        ];
        let program = vrl::compiler::compile(source, &fns).unwrap().program;
        let mut target = VrlTarget::new(Event::Metric(metric), program.info(), tag_mode);
        let result = vrl::compiler::runtime::Runtime::default()
            .resolve(&mut target, &program, &vrl::compiler::TimeZone::default())
            .unwrap();
        (target, result)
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
    fn metric_value_follows_type_conversion() {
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

        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(3.0))
        );
        assert_eq!(get(&target, owned_value_path!("gauge")), None);
        let root = target
            .target_get(&OwnedTargetPath::event_root())
            .unwrap()
            .cloned()
            .unwrap();
        assert_eq!(root.get(&owned_value_path!("gauge")), None);
        assert_eq!(
            root.get(&owned_value_path!("counter")).cloned(),
            Some(Value::from(objectmap! { "value" => 3.0 }))
        );
        assert_eq!(
            root.get(&owned_value_path!("type")).cloned(),
            Some(Value::from("counter"))
        );
        assert_eq!(
            root.get(&owned_value_path!("name")).cloned(),
            Some(Value::from("n"))
        );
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
        target.commit().unwrap();
        let metric = into_metric(target);
        assert_eq!(metric.value(), &MetricValue::Counter { value: -2.5 });
        assert_eq!(metric.kind(), MetricKind::Incremental);
    }

    #[test]
    fn metric_value_invalid_edits_fail_commit() {
        // Edits apply to the draft, so the program reads what it wrote. Commit checks the result,
        // and an invalid one leaves the metric unchanged.
        let gauge = MetricValue::Gauge { value: 1.0 };
        let histogram = MetricValue::AggregatedHistogram {
            buckets: crate::buckets![1.0 => 1],
            count: 1,
            sum: None,
        };
        let cases = [
            (
                gauge.clone(),
                owned_value_path!("gauge", "value"),
                Some(Value::from("high")),
                "`gauge.value` must be a number, got string",
            ),
            (
                gauge.clone(),
                owned_value_path!("gauge", "other"),
                Some(Value::from(2.0)),
                "`gauge` has no `other` field",
            ),
            (
                gauge.clone(),
                owned_value_path!("counter", "value"),
                Some(Value::from(2.0)),
                "a gauge metric has no `counter` field",
            ),
            (
                gauge.clone(),
                owned_value_path!("gauge"),
                None,
                "`gauge` is required",
            ),
            (
                gauge,
                owned_value_path!("gauge", "value"),
                None,
                "`gauge.value` is required",
            ),
            (
                distribution_with_samples(),
                owned_value_path!("distribution", "value"),
                Some(Value::from(1.0)),
                "`distribution` has no `value` field",
            ),
            (
                histogram,
                owned_value_path!("aggregated_histogram", "buckets"),
                Some(Value::from(vec![Value::from(
                    objectmap! { "upper_limit" => 2.0, "count" => 1 },
                )])),
                "`aggregated_histogram` is read-only",
            ),
        ];

        for (value, path, new_value, error) in cases {
            let mut target = metric_target_with_queries(value.clone(), &[]);
            let target_path = OwnedTargetPath::event(path.clone());
            match &new_value {
                Some(new_value) => target
                    .target_insert(&target_path, new_value.clone())
                    .unwrap(),
                None => {
                    target.target_remove(&target_path, false).unwrap();
                }
            }
            assert_eq!(get(&target, path.clone()), new_value, "{path}");
            assert_eq!(target.commit(), Err(error.to_owned()), "{path}");
            assert_eq!(into_metric(target).value(), &value, "{path}");
        }
    }

    #[test]
    fn metric_value_whole_object_write() {
        let mut target = metric_target_with_queries(MetricValue::Gauge { value: 1.0 }, &[]);
        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("gauge")),
                Value::from(objectmap! { "value" => 2 }),
            )
            .unwrap();
        target.commit().unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Gauge { value: 2.0 }
        );
    }

    #[test]
    fn metric_value_write_and_type_conversion() {
        let new_target = || {
            let metric = Metric::new("m", MetricKind::Absolute, MetricValue::Gauge { value: 1.0 });
            VrlTarget::new(
                Event::Metric(metric),
                &type_program_info(),
                MetricTagMode::Single,
            )
        };
        let insert = |target: &mut VrlTarget, path: OwnedValuePath, value: Value| {
            target.target_insert(&OwnedTargetPath::event(path), value)
        };

        // Written before converting: the counter carries the new value.
        let mut target = new_target();
        insert(&mut target, owned_value_path!("gauge", "value"), 5.0.into()).unwrap();
        insert(&mut target, owned_value_path!("type"), "counter".into()).unwrap();
        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(5.0))
        );
        assert_eq!(get(&target, owned_value_path!("gauge")), None);
        target.commit().unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Counter { value: 5.0 }
        );

        // Converted before writing: `.counter.value` takes the new value, but a counter has no
        // `.gauge`, so writing it too fails the commit and leaves the metric unchanged.
        let mut target = new_target();
        insert(&mut target, owned_value_path!("type"), "counter".into()).unwrap();
        insert(
            &mut target,
            owned_value_path!("counter", "value"),
            5.0.into(),
        )
        .unwrap();
        insert(&mut target, owned_value_path!("gauge", "value"), 6.0.into()).unwrap();
        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(5.0))
        );
        assert_eq!(
            target.commit(),
            Err("a counter metric has no `gauge` field".to_owned())
        );
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Gauge { value: 1.0 }
        );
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
                &[],
            )
        };
        let samples = OwnedTargetPath::event(owned_value_path!("distribution", "samples"));

        // The program reads the samples as written, the metric stores floats, and rates that add
        // up to exactly the largest total are accepted.
        let mut target = distribution();
        let new_samples = Value::from(vec![sample(2, 1), sample(4.5, i64::from(u32::MAX - 1))]);
        target.target_insert(&samples, new_samples.clone()).unwrap();
        assert_eq!(
            get(&target, owned_value_path!("distribution", "samples")),
            Some(new_samples)
        );
        target.commit().unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: vec![
                    Sample {
                        value: 2.0,
                        rate: 1
                    },
                    Sample {
                        value: 4.5,
                        rate: u32::MAX - 1
                    },
                ],
                statistic: StatisticKind::Summary,
            }
        );

        // An empty array removes the samples and keeps the statistic.
        let mut target = distribution();
        target
            .target_insert(&samples, Value::from(Vec::<Value>::new()))
            .unwrap();
        assert_eq!(
            get(&target, owned_value_path!("distribution", "statistic")),
            Some(Value::from("summary"))
        );
        target.commit().unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: vec![],
                statistic: StatisticKind::Summary,
            }
        );
    }

    #[test]
    fn metric_value_invalid_samples_fail_commit() {
        // The first sample is valid and the second isn't.
        let samples = OwnedTargetPath::event(owned_value_path!("distribution", "samples"));
        let mut invalid_edits = [
            Value::from(2.0),
            Value::from(objectmap! { "value" => 2.0 }),
            Value::from(objectmap! { "rate" => 1 }),
            Value::from(objectmap! { "value" => 2.0, "rate" => 1, "extra" => 1 }),
            sample("high", 1),
            sample(2.0, 1.0),
            sample(2.0, 0),
            sample(2.0, -1),
            sample(2.0, i64::from(u32::MAX) + 1),
            // Valid on its own, but the rates of both samples add up to more than a `u32`.
            sample(2.0, i64::from(u32::MAX)),
        ]
        .into_iter()
        .map(|invalid| (samples.clone(), Value::from(vec![sample(1.5, 1), invalid])))
        .collect::<Vec<_>>();
        invalid_edits.extend([
            (samples, Value::from(2.0)),
            // The statistic is read-only.
            (
                OwnedTargetPath::event(owned_value_path!("distribution", "statistic")),
                Value::from("summary"),
            ),
            (
                OwnedTargetPath::event(owned_value_path!("distribution")),
                Value::from(objectmap! {
                    "samples" => vec![sample(1.5, 1)],
                    "statistic" => "summary",
                }),
            ),
        ]);

        for (path, value) in invalid_edits {
            let mut target = metric_target_with_queries(distribution_with_samples(), &[]);
            target.target_insert(&path, value.clone()).unwrap();
            assert!(target.commit().is_err(), "{path} = {value:?}");
            assert_eq!(into_metric(target).value(), &distribution_with_samples());
        }
    }

    #[test]
    fn metric_value_single_sample_write() {
        let mut target = metric_target_with_queries(distribution_with_samples(), &[]);
        target
            .target_insert(
                &OwnedTargetPath::event(owned_value_path!("distribution", "samples", 0, "value")),
                Value::from(5.0),
            )
            .unwrap();
        target.commit().unwrap();
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: crate::samples![5.0 => 1, 2.0 => 1, 3.0 => 1],
                statistic: StatisticKind::Histogram,
            }
        );
    }

    /// Runs a program on a metric, commits its edits, and returns the committed metric.
    fn commit_program(
        metric: Metric,
        tag_mode: MetricTagMode,
        source: &str,
    ) -> Result<Metric, String> {
        let (mut target, _) = run_program_on_metric(metric, tag_mode, source);
        target.commit()?;
        Ok(into_metric(target))
    }

    fn gauge_metric(value: f64) -> Metric {
        Metric::new("m", MetricKind::Absolute, MetricValue::Gauge { value })
    }

    #[test]
    fn metric_edits_of_absent_fields() {
        // A field that the metric doesn't have reads as `null`. Writing that back, or deleting a
        // field that isn't there, changes nothing. The value of a gauge isn't read here, so the
        // draft doesn't hold it.
        for source in [
            ".tags = .tags",
            ".namespace = .namespace",
            ".counter = .counter",
            "del(.counter)",
            "del(.namespace)",
        ] {
            assert_eq!(
                commit_program(gauge_metric(1.0), MetricTagMode::Single, source),
                Ok(gauge_metric(1.0)),
                "{source}"
            );
        }

        let result = commit_program(
            gauge_metric(1.0),
            MetricTagMode::Single,
            r#".tags.env = "prod"
            del(.counter)"#,
        )
        .unwrap();
        assert_eq!(result.tag_value("env"), Some("prod".to_owned()));
        assert_eq!(result.value(), &MetricValue::Gauge { value: 1.0 });

        // `null` isn't a deletion, so it's invalid for a field that the metric has.
        let metric = gauge_metric(1.0)
            .with_namespace(Some("ns"))
            .with_tags(Some(metric_tags!("host" => "a")));
        for (source, error) in [
            (
                ".namespace = null",
                "`namespace` must be a string, got null",
            ),
            (".tags = null", "`tags` must be an object, got null"),
            (".name = null", "`name` must be a string, got null"),
            (".gauge = null", "`gauge` is required"),
        ] {
            assert_eq!(
                commit_program(metric.clone(), MetricTagMode::Single, source),
                Err(error.to_owned()),
                "{source}"
            );
        }
    }

    #[test]
    fn metric_edits_keep_unchanged_floats() {
        // Prometheus marks stale samples with this NaN. VRL reads every NaN as "NaN", so a value
        // that the program didn't change keeps the original bits.
        let stale = f64::from_bits(0x7ff0_0000_0000_0002);
        let distribution = |samples: Vec<Sample>| {
            Metric::new(
                "m",
                MetricKind::Incremental,
                MetricValue::Distribution {
                    samples,
                    statistic: StatisticKind::Histogram,
                },
            )
        };
        let samples = |metric: Metric| match metric.value() {
            MetricValue::Distribution { samples, .. } => samples.clone(),
            _ => panic!("must be a distribution"),
        };

        let counter = commit_program(
            gauge_metric(stale),
            MetricTagMode::Single,
            r#".type = "counter""#,
        )
        .unwrap();
        assert!(
            matches!(counter.value(), MetricValue::Counter { value } if value.to_bits() == stale.to_bits())
        );

        let result = commit_program(
            distribution(vec![
                Sample {
                    value: stale,
                    rate: 1,
                },
                Sample {
                    value: 2.0,
                    rate: 1,
                },
            ]),
            MetricTagMode::Single,
            ".distribution.samples[0].rate = 3",
        )
        .map(samples)
        .unwrap();
        assert_eq!(result[0].value.to_bits(), stale.to_bits());
        assert_eq!(result[0].rate, 3);
        assert_eq!(
            result[1],
            Sample {
                value: 2.0,
                rate: 1
            }
        );

        // A NaN that moves to another index, or that the program writes as "NaN", is a NaN.
        let result = commit_program(
            distribution(vec![
                Sample {
                    value: 2.0,
                    rate: 1,
                },
                Sample {
                    value: stale,
                    rate: 1,
                },
            ]),
            MetricTagMode::Single,
            "del(.distribution.samples[0])",
        )
        .map(samples)
        .unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[0].value.is_nan());

        let gauge = commit_program(
            gauge_metric(1.0),
            MetricTagMode::Single,
            r#".gauge.value = "NaN""#,
        )
        .unwrap();
        assert!(matches!(gauge.value(), MetricValue::Gauge { value } if value.is_nan()));
        assert_eq!(
            commit_program(
                gauge_metric(1.0),
                MetricTagMode::Single,
                r#".gauge.value = "nan""#,
            ),
            Err("`gauge.value` must be a number, got string".to_owned())
        );
    }

    #[test]
    fn metric_type_change_keeps_the_written_value() {
        for (source, expected) in [
            // The value that the program writes for the new type wins, in either order.
            (
                r#".counter.value = 7
                .type = "counter""#,
                Ok(MetricValue::Counter { value: 7.0 }),
            ),
            (
                r#".type = "counter"
                .counter.value = 7"#,
                Ok(MetricValue::Counter { value: 7.0 }),
            ),
            // Without one, the value moves to the new type.
            (
                r#".gauge.value = 5
                .type = "counter""#,
                Ok(MetricValue::Counter { value: 5.0 }),
            ),
            // Writing back the current type doesn't move anything, so a gauge still can't have a
            // counter value. A `.type` that's invalid or deleted for a while keeps the last valid
            // type.
            (
                ".counter.value = 7
                .type = .type",
                Err("a gauge metric has no `counter` field".to_owned()),
            ),
            (
                r#".counter.value = 7
                .type = "invalid"
                .type = "gauge""#,
                Err("a gauge metric has no `counter` field".to_owned()),
            ),
            (
                r#".counter.value = 7
                del(.type)
                .type = "gauge""#,
                Err("a gauge metric has no `counter` field".to_owned()),
            ),
            // A real conversion back moves the value that the program wrote in between.
            (
                r#".type = "counter"
                .counter.value = 7
                .type = "invalid"
                .type = "gauge""#,
                Ok(MetricValue::Gauge { value: 7.0 }),
            ),
        ] {
            assert_eq!(
                commit_program(gauge_metric(42.0), MetricTagMode::Single, source)
                    .map(|metric| metric.value().clone()),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn metric_tag_deletions_in_single_mode() {
        let tags = |tags: &[(&str, Option<&str>)]| {
            MetricTags(
                tags.iter()
                    .map(|(name, value)| {
                        let value =
                            value.map_or(TagValue::Bare, |value| TagValue::from(value.to_owned()));
                        ((*name).to_owned(), TagValueSet::from(vec![value]))
                    })
                    .collect(),
            )
        };
        // In `single` mode, a bare tag such as `flag` doesn't appear in `.tags`.
        let metric =
            gauge_metric(1.0).with_tags(Some(tags(&[("host", Some("a")), ("flag", None)])));

        for (source, expected) in [
            // Deleting a tag removes it, even one that VRL doesn't show.
            ("del(.tags.flag)", Some(tags(&[("host", Some("a"))]))),
            // Deleting the last visible tag compacts `.tags` away, but only removes that tag.
            (
                "del(.tags.host, compact: true)",
                Some(tags(&[("flag", None)])),
            ),
            // A deleted tag that the program sets again takes the new value.
            (
                r#"del(.tags.flag)
                .tags.flag = "on""#,
                Some(tags(&[("host", Some("a")), ("flag", Some("on"))])),
            ),
            // `del(.tags)` removes every tag.
            ("del(.tags)", None),
            // Assigning an object to `.tags`, or replacing the whole metric, only changes the tags
            // that VRL shows.
            (".tags = {}", Some(tags(&[("flag", None)]))),
            (
                r#". = merge!(., {"processed": true})"#,
                Some(tags(&[("host", Some("a")), ("flag", None)])),
            ),
        ] {
            let result = commit_program(metric.clone(), MetricTagMode::Single, source).unwrap();
            assert_eq!(result.tags(), expected.as_ref(), "{source}");
        }

        let (target, _) = run_program_on_metric(
            metric,
            MetricTagMode::Single,
            "del(.tags.host, compact: true)",
        );
        assert_eq!(get(&target, owned_value_path!("tags")), None);
    }
}
