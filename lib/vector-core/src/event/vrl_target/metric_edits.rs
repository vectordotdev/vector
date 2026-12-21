//! Metric edits: what a program changed in the object of a metric, the checks when the program
//! ends, and the changes to the metric.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fmt,
    num::NonZero,
};

use chrono::{DateTime, Utc};
use lookup::{OwnedTargetPath, OwnedValuePath, lookup_v2::OwnedSegment};
use ordered_float::OrderedFloat;
use smallvec::SmallVec;
use vrl::value::{ObjectMap, Value};

use super::{
    METRIC_VALUE_FIELDS, MetricTagMode, insert_metric_field, metric_field_name, metric_value_field,
    metric_value_subfields_to_vrl_value, metric_value_to_vrl_value, tag_to_vrl_value,
    tag_value_from_vrl, total_sample_rate,
};
use crate::event::{
    Metric, MetricKind, MetricValue,
    metric::{Bucket, MetricTags, Quantile, Sample, StatisticKind, TagValueSet},
};

/// What a program changed in the object of a metric.
///
/// The object is built lazily, so a field that it doesn't have might be one that the program
/// never read. Only a field that the program changed can be missing because it deleted it.
#[derive(Clone, Debug, Default)]
pub struct MetricEdits {
    /// Whether the program assigned or deleted anything in the event, including fields that
    /// metrics don't have.
    changed: bool,
    /// The top-level fields other than `tags` that the program assigned or deleted.
    fields: SmallVec<[&'static str; 4]>,
    tags: TagEdits,
    /// Whether the object has every tag that the program sees. The tags aren't filled again after
    /// that, so that deleted tags stay deleted.
    tags_filled: bool,
    /// Whether the program replaced or deleted `.`. Nothing is filled in from the metric after that.
    root_replaced: bool,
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
    /// The program assigned or deleted `.tags`.
    All,
}

/// Whether a program assigns a path or deletes it.
///
/// The same path can have different effects: `.[0] = 1` replaces the object with an array, and
/// `del(.[0])` does nothing to an object.
#[derive(Clone, Copy)]
pub(super) enum EditKind {
    Assign,
    Delete,
}

impl MetricEdits {
    /// Starts with no edits, for the object built for the program. If that object has the tags, it
    /// has all of them.
    pub(super) fn new(object: &Value) -> Self {
        Self {
            tags_filled: object
                .as_object()
                .is_some_and(|object| object.contains_key("tags")),
            ..Self::default()
        }
    }

    /// Checks the final object, and applies the changes to the metric. A program that only reads
    /// leaves the metric as it is.
    pub(super) fn apply(&self, metric: &mut Metric, object: &Value) -> Result<(), String> {
        if self.changed {
            let changes =
                check_metric_edits(metric, object, self).map_err(|error| error.to_string())?;
            apply_metric_changes(metric, changes);
        }
        Ok(())
    }

