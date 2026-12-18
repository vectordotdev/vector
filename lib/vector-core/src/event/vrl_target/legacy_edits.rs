//! Metric edits with `MetricEditMode::Legacy`: each edit changes the metric right away, through a
//! setter with its own rules, and the program reads from a cache of the fields it uses.
//!
//! This is `master`'s behavior before `MetricEditMode::Atomic`, kept for compatibility. New metric
//! edits go into `metric_edits`, not here.

use std::{
    borrow::Cow,
    num::{NonZero, TryFromIntError},
};

use lookup::{OwnedTargetPath, OwnedValuePath, PathPrefix, lookup_v2::OwnedSegment};
use snafu::Snafu;
use vrl::{compiler::ProgramInfo, value::Value};

use super::{
    METRIC_VALUE_FIELDS, MetricTagMode, metric_float_to_vrl_value, metric_tags_to_vrl_value,
    metric_value_field, metric_value_to_vrl_value, sample_to_vrl_value, tag_value_set_to_vrl_value,
};
use crate::event::{
    Metric, MetricKind, MetricValue,
    metric::{Sample, TagValue},
};

const VALID_METRIC_PATHS_SET: &str =
    ".name, .namespace, .interval_ms, .timestamp, .kind, .tags, .type";

const VALID_METRIC_PATHS_GET: &str = ".name, .namespace, .interval_ms, .timestamp, .kind, .tags, .type, \
    .counter, .gauge, .set, .distribution, .aggregated_histogram, .aggregated_summary, .sketch";

/// How many segments to look at in a path to a metric field other than its value.
///
/// The longest of these paths is `.tags.<name>`, and the third segment is checked so that paths
/// such as `.tags.host.thing` are rejected. Paths into the value, such as
/// `.distribution.samples[0].value`, aren't limited.
const MAX_METRIC_PATH_DEPTH: usize = 3;

/// Returns `true` if the program can change a counter or gauge to the other type. Reading the field
/// of either type then needs the value, so that it can be moved on conversion.
pub(super) fn is_convertible(metric: &Metric, info: &ProgramInfo) -> bool {
    matches!(
        metric.value(),
        MetricValue::Counter { .. } | MetricValue::Gauge { .. }
    ) && info.target_assignments.iter().any(is_metric_type_path)
}

/// Assigns `value` to `path` of the metric, and caches it for later reads.
pub(super) fn insert(
    metric: &mut Metric,
    cached: &mut Value,
    tag_mode: MetricTagMode,
    path: &OwnedValuePath,
    value: Value,
) -> Result<(), String> {
    if path.is_root() {
        return Err(MetricPathError::SetPathError.to_string());
    }

    if let Some(paths) = path.to_alternative_components(MAX_METRIC_PATH_DEPTH) {
        match paths.as_slice() {
            ["tags"] => {
                let value = value.clone().try_object().map_err(|e| e.to_string())?;

                metric.remove_tags();
                for (field, value) in &value {
                    set_metric_tag_values(field.as_str().into(), value, metric, tag_mode);
                }
            }
            ["tags", field] => {
                set_metric_tag_values((*field).to_owned(), &value, metric, tag_mode);
            }
            ["name"] => {
                let value = value.clone().try_bytes().map_err(|e| e.to_string())?;
                metric.series.name.name = String::from_utf8_lossy(&value).into_owned();
            }
            ["namespace"] => {
                let value = value.clone().try_bytes().map_err(|e| e.to_string())?;
                metric.series.name.namespace = Some(String::from_utf8_lossy(&value).into_owned());
            }
            ["interval_ms"] => {
                let value: i64 = value.clone().try_into_i64().map_err(|e| e.to_string())?;
                let value: u32 = value
                    .try_into()
                    .map_err(|e: TryFromIntError| e.to_string())?;
                let value = NonZero::try_from(value).map_err(|e| e.to_string())?;
                metric.data.time.interval_ms = Some(value);
            }
            ["timestamp"] => {
                let value = value.clone().try_timestamp().map_err(|e| e.to_string())?;
                metric.data.time.timestamp = Some(value);
            }
            ["kind"] => {
                metric.data.kind = MetricKind::try_from(value.clone())?;
            }
            ["type"] => {
                let previous_field = metric_value_field(metric.value());
                set_metric_type(metric, &value)?;
                refresh_cached_metric_value(metric, cached, previous_field);
            }
            // Only the value of the current type can be set. Returns early so that the raw value
            // isn't cached below.
            [field, part] if *field == metric_value_field(metric.value()) => {
                return set_metric_value(metric, cached, path, part, &value);
            }
            _ => {
                return Err(MetricPathError::InvalidPath {
                    path: &path.to_string(),
                    expected: VALID_METRIC_PATHS_SET,
                }
                .to_string());
            }
        }

        cached.insert(path, value);

        return Ok(());
    }

    Err(MetricPathError::InvalidPath {
        path: &path.to_string(),
        expected: VALID_METRIC_PATHS_SET,
    }
    .to_string())
}

