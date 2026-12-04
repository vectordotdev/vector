//! Staged edits that a VRL program makes to a metric.
//!
//! VRL edits a metric like an object, but a metric has a fixed shape. `VrlTarget` therefore
//! applies assignments and deletions to a draft, the object that VRL reads, and leaves the metric
//! unchanged while the program runs. When the program finishes, [`commit`] checks the fields that
//! the program changed and applies all of them, or none of them if any is invalid.

use std::{borrow::Cow, num::NonZero};

use chrono::{DateTime, Utc};
use lookup::{OwnedValuePath, lookup_v2::OwnedSegment};
use smallvec::SmallVec;
use vrl::{
    compiler::value::VrlValueConvert,
    value::{KeyString, ObjectMap, Value},
};

use super::{
    METRIC_VALUE_FIELDS, MetricTagMode, metric_float_to_vrl_value, metric_tags_to_vrl_value,
    metric_value_field, metric_value_to_vrl_value,
};
use crate::event::{
    EventMetadata, Metric, MetricKind, MetricValue,
    metric::{Sample, StatisticKind, TagValue},
};

/// The edits that a VRL program made to a metric, which `VrlTarget::commit` applies.
#[derive(Clone, Debug, Default)]
pub struct MetricEdits {
    /// The top-level fields that the program assigned or deleted.
    fields: SmallVec<[KeyString; 4]>,
    /// Whether the program replaced or deleted the whole metric.
    root: bool,
    /// Whether the program deleted `.tags`.
    tags_deleted: bool,
    /// The tags that the program deleted one by one, such as with `del(.tags.host)`.
    deleted_tags: SmallVec<[KeyString; 2]>,
    /// The field that holds a counter's or a gauge's value in the draft, once `.type` moved it or
    /// the program replaced the whole metric.
    value_field: Option<&'static str>,
    /// The metadata before the program first changed it.
    original_metadata: Option<EventMetadata>,
}

impl MetricEdits {
    fn touched(&self, field: &str) -> bool {
        self.root || self.fields.iter().any(|touched| touched.as_str() == field)
    }

    /// Records the deletion of `.tags` or of a single tag.
    ///
    /// The draft can't tell these apart from `.tags` disappearing because `compact` removed it once
    /// it was empty, and a tag that VRL doesn't show, such as a bare tag in `single` mode, isn't in
    /// the draft at all.
    fn record_deletion(&mut self, path: &OwnedValuePath) {
        match path.segments.as_slice() {
            [OwnedSegment::Field(field)] if field.as_str() == "tags" => self.tags_deleted = true,
            [OwnedSegment::Field(field), OwnedSegment::Field(name)]
                if field.as_str() == "tags" && !self.deleted_tags.contains(name) =>
            {
                self.deleted_tags.push(name.clone());
            }
            _ => {}
        }
    }

    /// Keeps a copy of the metadata before its first change, to restore it on rollback.
    pub(super) fn save_metadata(&mut self, metadata: &EventMetadata) {
        if self.original_metadata.is_none() {
            self.original_metadata = Some(metadata.clone());
        }
    }

