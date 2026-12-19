use std::{
    borrow::Cow,
    collections::BTreeMap,
    convert::TryFrom,
    marker::PhantomData,
    num::{NonZero, TryFromIntError},
};

use lookup::{OwnedTargetPath, OwnedValuePath, PathPrefix, lookup_v2::OwnedSegment};
use smallvec::SmallVec;
use snafu::Snafu;
use vrl::{
    compiler::{ProgramInfo, SecretTarget, Target},
    prelude::Collection,
    value::{Kind, ObjectMap, Value},
};

use super::{
    Event, EventMetadata, LogEvent, Metric, MetricKind, MetricValue, TraceEvent,
    metric::{
        Bucket, MetricSketch, MetricTags, NativeHistogram, NativeHistogramBuckets,
        NativeHistogramCount, NativeHistogramResetHint, NativeHistogramSpan, Quantile, Sample,
        StatisticKind, TagValue, TagValueSet,
    },
};
use crate::{
    config::{LogNamespace, log_schema},
    schema::Definition,
};

const VALID_METRIC_PATHS_SET: &str =
    ".name, .namespace, .interval_ms, .timestamp, .kind, .tags, .type";

const VALID_METRIC_PATHS_GET: &str = ".name, .namespace, .interval_ms, .timestamp, .kind, .tags, .type, \
    .counter, .gauge, .set, .distribution, .aggregated_histogram, .aggregated_summary, .sketch, .native_histogram";

/// The fields that hold a metric's value, one per metric type.
///
/// These match the JSON encoding of metrics, which is what `vector tap` shows. Only the
/// field for the metric's current type is present; the others read as `null`.
const METRIC_VALUE_FIELDS: [&str; 8] = [
    "counter",
    "gauge",
    "set",
    "distribution",
    "aggregated_histogram",
    "aggregated_summary",
    "sketch",
    "native_histogram",
];