/// Retrieves a value from the provided metric using the path.
///
/// Supports the root path, the metric's fields (`name`, `namespace`, `interval_ms`, `timestamp`,
/// `kind`, `tags`, `tags.<tagname>`, and `type`), and paths into its value, under the fields listed
/// in `METRIC_VALUE_FIELDS`.
pub(super) fn get<'a>(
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

pub(super) fn get_mut<'a>(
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

/// Removes `path` from the metric and from the cache, and returns what the metric had there.
pub(super) fn remove(
    metric: &mut Metric,
    cached: &mut Value,
    tag_mode: MetricTagMode,
    path: &OwnedValuePath,
) -> Result<Option<Value>, String> {
    if path.is_root() {
        return Err(MetricPathError::SetPathError.to_string());
    }

    let Some(paths) = path.to_alternative_components(MAX_METRIC_PATH_DEPTH) else {
        return Ok(None);
    };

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
            .map(|tags| metric_tags_to_vrl_value(tags, tag_mode)),
        ["tags", field] => metric
            .remove_tag_set(field)
            .map(|tag_set| tag_value_set_to_vrl_value(&tag_set, tag_mode)),
        ["type"] => return Err(MetricPathError::RemoveTypeError.to_string()),
        _ => {
            return Err(MetricPathError::InvalidPath {
                path: &path.to_string(),
                expected: VALID_METRIC_PATHS_SET,
            }
            .to_string());
        }
    };

    cached.remove(path, false);

    Ok(removed_value)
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

/// Returns `true` if the path reads a metric's value, such as `.gauge.value`.
fn is_metric_value_path(path: &OwnedValuePath) -> bool {
    matches!(
        path.segments.first(),
        Some(OwnedSegment::Field(field)) if METRIC_VALUE_FIELDS.contains(&field.as_ref())
    )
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

#[derive(Debug, Snafu)]
enum MetricPathError<'a> {
    #[snafu(display("cannot set root path"))]
    SetPathError,

    #[snafu(display("cannot delete metric type"))]
    RemoveTypeError,

    #[snafu(display("invalid path {}: expected one of {}", path, expected))]
    InvalidPath { path: &'a str, expected: &'a str },
}

/// `master`'s tests of metric edits, which `MetricEditMode::Legacy` must keep passing. `VrlTarget::new`
/// builds a legacy target.
#[cfg(test)]
mod tests {
    use chrono::{Utc, offset::TimeZone};
    use lookup::{OwnedValuePath, owned_value_path};
    use similar_asserts::assert_eq;
    use vrl::objectmap;

    use super::super::*;
    use crate::{
        event::{
            MetricKind,
            metric::{MetricSketch, StatisticKind},
        },
        metric_tags,
        metrics::AgentDDSketch,
    };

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
            VrlTarget::LegacyMetric { metric, .. } => {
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
        match target
            .into_events(LogNamespace::Legacy)
            .expect("legacy metric edits are applied right away")
        {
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

        let VrlTarget::LegacyMetric { metric, .. } = target else {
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

        let VrlTarget::LegacyMetric { metric, .. } = target else {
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

        let VrlTarget::LegacyMetric { metric, .. } = target else {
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

        let VrlTarget::LegacyMetric { metric, .. } = first_pass else {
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

        let VrlTarget::LegacyMetric { metric, .. } = target else {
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
        use crate::event::metric::{MetricTags, TagValue, TagValueSet};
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

        let VrlTarget::LegacyMetric { metric, .. } = target else {
            unreachable!()
        };
        assert!(metric.tags().is_none());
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

    fn distribution_with_samples() -> MetricValue {
        MetricValue::Distribution {
            samples: crate::samples![1.0 => 1, 2.0 => 1, 3.0 => 1],
            statistic: StatisticKind::Histogram,
        }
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