    pub(super) fn take_original_metadata(&mut self) -> Option<EventMetadata> {
        self.original_metadata.take()
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Returns the view of a top-level field of the metric, as VRL reads it before any edits.
pub(super) fn field_view(metric: &Metric, field: &str, tag_mode: MetricTagMode) -> Option<Value> {
    match field {
        "name" => Some(metric.name().to_owned().into()),
        "namespace" => metric
            .namespace()
            .map(|namespace| namespace.to_owned().into()),
        "kind" => Some(metric.kind().into()),
        "type" => Some(metric.value().as_name().into()),
        "timestamp" => metric.timestamp().map(Into::into),
        "interval_ms" => metric.interval_ms().map(Into::into),
        "tags" => metric
            .tags()
            .cloned()
            .map(|tags| metric_tags_to_vrl_value(tags, tag_mode)),
        field if field == metric_value_field(metric.value()) => {
            Some(metric_value_to_vrl_value(metric.value()))
        }
        _ => None,
    }
}

/// Applies an assignment to the draft.
pub(super) fn insert(
    metric: &Metric,
    draft: &mut Value,
    edits: &mut MetricEdits,
    tag_mode: MetricTagMode,
    path: &OwnedValuePath,
    value: Value,
) {
    touch(metric, draft, edits, tag_mode, path);
    if path.is_root() {
        *draft = value;
        edits.value_field = held_value_field(metric, draft);
        return;
    }
    draft.insert(path, value);
    if matches!(path.segments.as_slice(), [OwnedSegment::Field(field)] if field.as_str() == "type")
    {
        follow_type_change(metric, draft, edits, tag_mode);
    }
}

/// Applies a deletion to the draft, and returns the deleted value.
pub(super) fn remove(
    metric: &Metric,
    draft: &mut Value,
    edits: &mut MetricEdits,
    tag_mode: MetricTagMode,
    path: &OwnedValuePath,
    compact: bool,
) -> Option<Value> {
    touch(metric, draft, edits, tag_mode, path);
    edits.record_deletion(path);
    if path.is_root() {
        edits.value_field = None;
        return Some(std::mem::replace(
            draft,
            Value::Object(ObjectMap::default()),
        ));
    }
    draft.remove(path, compact)
}

/// Records that the program edits `path`, and makes sure that the draft holds the whole field.
///
/// Before the program runs, the draft only holds the fields that the program reads, and only the
/// subfields of the value that it reads. An edit has to start from the whole field, so that
/// comparing the draft with the metric on commit only finds the changes that the program made.
pub(super) fn touch(
    metric: &Metric,
    draft: &mut Value,
    edits: &mut MetricEdits,
    tag_mode: MetricTagMode,
    path: &OwnedValuePath,
) {
    if edits.root {
        return;
    }
    let Some(OwnedSegment::Field(field)) = path.segments.first() else {
        // The root, or an index such as `.[0]`, replaces the whole metric.
        edits.root = true;
        return;
    };
    if edits.fields.contains(field) {
        return;
    }
    edits.fields.push(field.clone());
    if let Value::Object(map) = draft
        && let Some(view) = field_view(metric, field, tag_mode)
    {
        map.insert(field.clone(), view);
    }
}

/// After `.type` is set to `counter` or `gauge`, moves the value to the field for the new type, so
/// that the program reads it there, as `.counter.value` after `.type = "counter"`.
///
/// The value only moves when the type differs from the one whose field holds it. An invalid or
/// deleted `.type` doesn't move it, so `.type = "invalid"` followed by `.type = "gauge"` on a gauge
/// is no conversion. A value that the program already wrote under the new type is kept instead.
fn follow_type_change(
    metric: &Metric,
    draft: &mut Value,
    edits: &mut MetricEdits,
    tag_mode: MetricTagMode,
) {
    if !matches!(
        metric.value(),
        MetricValue::Counter { .. } | MetricValue::Gauge { .. }
    ) {
        return;
    }
    let new_type = draft
        .as_object()
        .and_then(|draft| draft.get("type"))
        .and_then(Value::to_str_lossy);
    let to = match new_type.as_deref() {
        Some("counter") => "counter",
        Some("gauge") => "gauge",
        _ => return,
    };
    let from = edits
        .value_field
        .unwrap_or_else(|| metric_value_field(metric.value()));
    if from == to {
        return;
    }
    edits.value_field = Some(to);
    for field in [from, to] {
        touch(
            metric,
            draft,
            edits,
            tag_mode,
            &OwnedValuePath::single_field(field),
        );
    }
    if let Value::Object(map) = draft
        && let Some(value) = map.remove(from)
        && present(map.get(to)).is_none()
    {
        map.insert(to.into(), value);
    }
}

/// Returns the field that holds a counter's or a gauge's value in a draft that replaced the whole
/// metric, if only one of `counter` and `gauge` does.
fn held_value_field(metric: &Metric, draft: &Value) -> Option<&'static str> {
    if !matches!(
        metric.value(),
        MetricValue::Counter { .. } | MetricValue::Gauge { .. }
    ) {
        return None;
    }
    let holds = |field| {
        draft
            .as_object()
            .is_some_and(|draft| present(draft.get(field)).is_some())
    };
    match (holds("counter"), holds("gauge")) {
        (true, false) => Some("counter"),
        (false, true) => Some("gauge"),
        _ => None,
    }
}

/// Applies the edits in `draft` to `metric`.
///
/// Only the fields that the program assigned or deleted are checked. A field that ends up equal to
/// the metric's own view of it is left alone, so data that VRL doesn't see, such as the bins of a
/// sketch or the other values of a multi-value tag, is kept.
///
/// # Errors
///
/// Returns an error, and leaves the metric unchanged, if a changed field doesn't match the metric
/// data model.
pub(super) fn commit(
    metric: &mut Metric,
    draft: &Value,
    edits: &MetricEdits,
    tag_mode: MetricTagMode,
) -> Result<(), String> {
    if !edits.root && edits.fields.is_empty() {
        return Ok(());
    }
    let Value::Object(draft) = draft else {
        return Err(format!(
            "the metric must be an object, got {}",
            draft.kind_str()
        ));
    };
    Changes::parse(metric, draft, edits, tag_mode)?.apply(metric);
    Ok(())
}

/// Returns a field of the draft, treating `null` as absent.
fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

/// How the program changed a field: a new value, or its removal.
enum Edit<T> {
    Set(T),
    Remove,
}

impl<T> Edit<T> {
    fn try_map<U>(self, parse: impl FnOnce(T) -> Result<U, String>) -> Result<Edit<U>, String> {
        Ok(match self {
            Self::Set(value) => Edit::Set(parse(value)?),
            Self::Remove => Edit::Remove,
        })
    }