/// How many segments to look at in a path to a metric field other than its value.
///
/// The longest of these paths is `.tags.<name>`, and the third segment is checked so that paths
/// such as `.tags.host.thing` are rejected. Paths into the value, such as
/// `.distribution.samples[0].value`, aren't limited.
const MAX_METRIC_PATH_DEPTH: usize = 3;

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
    Metric {
        metric: Metric,
        value: Value,
        tag_mode: MetricTagMode,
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

fn set_metric_tag_values(
    name: String,
    value: &Value,
    metric: &mut Metric,
    tag_mode: MetricTagMode,
) {
    // `Auto` dispatches by the *shape* of the assigned value: arrays go through
    // the multi-value path, scalars go through the single-value path. `Full`
    // and `Single` are unchanged.
    let multi_value = match tag_mode {
        MetricTagMode::Single => false,
        MetricTagMode::Full => true,
        MetricTagMode::Auto => matches!(value, Value::Array(_)),
    };

    if multi_value {
        let values = if let Value::Array(values) = value {
            values.as_slice()
        } else {
            std::slice::from_ref(value)
        };

        let tag_values = values
            .iter()
            .filter_map(|value| match value {
                Value::Bytes(bytes) => {
                    Some(TagValue::Value(String::from_utf8_lossy(bytes).to_string()))
                }
                Value::String(string) => Some(TagValue::Value(string.to_string())),
                Value::Null => Some(TagValue::Bare),
                _ => None,
            })
            .collect::<Vec<_>>();

        metric.set_multi_value_tag(name, tag_values);
    } else {
        // set a single tag value
        if let Ok(tag_value) = value.try_bytes_utf8_lossy().map(Cow::into_owned) {
            metric.replace_tag(name, tag_value);
        } else if value.is_null() {
            metric.set_multi_value_tag(name, vec![TagValue::Bare]);
        }
    }
}

/// Converts a counter to a gauge or a gauge to a counter, keeping its value and kind.
///
/// Other metric types carry values that have no meaningful scalar equivalent, so they are
/// rejected both as the current type and as the target type.
fn set_metric_type(metric: &mut Metric, value: &Value) -> Result<(), String> {
    let target_type = value.clone().try_bytes().map_err(|e| e.to_string())?;
    let current = match metric.value() {
        MetricValue::Counter { value } | MetricValue::Gauge { value } => *value,
        other => {
            return Err(format!(
                "cannot change the type of a {} metric, only `counter` and `gauge` metrics can be converted",
                other.as_name()
            ));
        }
    };
    *metric.value_mut() = match target_type.as_ref() {
        b"counter" => MetricValue::Counter { value: current },
        b"gauge" => MetricValue::Gauge { value: current },
        other => {
            return Err(format!(
                "invalid metric type {}, metric type must be `counter` or `gauge`",
                String::from_utf8_lossy(other)
            ));
        }
    };
    Ok(())
}

/// Sets `.counter.value`, `.gauge.value`, or `.distribution.samples` on a metric of that type.
///
/// Converts the new value before changing anything, so a rejected write leaves the metric and the
/// cache unchanged. The cache gets the converted value, so an integer reads back as a float, like
/// the output.
fn set_metric_value(
    metric: &mut Metric,
    cached: &mut Value,
    path: &OwnedValuePath,
    part: &str,
    value: &Value,
) -> Result<(), String> {
    match (metric.value_mut(), part) {
        (
            MetricValue::Counter { value: current } | MetricValue::Gauge { value: current },
            "value",
        ) => {
            let new_value = value.try_into_f64().map_err(|e| e.to_string())?;
            *current = new_value;
            cached.insert(path, metric_float_to_vrl_value(new_value));
        }
        (MetricValue::Distribution { samples, .. }, "samples") => {
            let new_samples = value
                .as_array()
                .ok_or("distribution samples must be an array")?
                .iter()
                .map(sample_from_vrl_value)
                .collect::<Result<Vec<_>, _>>()?;
            // Statistics add up the rates as a `u32`, so the total must fit too.
            new_samples
                .iter()
                .try_fold(0_u32, |total, sample| total.checked_add(sample.rate))
                .ok_or("the sample rates must add up to at most 4294967295")?;
            cached.insert(
                path,
                Value::Array(new_samples.iter().map(sample_to_vrl_value).collect()),
            );
            *samples = new_samples;
        }
        _ => {
            return Err(MetricPathError::InvalidPath {
                path: &path.to_string(),
                expected: VALID_METRIC_PATHS_SET,
            }
            .to_string());
        }
    }
    Ok(())
}

/// Parses a sample that VRL assigns, which must have exactly a `value` and a `rate`.
///
/// The rate must be an integer of at least 1. A rate of 0 would be skipped by statistics but
/// written as `@inf` by the StatsD encoder.
fn sample_from_vrl_value(value: &Value) -> Result<Sample, String> {
    const EXPECTED: &str = "a sample must be an object with exactly the `value` and `rate` fields";
    let sample = value.as_object().ok_or(EXPECTED)?;
    let (Some(sample_value), Some(rate), 2) =
        (sample.get("value"), sample.get("rate"), sample.len())
    else {
        return Err(EXPECTED.to_owned());
    };
    let value = sample_value.try_into_f64().map_err(|e| e.to_string())?;
    let rate = rate
        .as_integer()
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| *rate > 0)
        .ok_or("a sample rate must be an integer from 1 to 4294967295")?;
    Ok(Sample { value, rate })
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
                    value: metric_value,
                    tag_mode,
                } => {
                    if path.is_root() {
                        return Err(MetricPathError::SetPathError.to_string());
                    }

                    if let Some(paths) = path.to_alternative_components(MAX_METRIC_PATH_DEPTH) {
                        match paths.as_slice() {
                            ["tags"] => {
                                let value =
                                    value.clone().try_object().map_err(|e| e.to_string())?;

                                metric.remove_tags();
                                for (field, value) in &value {
                                    set_metric_tag_values(
                                        field.as_str().into(),
                                        value,
                                        metric,
                                        *tag_mode,
                                    );
                                }
                            }
                            ["tags", field] => {
                                set_metric_tag_values(
                                    (*field).to_owned(),
                                    &value,
                                    metric,
                                    *tag_mode,
                                );
                            }
                            ["name"] => {
                                let value = value.clone().try_bytes().map_err(|e| e.to_string())?;
                                metric.series.name.name =
                                    String::from_utf8_lossy(&value).into_owned();
                            }
                            ["namespace"] => {
                                let value = value.clone().try_bytes().map_err(|e| e.to_string())?;
                                metric.series.name.namespace =
                                    Some(String::from_utf8_lossy(&value).into_owned());
                            }
                            ["interval_ms"] => {
                                let value: i64 =
                                    value.clone().try_into_i64().map_err(|e| e.to_string())?;
                                let value: u32 = value
                                    .try_into()
                                    .map_err(|e: TryFromIntError| e.to_string())?;
                                let value = NonZero::try_from(value).map_err(|e| e.to_string())?;
                                metric.data.time.interval_ms = Some(value);
                            }
                            ["timestamp"] => {
                                let value =
                                    value.clone().try_timestamp().map_err(|e| e.to_string())?;
                                metric.data.time.timestamp = Some(value);
                            }
                            ["kind"] => {
                                metric.data.kind = MetricKind::try_from(value.clone())?;
                            }
                            ["type"] => {
                                let previous_field = metric_value_field(metric.value());
                                set_metric_type(metric, &value)?;
                                refresh_cached_metric_value(metric, metric_value, previous_field);
                            }
                            // Only the value of the current type can be set. Returns early so that
                            // the raw value isn't cached below.
                            [field, part] if *field == metric_value_field(metric.value()) => {
                                return set_metric_value(metric, metric_value, path, part, &value);
                            }
                            _ => {
                                return Err(MetricPathError::InvalidPath {
                                    path: &path.to_string(),
                                    expected: VALID_METRIC_PATHS_SET,
                                }
                                .to_string());
                            }
                        }

                        metric_value.insert(path, value);

                        return Ok(());
                    }

                    Err(MetricPathError::InvalidPath {
                        path: &path.to_string(),
                        expected: VALID_METRIC_PATHS_SET,
                    }
                    .to_string())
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
                VrlTarget::Metric { value, .. } => target_get_metric(&target_path.path, value),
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
                VrlTarget::Metric { value, .. } => target_get_mut_metric(&target_path.path, value),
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
                    value,
                    tag_mode,
                } => {
                    if target_path.path.is_root() {
                        return Err(MetricPathError::SetPathError.to_string());
                    }

                    if let Some(paths) = target_path
                        .path
                        .to_alternative_components(MAX_METRIC_PATH_DEPTH)
                    {
                        let removed_value = match paths.as_slice() {
                            ["namespace"] => metric.series.name.namespace.take().map(Into::into),
                            ["timestamp"] => metric.data.time.timestamp.take().map(Into::into),
                            ["interval_ms"] => metric
                                .data
                                .time
                                .interval_ms
                                .take()
                                .map(u32::from)
                                .map(Into::into),
                            ["tags"] => metric
                                .series
                                .tags
                                .take()
                                .map(|tags| metric_tags_to_vrl_value(tags, *tag_mode)),
                            ["tags", field] => metric
                                .remove_tag_set(field)
                                .map(|tag_set| tag_value_set_to_vrl_value(&tag_set, *tag_mode)),
                            ["type"] => return Err(MetricPathError::RemoveTypeError.to_string()),
                            _ => {
                                return Err(MetricPathError::InvalidPath {
                                    path: &target_path.path.to_string(),
                                    expected: VALID_METRIC_PATHS_SET,
                                }
                                .to_string());
                            }
                        };

                        value.remove(&target_path.path, false);

                        Ok(removed_value)
                    } else {
                        Ok(None)
                    }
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

/// Retrieves a value from the provided metric using the path.
///
/// Supports the root path, the metric's fields (`name`, `namespace`, `interval_ms`, `timestamp`,
/// `kind`, `tags`, `tags.<tagname>`, and `type`), and paths into its value, under the fields listed
/// in `METRIC_VALUE_FIELDS`.
fn target_get_metric<'a>(
    path: &OwnedValuePath,
    value: &'a Value,
) -> Result<Option<&'a Value>, String> {
    if path.is_root() {
        return Ok(Some(value));
    }

    let value = value.get(path);

    if is_metric_value_path(path) {
        return Ok(value);
    }

    let Some(paths) = path.to_alternative_components(MAX_METRIC_PATH_DEPTH) else {
        return Ok(None);
    };

    match paths.as_slice() {
        ["name" | "kind" | "type" | "namespace" | "timestamp" | "interval_ms" | "tags"]
        | ["tags", _] => Ok(value),
        _ => Err(MetricPathError::InvalidPath {
            path: &path.to_string(),
            expected: VALID_METRIC_PATHS_GET,
        }
        .to_string()),
    }
}