    /// Records that the program assigns or deletes `path`, which isn't `.`, before it does.
    ///
    /// A path under a field, such as `.tags.env` or `.gauge.value`, first fills in the field from
    /// the metric, so that the rest of the field stays as the program reads it.
    pub(super) fn record(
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
        // Deleting a path that doesn't exist changes nothing. Deleting a tag, or `.tags`, still
        // removes it, even if the program can't see it, such as a bare tag in `single` mode.
        let deletes_tags = match (field, tag) {
            (_, Some(_)) => path.segments.len() == 2,
            (Some("tags"), None) => path.segments.len() == 1,
            _ => false,
        };
        if matches!(kind, EditKind::Delete) && !deletes_tags && !object.contains(path) {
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
    /// The tags change as a whole only if `new` has other tags than the ones that the program sees
    /// at that point, so that `. = merge(., {"name": "x"})` keeps the tags that `single` mode
    /// doesn't show. In `single` mode, a whole change keeps only the tags that the program sees,
    /// even for a copy of `.` saved earlier: the object can't tell a restore from a new value.
    pub(super) fn record_root(
        &mut self,
        new: Option<&Value>,
        metric: &Metric,
        tag_mode: MetricTagMode,
        object: &mut Value,
    ) {
        fn tags(object: &Value) -> Option<&Value> {
            object.as_object()?.get("tags")
        }
        self.fill_tags(None, metric, tag_mode, object);
        let unchanged = new.is_some_and(|new| match (tags(object), tags(new)) {
            (Some(old), Some(new)) => same_value(old, new),
            (None, None) => true,
            _ => false,
        });
        if !unchanged {
            self.tags = TagEdits::All;
        }
        self.changed = true;
        self.root_replaced = true;
    }

    /// Whether the program assigned or deleted a top-level field other than `tags`.
    fn changed(&self, field: &str) -> bool {
        self.root_replaced || self.fields.contains(&field)
    }

    /// Fills in a field from the metric, so that the object holds the whole field as the program
    /// reads it. A field that the program already changed isn't filled again.
    pub(super) fn fill(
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
        if self.changed(field) {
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
        if self.tags_filled || self.root_replaced {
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
    let changed = |field: &'static str| edits.changed(field);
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
    let changed = |field: &'static str| edits.changed(field);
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
/// metric's type.
/// Each subfield that's the same as the program read it keeps its original data, such as the exact
/// bits of a NaN. Only the changed subfields are parsed, and only the rules that depend on them are
/// checked.
fn metric_value_from_vrl(
    field: &str,
    value: &Value,
    original: Option<&MetricValue>,
) -> Result<MetricValue, MetricEditError> {
    let subfields = |names: &[&str]| Subfields::new(value, names, original);
    let (new, subfields) = match field {
        "counter" | "gauge" => {
            let original = match original {
                Some(MetricValue::Counter { value } | MetricValue::Gauge { value }) => Some(value),
                _ => None,
            };
            let subfields = subfields(&["value"])?;
            let value = subfields.required("value", original, number_from_vrl)?;
            (counter_or_gauge(field, value), subfields)
        }
        "set" => {
            let original = match original {
                Some(MetricValue::Set { values }) => Some(values),
                _ => None,
            };
            let subfields = subfields(&["values"])?;
            let values = subfields.required("values", original, |values| {
                Ok(array_from_vrl(values, string_from_vrl)?
                    .into_iter()
                    .collect())
            })?;
            (MetricValue::Set { values }, subfields)
        }
        "distribution" => {
            let (samples, statistic) = match original {
                Some(MetricValue::Distribution { samples, statistic }) => {
                    (Some(samples), Some(statistic))
                }
                _ => (None, None),
            };
            let subfields = subfields(&["samples", "statistic"])?;
            let new = MetricValue::Distribution {
                samples: subfields.required("samples", samples, |samples| {
                    array_from_vrl(samples, sample_from_vrl)
                })?,
                statistic: subfields.required("statistic", statistic, statistic_from_vrl)?,
            };
            (new, subfields)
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
            let new = MetricValue::AggregatedHistogram {
                buckets: subfields.required("buckets", buckets, |buckets| {
                    array_from_vrl(buckets, bucket_from_vrl)
                })?,
                count: subfields.required("count", count, count_from_vrl)?,
                sum: subfields.optional("sum", sum, number_from_vrl)?,
            };
            (new, subfields)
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
            let new = MetricValue::AggregatedSummary {
                quantiles: subfields.required("quantiles", quantiles, |quantiles| {
                    array_from_vrl(quantiles, quantile_from_vrl)
                })?,
                count: subfields.required("count", count, count_from_vrl)?,
                sum: subfields.required("sum", sum, number_from_vrl)?,
            };
            (new, subfields)
        }
        // A sketch, whose object holds only the summary statistics, which can't rebuild it.
        _ => {
            return original
                .filter(|original| same_value(value, &metric_value_to_vrl_value(original)))
                .cloned()
                .ok_or_else(|| MetricEditError::new("can't be changed"));
        }
    };
    check_metric_value_rules(&new, |name| !subfields.unchanged(name))?;
    Ok(new)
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

const SAMPLE_RATE: &str = "an integer from 1 to 4294967295";

fn sample_from_vrl(value: &Value) -> Result<Sample, MetricEditError> {
    let sample = object_from_vrl(value, &["value", "rate"])?;
    Ok(Sample {
        value: required(sample, "value", number_from_vrl)?,
        rate: required(sample, "rate", |rate| match rate {
            Value::Integer(integer) => {
                u32::try_from(*integer).map_err(|_| wrong_value(SAMPLE_RATE, rate))
            }
            rate => Err(wrong_type(SAMPLE_RATE, rate)),
        })?,
    })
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
        quantile: required(quantile, "quantile", number_from_vrl)?,
        value: required(quantile, "value", number_from_vrl)?,
    })
}

/// Checks each rule of a value that depends on a subfield that `changed` names, so that a value
/// from a source that breaks a rule can still have its other subfields changed. Limits of one sink,
/// such as OTLP rejecting a NaN sum, stay in its encoder.
fn check_metric_value_rules(
    value: &MetricValue,
    changed: impl Fn(&str) -> bool,
) -> Result<(), MetricEditError> {
    match value {
        MetricValue::Distribution { samples, .. } if changed("samples") => {
            check_samples(samples).map_err(|error| error.in_field("samples"))
        }
        MetricValue::AggregatedHistogram {
            buckets,
            count,
            sum,
        } => {
            if changed("buckets") {
                check_upper_limits(buckets).map_err(|error| error.in_field("buckets"))?;
            }
            if changed("buckets") || changed("count") {
                check_bucket_counts(buckets, *count)?;
            }
            if changed("count") || changed("sum") {
                check_sum(*count, sum.unwrap_or(0.0))?;
            }
            Ok(())
        }
        MetricValue::AggregatedSummary {
            quantiles,
            count,
            sum,
        } => {
            if changed("quantiles") {
                check_quantiles(quantiles).map_err(|error| error.in_field("quantiles"))?;
            }
            if changed("count") || changed("sum") {
                check_sum(*count, *sum)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A rate of 0 would be skipped by statistics but written as `@inf` by the StatsD encoder.
fn check_samples(samples: &[Sample]) -> Result<(), MetricEditError> {
    if let Some((_, index)) = samples.iter().zip(0..).find(|(sample, _)| sample.rate == 0) {
        return Err(
            MetricEditError::new(format!("expected {SAMPLE_RATE}, got 0"))
                .in_field("rate")
                .in_index(index),
        );
    }
    total_sample_rate(samples)
        .map(drop)
        .ok_or_else(|| MetricEditError::new("the sample rates must add up to at most 4294967295"))
}

/// Prometheus adds up the buckets in order.
fn check_upper_limits(buckets: &[Bucket]) -> Result<(), MetricEditError> {
    let mut previous = None;
    for (bucket, index) in buckets.iter().zip(0..) {
        let upper_limit = bucket.upper_limit;
        if upper_limit.is_nan() || previous.is_some_and(|previous| previous >= upper_limit) {
            let expected = previous.map_or_else(
                || "a number".to_owned(),
                |previous| format!("a number above {previous}"),
            );
            return Err(
                MetricEditError::new(format!("expected {expected}, got {upper_limit}"))
                    .in_field("upper_limit")
                    .in_index(index),
            );
        }
        previous = Some(upper_limit);
    }
    Ok(())
}

fn check_bucket_counts(buckets: &[Bucket], count: u64) -> Result<(), MetricEditError> {
    let total = buckets
        .iter()
        .try_fold(0_u64, |total, bucket| total.checked_add(bucket.count))
        .ok_or_else(|| {
            MetricEditError::new("the bucket counts must add up to at most 18446744073709551615")
                .in_field("buckets")
        })?;
    // Without a `+Inf` bucket, the count also holds the observations above the other buckets. The
    // buckets of a source might not be in order.
    let with_inf = buckets
        .iter()
        .any(|bucket| bucket.upper_limit == f64::INFINITY);
    let error = if with_inf && count != total {
        format!("expected {total}, the sum of the bucket counts, got {count}")
    } else if count < total {
        format!("expected at least {total}, the sum of the bucket counts, got {count}")
    } else {
        return Ok(());
    };
    Err(MetricEditError::new(error).in_field("count"))
}

/// Without observations, the sum is 0.
fn check_sum(count: u64, sum: f64) -> Result<(), MetricEditError> {
    if count == 0 && sum != 0.0 {
        return Err(
            MetricEditError::new(format!("expected 0 when the count is 0, got {sum}"))
                .in_field("sum"),
        );
    }
    Ok(())
}

fn check_quantiles(quantiles: &[Quantile]) -> Result<(), MetricEditError> {
    let mut seen = HashSet::with_capacity(quantiles.len());
    for (quantile, index) in quantiles.iter().zip(0..) {
        let quantile = quantile.quantile;
        let reason = if !(0.0..=1.0).contains(&quantile) {
            format!("expected a number from 0 to 1, got {quantile}")
        } else if !seen.insert(OrderedFloat(quantile)) {
            format!("duplicate quantile {quantile}")
        } else {
            continue;
        };
        return Err(MetricEditError::new(reason)
            .in_field("quantile")
            .in_index(index));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use quickcheck::TestResult;
    use quickcheck_macros::quickcheck;
    use similar_asserts::assert_eq;

    use super::*;
    use crate::{
        config::LogNamespace,
        event::{
            Event, TargetEvents,
            metric::{MetricSketch, StatisticKind},
            vrl_target::test::{atomic_target, compile},
        },
        metric_tags,
        metrics::AgentDDSketch,
    };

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

    /// Runs a program on a metric, and returns the metric that comes out, or the error.
    fn edit_metric(
        metric: Metric,
        tag_mode: MetricTagMode,
        source: &str,
    ) -> Result<Metric, String> {
        let program = compile(source);
        let mut target = atomic_target(Event::Metric(metric), program.info(), tag_mode);
        vrl::compiler::runtime::Runtime::default()
            .resolve(&mut target, &program, &vrl::compiler::TimeZone::default())
            .unwrap();
        match target.into_events(LogNamespace::Legacy)? {
            TargetEvents::One(Event::Metric(metric)) => Ok(metric),
            _ => panic!("must be a metric"),
        }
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
            // A float is truncated.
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
            // The value stays at `.gauge.value` until the program ends.
            (
                gauge(),
                r#".type = "counter"; .gauge.value = 7"#,
                Ok(counter(7.0)),
            ),
            (
                gauge(),
                r#".type = "distribution""#,
                Err(
                    ".distribution: required field is missing, a gauge value can't be read as a distribution",
                ),
            ),
            (
                gauge(),
                r#".type = "sketch""#,
                Err(".type: a gauge can't be changed to a sketch"),
            ),
            (
                gauge(),
                r#".type = "Counter""#,
                Err(
                    r#".type: expected "counter", "gauge", "set", "distribution", "aggregated_histogram", "aggregated_summary", or "sketch", got "Counter""#,
                ),
            ),
            (
                gauge(),
                ".type = 1",
                Err(
                    r#".type: expected "counter", "gauge", "set", "distribution", "aggregated_histogram", "aggregated_summary", or "sketch", got integer"#,
                ),
            ),
            // A missing type is read from the only value field.
            (gauge(), ".type = null", Ok(gauge())),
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
            // A rule is checked only if the program changes a subfield that it depends on.
            (
                summary(4),
                ".aggregated_summary.count = 100",
                Ok(summary(100)),
            ),
            (
                summary(4),
                ".aggregated_summary.quantiles[1].quantile = 0.5",
                Err(".aggregated_summary.quantiles[1].quantile: duplicate quantile 0.5"),
            ),
        ]);
    }

    /// A metric whose tags the program reads as `{"env": "b", "host": "h1"}` in `single` mode.
    fn tagged() -> Metric {
        gauge().with_tags(Some(metric_tags!(
            "env" => "a",
            "env" => "b",
            "flag" => None::<String>,
            "host" => "h1",
        )))
    }

    #[test]
    fn metric_tag_edits_in_single_mode() {
        let with_tags = |tags| Ok(tagged().with_tags(Some(tags)));
        let service = gauge().with_tags(Some(metric_tags!(
            "service" => "api",
            "flag" => None::<String>,
        )));
        assert_edits(vec![
            (
                tagged(),
                r#".tags.host = "h2""#,
                with_tags(metric_tags!(
                    "env" => "a",
                    "env" => "b",
                    "flag" => None::<String>,
                    "host" => "h2",
                )),
            ),
            (
                tagged(),
                r#".tags.env = "b""#,
                with_tags(metric_tags!("env" => "b", "flag" => None::<String>, "host" => "h1")),
            ),
            (
                tagged(),
                r#".tags = {"host": "h2"}"#,
                with_tags(metric_tags!("host" => "h2")),
            ),
            (
                tagged(),
                ".tags = .tags",
                with_tags(metric_tags!("env" => "b", "host" => "h1")),
            ),
            (
                service,
                r#".tags = {"service": .tags.service}"#,
                Ok(gauge().with_tags(Some(metric_tags!("service" => "api")))),
            ),
            (
                tagged(),
                "del(.tags.flag)",
                with_tags(metric_tags!("env" => "a", "env" => "b", "host" => "h1")),
            ),
            // Deleting a path that doesn't exist changes nothing.
            (tagged(), "del(.[0])", Ok(tagged())),
            (tagged(), "del(.tags[0])", Ok(tagged())),
            // The old tags don't come back.
            (
                tagged(),
                r#"del(.tags); .tags.env = "prod""#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            (
                tagged(),
                r#".tags.env = "prod"; .tags = {"env": "prod"}"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            (
                tagged(),
                "del(.tags.env, compact: true)",
                with_tags(metric_tags!("flag" => None::<String>, "host" => "h1")),
            ),
        ]);
    }

    #[test]
    fn metric_tag_edits_by_assigning_the_root() {
        // Assigning `.` replaces the tags only if the new tags differ from the ones that the program
        // sees just before.
        let with_tags = |tags| Ok(tagged().with_tags(Some(tags)));
        assert_edits(vec![
            (
                tagged(),
                r#".tags.env = "prod"; . = merge(., {"name": "x"})"#,
                with_tags(metric_tags!("env" => "prod", "flag" => None::<String>, "host" => "h1"))
                    .map(|metric| metric.with_name("x")),
            ),
            (
                tagged(),
                r#"del(.tags.missing); . = merge(., {"name": "x"})"#,
                Ok(tagged().with_name("x")),
            ),
            (
                tagged(),
                r#". = merge(., {"tags": {"env": "prod"}})"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            (
                tagged(),
                r#".tags.env = "prod"; . = {"name": "requests", "kind": "absolute", "gauge": {"value": 42.0}, "tags": {"env": "prod"}}"#,
                with_tags(metric_tags!("env" => "prod")),
            ),
            // In `single` mode, a saved copy of `.` has only the tags that the program sees.
            (
                tagged(),
                "saved = .; . = null; . = saved",
                with_tags(metric_tags!("env" => "b", "host" => "h1")),
            ),
            (
                gauge().with_tags(Some(metric_tags!("flag" => None::<String>))),
                "o = .; del(o.tags); . = o",
                Ok(gauge().with_tags(None)),
            ),
        ]);
    }

    #[test]
    fn metric_tag_edits_keep_the_tags_removed_by_compact() {
        // Deleting the last tag that the program sees removes `.tags`, and the bare tag stays.
        let metric = gauge().with_tags(Some(metric_tags!(
            "host" => "h1",
            "flag" => None::<String>,
        )));
        assert_edits(vec![
            (
                metric.clone(),
                r#"del(.tags.host, compact: true); . = merge(., {"name": "renamed"})"#,
                Ok(metric
                    .clone()
                    .with_tags(Some(metric_tags!("flag" => None::<String>)))
                    .with_name("renamed")),
            ),
            // Deleting `.tags` removes every tag, even when the program can't see `.tags`, and so
            // does assigning `null` to it.
            (
                metric.clone(),
                "del(.tags.host, compact: true); del(.tags)",
                Ok(metric.clone().with_tags(None)),
            ),
            (
                metric.clone(),
                r#"del(.tags.host, compact: true); . = merge(., {"tags": null})"#,
                Ok(metric.with_tags(None)),
            ),
        ]);
    }

    #[test]
    fn metric_edits_check_histograms() {
        let histogram = |buckets, count| {
            gauge().with_value(MetricValue::AggregatedHistogram {
                buckets,
                count,
                sum: Some(5.0),
            })
        };
        let finite = histogram(crate::buckets![1.0 => 1, 2.0 => 2], 3);
        let with_inf = histogram(crate::buckets![1.0 => 1, f64::INFINITY => 2], 3);
        let close = histogram(crate::buckets![1.0 => 1, 1.0_f64.next_up() => 2], 3);
        // Buckets from a source might not be in order. A rule is checked only if the program
        // changes a subfield that it depends on.
        let unordered = |sum| {
            gauge().with_value(MetricValue::AggregatedHistogram {
                buckets: crate::buckets![-0.5 => 1, -1.0 => 2],
                count: 3,
                sum,
            })
        };
        let inf_first = histogram(crate::buckets![f64::INFINITY => 2, 1.0 => 1], 3);
        assert_edits(vec![
            (
                finite.clone(),
                ".aggregated_histogram.count = 1",
                Err(
                    ".aggregated_histogram.count: expected at least 3, the sum of the bucket counts, got 1",
                ),
            ),
            // The count can be above the sum without a `+Inf` bucket.
            (
                finite.clone(),
                ".aggregated_histogram.count = 10",
                Ok(histogram(crate::buckets![1.0 => 1, 2.0 => 2], 10)),
            ),
            // Counts above `9223372036854775807` are written as strings.
            (
                finite.clone(),
                r#".aggregated_histogram.count = "18446744073709551615""#,
                Ok(histogram(crate::buckets![1.0 => 1, 2.0 => 2], u64::MAX)),
            ),
            (
                finite.clone(),
                ".aggregated_histogram.buckets[1].count = 5; .aggregated_histogram.count = 6",
                Ok(histogram(crate::buckets![1.0 => 1, 2.0 => 5], 6)),
            ),
            (
                with_inf,
                ".aggregated_histogram.count = 4",
                Err(".aggregated_histogram.count: expected 3, the sum of the bucket counts, got 4"),
            ),
            (
                finite.clone(),
                ".aggregated_histogram.buckets[0].upper_limit = 3",
                Err(
                    ".aggregated_histogram.buckets[1].upper_limit: expected a number above 3, got 2",
                ),
            ),
            (
                finite.clone(),
                r#".aggregated_histogram.buckets[0].upper_limit = "NaN""#,
                Err(".aggregated_histogram.buckets[0].upper_limit: expected a number, got NaN"),
            ),
            // A float one ULP away is a change.
            (
                close,
                ".aggregated_histogram.buckets[1].upper_limit = 1",
                Err(
                    ".aggregated_histogram.buckets[1].upper_limit: expected a number above 1, got 1",
                ),
            ),
            (
                finite,
                ".aggregated_histogram.buckets = []; .aggregated_histogram.count = 0",
                Err(".aggregated_histogram.sum: expected 0 when the count is 0, got 5"),
            ),
            (unordered(Some(5.0)), ". = .", Ok(unordered(Some(5.0)))),
            (
                unordered(Some(5.0)),
                "del(.aggregated_histogram.sum)",
                Ok(unordered(None)),
            ),
            (
                unordered(Some(5.0)),
                "del(.aggregated_histogram.sum); .aggregated_histogram.count = 1",
                Err(
                    ".aggregated_histogram.count: expected at least 3, the sum of the bucket counts, got 1",
                ),
            ),
            (
                unordered(Some(5.0)),
                ".aggregated_histogram.buckets[0].count = 0",
                Err(
                    ".aggregated_histogram.buckets[1].upper_limit: expected a number above -0.5, got -1",
                ),
            ),
            (
                inf_first,
                ".aggregated_histogram.count = 4",
                Err(".aggregated_histogram.count: expected 3, the sum of the bucket counts, got 4"),
            ),
        ]);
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
        let field = metric_value_field(&value);
        let object = metric_value_to_vrl_value(&value);
        // A value that the program doesn't change keeps its data, even if it breaks a rule.
        let unchanged = metric_value_from_vrl(field, &object, Some(&value)).is_ok_and(|parsed| {
            format!("{parsed:?}") == format!("{value:?}")
                && float_bits(&parsed) == float_bits(&value)
        });
        // A counter, a gauge, or a set has no rules, so as a new value it parses back, with plain
        // NaNs. The tables check the values with rules.
        let new = !matches!(
            value,
            MetricValue::Counter { .. } | MetricValue::Gauge { .. } | MetricValue::Set { .. }
        ) || metric_value_from_vrl(field, &object, None).is_ok_and(|parsed| {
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
            format!("{parsed:?}") == format!("{value:?}") && float_bits(&parsed) == expected
        });
        TestResult::from_bool(unchanged && new)
    }
}