    /// Returns the new value of a required field, which can't be removed.
    fn into_required(self, field: &str) -> Result<T, String> {
        match self {
            Self::Set(value) => Ok(value),
            Self::Remove => Err(required(field)),
        }
    }

    fn into_option(self) -> Option<T> {
        match self {
            Self::Set(value) => Some(value),
            Self::Remove => None,
        }
    }
}

/// The validated changes to a metric, applied together.
#[derive(Default)]
struct Changes {
    name: Option<String>,
    namespace: Option<Edit<String>>,
    timestamp: Option<Edit<DateTime<Utc>>>,
    interval_ms: Option<Edit<NonZero<u32>>>,
    kind: Option<MetricKind>,
    value: Option<MetricValue>,
    tags: Option<TagChanges>,
}

#[derive(Default)]
struct TagChanges {
    /// Whether to remove every tag first, for `del(.tags)`.
    remove_all: bool,
    removed: Vec<String>,
    set: Vec<(String, Vec<TagValue>)>,
}

impl Changes {
    fn parse(
        metric: &Metric,
        draft: &ObjectMap,
        edits: &MetricEdits,
        tag_mode: MetricTagMode,
    ) -> Result<Self, String> {
        // Returns how the program changed a field, or `None` if it didn't.
        let edit_of = |field: &str| {
            if !edits.touched(field) {
                return None;
            }
            let view = field_view(metric, field, tag_mode);
            // A field that the metric doesn't have reads as `null`, so writing that back doesn't
            // add it. A field that the metric has can't be removed by setting it to `null`.
            let new = if view.is_none() {
                present(draft.get(field))
            } else {
                draft.get(field)
            };
            if new == view.as_ref() {
                return None;
            }
            Some(new.map_or(Edit::Remove, Edit::Set))
        };

        let mut changes = Self::default();

        if let Some(edit) = edit_of("name") {
            changes.name = Some(string("name", edit.into_required("name")?)?);
        }
        if let Some(edit) = edit_of("namespace") {
            changes.namespace = Some(edit.try_map(|new| string("namespace", new))?);
        }
        if let Some(edit) = edit_of("timestamp") {
            changes.timestamp = Some(edit.try_map(|new| match new {
                Value::Timestamp(timestamp) => Ok(*timestamp),
                other => Err(expected("timestamp", "a timestamp", other)),
            })?);
        }
        if let Some(edit) = edit_of("interval_ms") {
            changes.interval_ms = Some(edit.try_map(|new| {
                new.as_integer()
                    .and_then(|interval| u32::try_from(interval).ok())
                    .and_then(NonZero::new)
                    .ok_or_else(|| expected("interval_ms", "an integer from 1 to 4294967295", new))
            })?);
        }
        if let Some(edit) = edit_of("kind") {
            let new = edit.into_required("kind")?;
            changes.kind = Some(
                MetricKind::try_from(new.clone())
                    .map_err(|_| expected("kind", "`absolute` or `incremental`", new))?,
            );
        }

        changes.value = parse_value(metric, draft, edits, edit_of("type"))?;

        if edits.touched("tags") {
            changes.tags = parse_tags(metric, draft.get("tags"), edits, tag_mode)?;
        }

        Ok(changes)
    }