fn target_get_mut_metric<'a>(
    path: &OwnedValuePath,
    value: &'a mut Value,
) -> Result<Option<&'a mut Value>, String> {
    if path.is_root() {
        return Ok(Some(value));
    }

    let value = value.get_mut(path);

    let Some(paths) = path.to_alternative_components(MAX_METRIC_PATH_DEPTH) else {
        return Ok(None);
    };

    match paths.as_slice() {
        ["name" | "kind" | "namespace" | "timestamp" | "interval_ms" | "tags"] | ["tags", _] => {
            Ok(value)
        }
        _ => Err(MetricPathError::InvalidPath {
            path: &path.to_string(),
            expected: VALID_METRIC_PATHS_SET,
        }
        .to_string()),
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
        MetricValue::NativeHistogram(_) => "native_histogram",
    }
}

/// Returns `true` if the path reads a metric's value, such as `.gauge.value`.
fn is_metric_value_path(path: &OwnedValuePath) -> bool {
    matches!(
        path.segments.first(),
        Some(OwnedSegment::Field(field)) if METRIC_VALUE_FIELDS.contains(&field.as_ref())
    )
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

fn native_histogram_count_to_vrl_value(count: NativeHistogramCount) -> Value {
    let (encoding, value) = match count {
        NativeHistogramCount::Integer(count) => ("integer", metric_count_to_vrl_value(count)),
        NativeHistogramCount::Float(count) => ("float", metric_float_to_vrl_value(count)),
    };
    ObjectMap::from([(encoding.into(), value)]).into()
}

fn native_histogram_buckets_to_vrl_value(buckets: &NativeHistogramBuckets) -> Value {
    let (encoding, values) = match buckets {
        NativeHistogramBuckets::IntegerDeltas(values) => (
            "integer_deltas",
            values.iter().copied().map(Value::from).collect(),
        ),
        NativeHistogramBuckets::FloatCounts(values) => (
            "float_counts",
            values
                .iter()
                .copied()
                .map(metric_float_to_vrl_value)
                .collect(),
        ),
    };
    ObjectMap::from([(encoding.into(), Value::Array(values))]).into()
}

fn native_histogram_span_to_vrl_value(span: NativeHistogramSpan) -> Value {
    ObjectMap::from([
        ("offset".into(), Value::from(span.offset)),
        ("length".into(), Value::from(i64::from(span.length))),
    ])
    .into()
}

fn native_histogram_subfields_to_vrl_value(
    histogram: &NativeHistogram,
    wanted: &impl Fn(&str) -> bool,
) -> ObjectMap {
    let mut map = ObjectMap::new();
    insert_if_wanted(&mut map, wanted, "count", || {
        native_histogram_count_to_vrl_value(histogram.count)
    });
    insert_if_wanted(&mut map, wanted, "zero_count", || {
        native_histogram_count_to_vrl_value(histogram.zero_count)
    });
    insert_if_wanted(&mut map, wanted, "sum", || {
        metric_float_to_vrl_value(histogram.sum)
    });
    insert_if_wanted(&mut map, wanted, "zero_threshold", || {
        metric_float_to_vrl_value(histogram.zero_threshold)
    });
    insert_if_wanted(&mut map, wanted, "schema", || Value::from(histogram.schema));
    insert_if_wanted(&mut map, wanted, "positive_spans", || {
        Value::Array(
            histogram
                .positive_spans
                .iter()
                .copied()
                .map(native_histogram_span_to_vrl_value)
                .collect(),
        )
    });
    insert_if_wanted(&mut map, wanted, "negative_spans", || {
        Value::Array(
            histogram
                .negative_spans
                .iter()
                .copied()
                .map(native_histogram_span_to_vrl_value)
                .collect(),
        )
    });
    insert_if_wanted(&mut map, wanted, "positive_buckets", || {
        native_histogram_buckets_to_vrl_value(&histogram.positive_buckets)
    });
    insert_if_wanted(&mut map, wanted, "negative_buckets", || {
        native_histogram_buckets_to_vrl_value(&histogram.negative_buckets)
    });
    insert_if_wanted(&mut map, wanted, "reset_hint", || {
        match histogram.reset_hint {
            NativeHistogramResetHint::Unknown => "unknown",
            NativeHistogramResetHint::Yes => "yes",
            NativeHistogramResetHint::No => "no",
            NativeHistogramResetHint::Gauge => "gauge",
        }
        .into()
    });
    map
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
        MetricValue::NativeHistogram(histogram) => {
            return native_histogram_subfields_to_vrl_value(histogram, wanted);
        }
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

/// Moves the cached value to the field of the new type after a metric's type changed from
/// `previous_field`. Nothing is added if the value wasn't cached.
fn refresh_cached_metric_value(metric: &Metric, cached: &mut Value, previous_field: &str) {
    if let Value::Object(map) = cached
        && map.remove(previous_field).is_some()
    {
        map.insert(
            metric_value_field(metric.value()).into(),
            metric_value_to_vrl_value(metric.value()),
        );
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

#[derive(Debug, Snafu)]
enum MetricPathError<'a> {
    #[snafu(display("cannot set root path"))]
    SetPathError,

    #[snafu(display("cannot delete metric type"))]
    RemoveTypeError,

    #[snafu(display("invalid path {}: expected one of {}", path, expected))]
    InvalidPath { path: &'a str, expected: &'a str },
}

#[cfg(test)]
mod test {
    use chrono::{Utc, offset::TimeZone};
    use lookup::owned_value_path;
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
        let _result = target.target_insert(
            &OwnedTargetPath::event(owned_value_path!("tags")),
            Value::Object(ObjectMap::from([("a".into(), "b".into())])),
        );

        match target {
            VrlTarget::Metric { metric, .. } => {
                assert!(metric.tags().is_some());
                assert_eq!(metric.tags().unwrap(), &crate::metric_tags!("a" => "b"));
            }
            _ => panic!("must be a metric"),
        }
    }

    #[test]
    fn metric_invalid_paths() {
        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.23 },
        );

        let validpaths_get = [
            ".name",
            ".namespace",
            ".interval_ms",
            ".timestamp",
            ".kind",
            ".tags",
            ".type",
            ".counter",
            ".gauge",
            ".set",
            ".distribution",
            ".aggregated_histogram",
            ".aggregated_summary",
            ".sketch",
            ".native_histogram",
        ];

        let validpaths_set = [
            ".name",
            ".namespace",
            ".interval_ms",
            ".timestamp",
            ".kind",
            ".tags",
            ".type",
        ];

        let info = ProgramInfo {
            fallible: false,
            abortable: false,
            target_queries: vec![],
            target_assignments: vec![],
        };
        let mut target = VrlTarget::new(Event::Metric(metric), &info, MetricTagMode::Single);

        assert_eq!(
            Err(format!(
                "invalid path zork: expected one of {}",
                validpaths_get.join(", ")
            )),
            target.target_get(&OwnedTargetPath::event(owned_value_path!("zork")))
        );

        assert_eq!(
            Err(format!(
                "invalid path zork: expected one of {}",
                validpaths_set.join(", ")
            )),
            target.target_insert(
                &OwnedTargetPath::event(owned_value_path!("zork")),
                "thing".into()
            )
        );

        assert_eq!(
            Err(format!(
                "invalid path zork: expected one of {}",
                validpaths_set.join(", ")
            )),
            target.target_remove(&OwnedTargetPath::event(owned_value_path!("zork")), true)
        );

        assert_eq!(
            Err(format!(
                "invalid path tags.foo.flork: expected one of {}",
                validpaths_get.join(", ")
            )),
            target.target_get(&OwnedTargetPath::event(owned_value_path!(
                "tags", "foo", "flork"
            )))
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
            assert!(result.is_err(), "{new_type:?} should be rejected");
            assert_eq!(
                target.target_get(&OwnedTargetPath::event(owned_value_path!("type"))),
                Ok(Some(&Value::from("gauge"))),
                "{new_type:?} should leave `.type` reading the original type"
            );
            assert_eq!(
                get(&target, owned_value_path!("gauge", "value")),
                Some(Value::from(1.0)),
                "{new_type:?} should leave the value readable under the original type"
            );
            assert_eq!(
                into_metric(target).value(),
                &MetricValue::Gauge { value: 1.0 },
                "{new_type:?} should leave the metric unchanged"
            );
        }

        let metric = Metric::new(
            "name",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        assert_eq!(
            set_type(metric, "set".into()).1,
            Err("invalid metric type set, metric type must be `counter` or `gauge`".to_owned())
        );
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
            for new_type in ["counter", "gauge", name] {
                let metric = Metric::new("name", MetricKind::Absolute, value.clone());
                let (target, result) = set_type(metric, new_type.into());
                assert_eq!(
                    result,
                    Err(format!(
                        "cannot change the type of a {name} metric, only `counter` and `gauge` metrics can be converted"
                    ))
                );
                assert_eq!(into_metric(target).value(), &value);
            }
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
            Err("cannot delete metric type".to_owned())
        );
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

        let mut cases = vec![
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
        ];
        cases.extend(native_histogram_cases());
        cases
    }

    fn native_histogram_cases() -> [(MetricValue, &'static str, Value); 2] {
        let integer = serde_json::json!({
            "count": {"integer": 5},
            "sum": 7.5,
            "schema": -1,
            "zero_threshold": 0.001,
            "zero_count": {"integer": 0},
            "positive_spans": [{"offset": -2, "length": 2}],
            "positive_buckets": {"integer_deltas": [3, -1]},
            "negative_spans": [],
            "negative_buckets": {"integer_deltas": []},
            "reset_hint": "no",
        });
        let mut float = integer.clone();
        float["count"] = serde_json::json!({"float": 5.0});
        float["zero_count"] = serde_json::json!({"float": 0.0});
        float["positive_buckets"] = serde_json::json!({"float_counts": [3.0, 2.0]});
        float["negative_buckets"] = serde_json::json!({"float_counts": []});

        [integer, float].map(|payload| {
            (
                MetricValue::NativeHistogram(Box::new(
                    serde_json::from_value(payload.clone()).unwrap(),
                )),
                "native_histogram",
                serde_json::from_value(payload).unwrap(),
            )
        })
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
    fn native_histogram_value_is_read_only() {
        let [(value, field, _), _] = native_histogram_cases();
        let mut target = metric_target_with_queries(value.clone(), &[]);
        let path = OwnedTargetPath::event(owned_value_path!(field, "schema"));
        assert!(target.target_insert(&path, Value::from(1)).is_err());
        assert!(target.target_remove(&path, false).is_err());
        assert_eq!(into_metric(target).value(), &value);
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
        // Only the functions these tests use, since `vector_vrl_functions` depends on this crate.
        let fns: Vec<Box<dyn vrl::compiler::Function>> = vec![
            Box::new(vrl::stdlib::Contains),
            Box::new(vrl::stdlib::EncodeJson),
            Box::new(vrl::stdlib::Exists),
            Box::new(vrl::stdlib::Get),
            Box::new(vrl::stdlib::Unnest),
        ];
        let program = vrl::compiler::compile(source, &fns).unwrap().program;
        let metric = Metric::new("m", MetricKind::Absolute, value).with_tags(Some(tags));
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
        let metric = into_metric(target);
        assert_eq!(metric.value(), &MetricValue::Counter { value: -2.5 });
        assert_eq!(metric.kind(), MetricKind::Incremental);
    }

    #[test]
    fn metric_value_rejected_writes_keep_value() {
        // Each write is checked before anything changes, so a rejected write leaves both the
        // cached value and the metric as they were.
        let mut target = metric_target_with_queries(
            MetricValue::Gauge { value: 1.0 },
            &[OwnedTargetPath::event(owned_value_path!("gauge"))],
        );
        for (path, value) in [
            (owned_value_path!("gauge", "value"), Value::from("high")),
            (
                owned_value_path!("gauge"),
                Value::from(objectmap! { "value" => 2.0 }),
            ),
            (owned_value_path!("gauge", "other"), Value::from(2.0)),
            (owned_value_path!("counter", "value"), Value::from(2.0)),
        ] {
            target
                .target_insert(&OwnedTargetPath::event(path.clone()), value)
                .expect_err(&path.to_string());
        }
        for path in [
            owned_value_path!("gauge"),
            owned_value_path!("gauge", "value"),
        ] {
            target
                .target_remove(&OwnedTargetPath::event(path.clone()), false)
                .expect_err(&path.to_string());
        }

        assert_eq!(
            get(&target, owned_value_path!("gauge")),
            Some(Value::from(objectmap! { "value" => 1.0 }))
        );
        // Writing another type's field doesn't add it to the cache either.
        assert_eq!(get(&target, owned_value_path!("counter")), None);
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Gauge { value: 1.0 }
        );

        // Other types have no writable `value`, and histogram buckets stay read-only. Each input is
        // valid for its path, so the write is rejected because of the path rather than the shape of
        // the value.
        let histogram = MetricValue::AggregatedHistogram {
            buckets: crate::buckets![1.0 => 1],
            count: 1,
            sum: None,
        };
        for (value, path, new_value) in [
            (
                distribution_with_samples(),
                owned_value_path!("distribution", "value"),
                Value::from(1.0),
            ),
            (
                histogram,
                owned_value_path!("aggregated_histogram", "buckets"),
                Value::from(vec![Value::from(
                    objectmap! { "upper_limit" => 2.0, "count" => 1 },
                )]),
            ),
        ] {
            let mut target = metric_target_with_queries(value.clone(), &[]);
            target
                .target_insert(&OwnedTargetPath::event(path.clone()), new_value)
                .expect_err(&path.to_string());
            assert_eq!(into_metric(target).value(), &value);
        }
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
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Counter { value: 5.0 }
        );

        // Converted before writing: the check uses the type at the time of the write, so
        // `.counter.value` is writable and `.gauge.value` no longer is.
        let mut target = new_target();
        insert(&mut target, owned_value_path!("type"), "counter".into()).unwrap();
        insert(
            &mut target,
            owned_value_path!("counter", "value"),
            5.0.into(),
        )
        .unwrap();
        insert(&mut target, owned_value_path!("gauge", "value"), 6.0.into()).unwrap_err();
        assert_eq!(
            get(&target, owned_value_path!("counter", "value")),
            Some(Value::from(5.0))
        );
        assert_eq!(get(&target, owned_value_path!("gauge")), None);
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Counter { value: 5.0 }
        );
    }

    fn sample(value: impl Into<Value>, rate: impl Into<Value>) -> Value {
        Value::from(objectmap! { "value" => value.into(), "rate" => rate.into() })
    }

    #[test]
    fn metric_value_write_replaces_distribution_samples() {
        let mut target = metric_target_with_queries(
            MetricValue::Distribution {
                samples: crate::samples![1.0 => 1],
                statistic: StatisticKind::Summary,
            },
            &[
                OwnedTargetPath::event(owned_value_path!("distribution", "samples")),
                OwnedTargetPath::event(owned_value_path!("distribution", "statistic")),
            ],
        );
        let samples = OwnedTargetPath::event(owned_value_path!("distribution", "samples"));

        // An integer value reads back as a float, and rates that add up to exactly the largest
        // total are accepted.
        target
            .target_insert(
                &samples,
                Value::from(vec![sample(2, 1), sample(4.5, i64::from(u32::MAX - 1))]),
            )
            .unwrap();
        assert_eq!(
            get(&target, owned_value_path!("distribution", "samples")),
            Some(Value::from(vec![
                sample(2.0, 1),
                sample(4.5, i64::from(u32::MAX - 1))
            ]))
        );

        // An empty array removes the samples and keeps the statistic.
        target
            .target_insert(&samples, Value::from(Vec::<Value>::new()))
            .unwrap();
        assert_eq!(
            get(&target, owned_value_path!("distribution", "samples")),
            Some(Value::from(Vec::<Value>::new()))
        );
        assert_eq!(
            get(&target, owned_value_path!("distribution", "statistic")),
            Some(Value::from("summary"))
        );
        assert_eq!(
            into_metric(target).value(),
            &MetricValue::Distribution {
                samples: vec![],
                statistic: StatisticKind::Summary,
            }
        );
    }

    #[test]
    fn metric_value_rejected_samples_keep_value() {
        // The first sample is valid and the second isn't, so a write that replaces samples while
        // parsing them would change the value.
        let mut target = metric_target_with_queries(
            distribution_with_samples(),
            &[OwnedTargetPath::event(owned_value_path!("distribution"))],
        );
        let cached = get(&target, owned_value_path!("distribution"));
        let samples = OwnedTargetPath::event(owned_value_path!("distribution", "samples"));
        for invalid in [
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
        ] {
            target
                .target_insert(&samples, Value::from(vec![sample(1.5, 1), invalid.clone()]))
                .expect_err(&format!("{invalid:?}"));
        }
        target
            .target_insert(&samples, Value::from(2.0))
            .expect_err("not an array");

        // Only the whole array can be replaced. Each input is valid for its path, so the write is
        // rejected because of the path rather than the shape of the value.
        for (path, value) in [
            (
                owned_value_path!("distribution", "samples", 0, "value"),
                Value::from(1.0),
            ),
            (
                owned_value_path!("distribution", "statistic"),
                Value::from("summary"),
            ),
            (
                owned_value_path!("distribution"),
                Value::from(objectmap! {
                    "samples" => vec![sample(1.5, 1)],
                    "statistic" => "summary",
                }),
            ),
        ] {
            target
                .target_insert(&OwnedTargetPath::event(path.clone()), value)
                .expect_err(&path.to_string());
        }

        assert_eq!(get(&target, owned_value_path!("distribution")), cached);
        assert_eq!(into_metric(target).value(), &distribution_with_samples());
    }
}