    fn apply(self, metric: &mut Metric) {
        if let Some(name) = self.name {
            metric.series.name.name = name;
        }
        if let Some(namespace) = self.namespace {
            metric.series.name.namespace = namespace.into_option();
        }
        if let Some(timestamp) = self.timestamp {
            metric.data.time.timestamp = timestamp.into_option();
        }
        if let Some(interval_ms) = self.interval_ms {
            metric.data.time.interval_ms = interval_ms.into_option();
        }
        if let Some(kind) = self.kind {
            metric.data.kind = kind;
        }
        if let Some(value) = self.value {
            *metric.value_mut() = value;
        }
        if let Some(tags) = self.tags {
            if tags.remove_all {
                metric.remove_tags();
            }
            for name in tags.removed {
                metric.remove_tag_set(&name);
            }
            for (name, values) in tags.set {
                metric.set_multi_value_tag(name, values);
            }
        }
    }
}

/// Parses the metric's value, which `.type` and the value fields decide together.
///
/// `type_edit` is how the program changed `.type`, if it did. A value that the program didn't
/// change keeps the original, which VRL can't always represent exactly, such as NaN.
fn parse_value(
    metric: &Metric,
    draft: &ObjectMap,
    edits: &MetricEdits,
    type_edit: Option<Edit<&Value>>,
) -> Result<Option<MetricValue>, String> {
    let current = metric.value();
    let new_type = match type_edit {
        None => None,
        Some(edit) => {
            let value = edit.into_required("type")?;
            let new = match value.to_str_lossy().as_deref() {
                Some("counter") => "counter",
                Some("gauge") => "gauge",
                _ => return Err(expected("type", "`counter` or `gauge`", value)),
            };
            if !matches!(
                current,
                MetricValue::Counter { .. } | MetricValue::Gauge { .. }
            ) {
                return Err(format!(
                    "`type` can only change on a counter or a gauge, not on a {} metric",
                    current.as_name()
                ));
            }
            Some(new)
        }
    };
    let field = new_type.unwrap_or_else(|| metric_value_field(current));

    for other in METRIC_VALUE_FIELDS {
        if other != field && edits.touched(other) && present(draft.get(other)).is_some() {
            return Err(format!("a {field} metric has no `{other}` field"));
        }
    }
    let new = if edits.touched(field) {
        present(draft.get(field)).ok_or_else(|| required(field))?
    } else if new_type.is_none() {
        // Only the fields of other types were touched, and they stayed empty.
        return Ok(None);
    } else {
        // `.type` changed without `follow_type_change`, such as by replacing the whole metric.
        return Ok(new_type.map(|new_type| scalar_value(new_type, scalar(current))));
    };
    if *new == metric_value_to_vrl_value(current) {
        // Unchanged, or only moved to the field of the new type.
        return Ok(new_type.map(|new_type| scalar_value(new_type, scalar(current))));
    }

    match current {
        MetricValue::Counter { value } | MetricValue::Gauge { value } => {
            Ok(Some(scalar_value(field, parse_scalar(field, new, *value)?)))
        }
        MetricValue::Distribution { samples, statistic } => Ok(Some(MetricValue::Distribution {
            samples: parse_distribution(new, samples, *statistic)?,
            statistic: *statistic,
        })),
        _ => Err(format!("`{field}` is read-only")),
    }
}

fn scalar(value: &MetricValue) -> f64 {
    match value {
        MetricValue::Counter { value } | MetricValue::Gauge { value } => *value,
        _ => unreachable!("only counters and gauges change their type"),
    }
}

fn scalar_value(field: &str, value: f64) -> MetricValue {
    if field == "counter" {
        MetricValue::Counter { value }
    } else {
        MetricValue::Gauge { value }
    }
}

/// Parses `{"value": <number>}`, the value of a counter or a gauge.
///
/// A value equal to `original` as VRL reads it keeps `original`, including the exact bits of a
/// NaN, such as the one that Prometheus uses to mark stale samples.
fn parse_scalar(field: &str, new: &Value, original: f64) -> Result<f64, String> {
    let object = new
        .as_object()
        .ok_or_else(|| expected(field, "an object", new))?;
    reject_unknown_fields(field, object, &["value"])?;
    let value = object
        .get("value")
        .ok_or_else(|| required(&format!("{field}.value")))?;
    if *value == metric_float_to_vrl_value(original) {
        return Ok(original);
    }
    parse_float(value).ok_or_else(|| expected(&format!("{field}.value"), "a number", value))
}

/// Parses a float, or `"NaN"`, which is how VRL reads a NaN value.
fn parse_float(value: &Value) -> Option<f64> {
    if value.to_str_lossy().as_deref() == Some("NaN") {
        return Some(f64::NAN);
    }
    value.clone().try_into_f64().ok()
}

/// Parses `{"samples": [...], "statistic": ...}`, where only the samples can change.
fn parse_distribution(
    new: &Value,
    original: &[Sample],
    statistic: StatisticKind,
) -> Result<Vec<Sample>, String> {
    let object = new
        .as_object()
        .ok_or_else(|| expected("distribution", "an object", new))?;
    reject_unknown_fields("distribution", object, &["samples", "statistic"])?;
    let statistic = match statistic {
        StatisticKind::Histogram => "histogram",
        StatisticKind::Summary => "summary",
    };
    if object
        .get("statistic")
        .and_then(Value::to_str_lossy)
        .as_deref()
        != Some(statistic)
    {
        return Err(format!(
            "`distribution.statistic` is read-only and must stay `{statistic}`"
        ));
    }
    let samples = object
        .get("samples")
        .ok_or_else(|| required("distribution.samples"))?;
    // A sample whose value is unchanged at the same index keeps the original float.
    let samples = samples
        .as_array()
        .ok_or_else(|| expected("distribution.samples", "an array", samples))?
        .iter()
        .enumerate()
        .map(|(index, sample)| parse_sample(sample, original.get(index)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("`distribution.samples`: {error}"))?;
    // Statistics add up the rates as a `u32`, so the total must fit too.
    samples
        .iter()
        .try_fold(0_u32, |total, sample| total.checked_add(sample.rate))
        .ok_or("`distribution.samples`: the sample rates must add up to at most 4294967295")?;
    Ok(samples)
}

/// Parses a sample, which must have exactly a `value` and a `rate`.
///
/// The rate must be an integer of at least 1. A rate of 0 would be skipped by statistics but
/// written as `@inf` by the StatsD encoder. A value equal to that of `original` keeps the original
/// float, as in `parse_scalar`.
fn parse_sample(new: &Value, original: Option<&Sample>) -> Result<Sample, String> {
    const EXPECTED: &str = "a sample must be an object with exactly the `value` and `rate` fields";
    let sample = new.as_object().ok_or(EXPECTED)?;
    let (Some(sample_value), Some(rate), 2) =
        (sample.get("value"), sample.get("rate"), sample.len())
    else {
        return Err(EXPECTED.to_owned());
    };
    let value = match original {
        Some(original) if *sample_value == metric_float_to_vrl_value(original.value) => {
            original.value
        }
        _ => parse_float(sample_value).ok_or_else(|| {
            format!(
                "a sample value must be a number, got {}",
                sample_value.kind_str()
            )
        })?,
    };
    let rate = rate
        .as_integer()
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| *rate > 0)
        .ok_or("a sample rate must be an integer from 1 to 4294967295")?;
    Ok(Sample { value, rate })
}

/// Compares the draft of `.tags` with the metric's tags one by one.
///
/// A tag whose draft equals its view keeps all its values, even the ones that the view doesn't
/// show, such as the other values of a multi-value tag in `single` mode. Tags that the view
/// doesn't show at all, such as bare tags in `single` mode, are only removed by deleting them, or
/// by deleting `.tags`.
fn parse_tags(
    metric: &Metric,
    new: Option<&Value>,
    edits: &MetricEdits,
    tag_mode: MetricTagMode,
) -> Result<Option<TagChanges>, String> {
    let view = match field_view(metric, "tags", tag_mode) {
        Some(Value::Object(view)) => Some(view),
        _ => None,
    };
    let new = match (new, &view) {
        (Some(Value::Object(new)), _) => Some(new),
        // A metric without tags reads `.tags` as `null`, so writing that back changes nothing.
        (None, _) | (Some(Value::Null), None) => None,
        (Some(other), _) => return Err(expected("tags", "an object", other)),
    };

    let mut changes = TagChanges::default();
    if edits.tags_deleted {
        changes.remove_all = true;
        for (name, value) in new.into_iter().flatten() {
            changes
                .set
                .push((name.to_string(), parse_tag_values(name, value, tag_mode)?));
        }
        return Ok(Some(changes));
    }

    let empty = ObjectMap::default();
    let new = new.unwrap_or(&empty);
    let view = view.unwrap_or_default();
    let deleted = edits
        .deleted_tags
        .iter()
        .filter(|name| !view.contains_key(name.as_str()));
    for name in view.keys().chain(deleted) {
        if !new.contains_key(name) {
            changes.removed.push(name.to_string());
        }
    }
    for (name, value) in new {
        if view.get(name) != Some(value) {
            changes
                .set
                .push((name.to_string(), parse_tag_values(name, value, tag_mode)?));
        }
    }
    Ok((!changes.removed.is_empty() || !changes.set.is_empty()).then_some(changes))
}

fn parse_tag_values(
    name: &str,
    value: &Value,
    tag_mode: MetricTagMode,
) -> Result<Vec<TagValue>, String> {
    let field = format!("tags.{name}");
    let parse_one = |value: &Value| match value {
        Value::Null => Ok(TagValue::Bare),
        other => other
            .to_str_lossy()
            .map(|tag| TagValue::Value(tag.into_owned()))
            .ok_or_else(|| expected(&field, "a string or null", other)),
    };
    match (tag_mode, value) {
        (MetricTagMode::Full | MetricTagMode::Auto, Value::Array(values)) => {
            values.iter().map(parse_one).collect()
        }
        (MetricTagMode::Single, Value::Array(_)) => Err(expected(
            &field,
            "a string or null when `metric_tag_values` is `single`",
            value,
        )),
        _ => Ok(vec![parse_one(value)?]),
    }
}

fn reject_unknown_fields(field: &str, object: &ObjectMap, known: &[&str]) -> Result<(), String> {
    match object.keys().find(|key| !known.contains(&key.as_str())) {
        Some(unknown) => Err(format!("`{field}` has no `{unknown}` field")),
        None => Ok(()),
    }
}

fn string(field: &str, value: &Value) -> Result<String, String> {
    value
        .to_str_lossy()
        .map(Cow::into_owned)
        .ok_or_else(|| expected(field, "a string", value))
}

fn required(field: &str) -> String {
    format!("`{field}` is required")
}

fn expected(field: &str, expected: &str, value: &Value) -> String {
    format!("`{field}` must be {expected}, got {}", value.kind_str())
}
