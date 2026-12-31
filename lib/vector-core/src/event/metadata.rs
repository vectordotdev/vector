#![deny(missing_docs)]

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    sync::{Arc, LazyLock},
    time::Instant,
};

use derivative::Derivative;
use lookup::OwnedTargetPath;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use vector_common::{EventDataEq, byte_size_of::ByteSizeOf, config::ComponentKey};
use vrl::{
    compiler::SecretTarget,
    value::{KeyString, Kind, Value},
};

use super::{BatchNotifier, EventFinalizer, EventFinalizers, EventStatus, ObjectMap};
use crate::{
    config::{LogNamespace, OutputId},
    schema,
};

const DATADOG_API_KEY: &str = "datadog_api_key";
const SPLUNK_HEC_TOKEN: &str = "splunk_hec_token";

/// Which legacy trace key layout an event was produced with.
///
/// This is an internal, unstable discriminator so Vector's own transforms and
/// sinks can dispatch on layout after `source_type` is rewritten (for example
/// across a vector sink/source hop). It names the original source layout so a
/// converter can select a decoder; it is not a guarantee that the event object
/// still has that shape. `remap` can rewrite or replace the payload while this
/// field is retained, because it is not exposed to VRL. The converter that
/// consumes the hint is still responsible for validating the payload.
///
/// It is not documented for users, is not a compatibility contract, and may
/// change or be removed without a deprecation cycle. It is meaningful only on
/// trace events; it is `None` on logs and metrics.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TraceLayout {
    /// Layout written by the `datadog_agent` source.
    Datadog,
    /// Flattened per-span traces from the `opentelemetry` source.
    ///
    /// This is Vector's historical projection of an OTLP span (one event per
    /// span), not an OTLP `resourceSpans` message.
    OtelFlattened,
    /// Raw OTLP `resourceSpans` batches from the `opentelemetry` source.
    OtlpResourceSpans,
    /// A protobuf value that is present but not a known layout.
    ///
    /// Conversion must treat this as an error rather than falling back to shape
    /// detection. The original wire number is preserved so a later Vector that
    /// understands it can still decode the record.
    Unrecognized(i32),
}

/// The event metadata structure is a `Arc` wrapper around the actual metadata to avoid cloning the
/// underlying data until it becomes necessary to provide a `mut` copy.
#[derive(Clone, Debug, Derivative, Deserialize, Serialize)]
#[derivative(PartialEq)]
pub struct EventMetadata {
    #[serde(flatten)]
    pub(super) inner: Arc<Inner>,

    /// The timestamp when the event last entered a transform buffer.
    #[derivative(PartialEq = "ignore")]
    #[serde(default, skip)]
    pub(crate) last_transform_timestamp: Option<Instant>,

    /// The time when the event was first seen by Vector as a timestamp
    /// since epoch
    #[derivative(PartialEq = "ignore")]
    #[serde(default)]
    pub(crate) arrival_timestamp_millis: Option<i64>,
}

/// The actual metadata structure contained by both `struct Metric`
/// and `struct LogEvent` types.
#[derive(Clone, Debug, Derivative, Deserialize, Serialize)]
#[derivative(PartialEq)]
pub(super) struct Inner {
    /// Arbitrary data stored with an event
    #[serde(default = "default_metadata_value")]
    pub(crate) value: Value,

    /// Storage for secrets
    #[serde(default)]
    pub(crate) secrets: Secrets,

    #[serde(default, skip)]
    pub(crate) finalizers: EventFinalizers,

    /// The id of the source
    pub(crate) source_id: Option<Arc<ComponentKey>>,

    /// The type of the source
    pub(crate) source_type: Option<Cow<'static, str>>,

    /// The id of the component this event originated from. This is used to
    /// determine which schema definition to attach to an event in transforms.
    /// This should always have a value set for events in transforms. It will always be `None`
    /// in a source, and there is currently no use-case for reading the value in a sink.
    pub(crate) upstream_id: Option<Arc<OutputId>>,

    /// An identifier for a globally registered schema definition which provides information about
    /// the event shape (type information, and semantic meaning of fields).
    /// This definition is only currently valid for logs, and shouldn't be used for other event types.
    /// `None` stands for the shared default definition, so creating an event allocates nothing
    /// for it.
    ///
    /// TODO(Jean): must not skip serialization to track schemas across restarts.
    #[derivative(PartialEq(compare_with = "schema_definition_eq"))]
    #[serde(default, skip)]
    pub(crate) schema_definition: Option<Arc<schema::Definition>>,

    /// A store of values that may be dropped during the encoding process but may be needed
    /// later on. The map is indexed by meaning.
    /// Currently this is just used for the `service`. If the service field is dropped by `only_fields`
    /// we need to ensure it is still available later on for emitting metrics tagged by the service.
    /// This field could almost be keyed by `&'static str`, but because it needs to be deserializable
    /// we have to use `String`.
    pub(crate) dropped_fields: ObjectMap,

    /// Metadata to track the origin of metrics. This is always `None` for log and trace events.
    /// Only a small set of Vector sources and transforms explicitly set this field.
    #[serde(default)]
    pub(crate) datadog_origin_metadata: Option<DatadogMetricOriginMetadata>,

    /// Datadog metric unit received from an upstream Agent payload.
    #[serde(default)]
    pub(crate) datadog_metric_unit: Option<Arc<str>>,

    /// Which legacy trace key layout produced this event. `None` means unmarked.
    /// Meaningful only on traces; always `None` for logs and metrics.
    #[serde(default)]
    pub(crate) trace_layout: Option<TraceLayout>,

    /// An internal vector id that can be used to identify this event across all components.
    #[derivative(PartialEq = "ignore")]
    pub(crate) source_event_id: Option<Uuid>,
}

/// Metric Origin metadata for submission to Datadog.
#[derive(Clone, Default, Debug, Deserialize, PartialEq, Serialize)]
pub struct DatadogMetricOriginMetadata {
    /// Datadog origin metric type.
    metric_type: Option<i32>,
    /// `OriginProduct`
    product: Option<u32>,
    /// `OriginCategory`
    category: Option<u32>,
    /// `OriginService`
    service: Option<u32>,
}

impl DatadogMetricOriginMetadata {
    /// Creates a new `DatadogMetricOriginMetadata`.
    /// When Vector sends out metrics containing the Origin metadata, it should do so with
    /// all of the fields defined.
    /// The edge case where the Origin metadata is created within a component and does not
    /// initially contain all of the metadata fields, is in the `log_to_metric` transform.
    #[must_use]
    pub fn new(product: Option<u32>, category: Option<u32>, service: Option<u32>) -> Self {
        Self {
            metric_type: None,
            product,
            category,
            service,
        }
    }

    /// Returns the Datadog origin metric type.
    pub fn metric_type(&self) -> Option<i32> {
        self.metric_type
    }

    /// Sets the Datadog origin metric type.
    #[must_use]
    pub fn with_metric_type(mut self, metric_type: Option<i32>) -> Self {
        self.metric_type = metric_type;
        self
    }

    /// Returns a reference to the `OriginProduct`.
    pub fn product(&self) -> Option<u32> {
        self.product
    }

    /// Returns a reference to the `OriginCategory`.
    pub fn category(&self) -> Option<u32> {
        self.category
    }

    /// Returns a reference to the `OriginService`.
    pub fn service(&self) -> Option<u32> {
        self.service
    }
}

fn default_metadata_value() -> Value {
    Value::Object(ObjectMap::new())
}

impl EventMetadata {
    /// Creates `EventMetadata` with the given `Value`, and the rest of the fields with default values
    pub fn default_with_value(value: Value) -> Self {
        Self {
            inner: Arc::new(Inner {
                value,
                ..Default::default()
            }),
            last_transform_timestamp: None,
            arrival_timestamp_millis: None,
        }
    }

    fn get_mut(&mut self) -> &mut Inner {
        Arc::make_mut(&mut self.inner)
    }

    pub(super) fn into_owned(self) -> Inner {
        Arc::unwrap_or_clone(self.inner)
    }

    /// Returns a reference to the metadata value
    pub fn value(&self) -> &Value {
        &self.inner.value
    }

    /// Returns a mutable reference to the metadata value
    pub fn value_mut(&mut self) -> &mut Value {
        &mut self.get_mut().value
    }

    /// Returns a reference to the secrets
    pub fn secrets(&self) -> &Secrets {
        &self.inner.secrets
    }

    /// Returns a mutable reference to the secrets
    pub fn secrets_mut(&mut self) -> &mut Secrets {
        &mut self.get_mut().secrets
    }

    /// Returns a reference to the metadata source id.
    #[must_use]
    pub fn source_id(&self) -> Option<&Arc<ComponentKey>> {
        self.inner.source_id.as_ref()
    }

    /// Returns a reference to the metadata source type.
    #[must_use]
    pub fn source_type(&self) -> Option<&str> {
        self.inner.source_type.as_deref()
    }

    /// Returns a reference to the metadata parent id. This is the `OutputId`
    /// of the previous component the event was sent through (if any).
    #[must_use]
    pub fn upstream_id(&self) -> Option<&OutputId> {
        self.inner.upstream_id.as_deref()
    }

    /// Sets the `source_id` in the metadata to the provided value.
    pub fn set_source_id(&mut self, source_id: Arc<ComponentKey>) {
        self.get_mut().source_id = Some(source_id);
    }

    /// Sets the `source_type` in the metadata to the provided value.
    pub fn set_source_type<S: Into<Cow<'static, str>>>(&mut self, source_type: S) {
        self.get_mut().source_type = Some(source_type.into());
    }

    /// Sets the internal, unstable trace-layout hint.
    pub fn set_trace_layout(&mut self, layout: TraceLayout) {
        self.get_mut().trace_layout = Some(layout);
    }

    /// Returns the internal, unstable trace-layout marker, if present.
    #[must_use]
    pub fn trace_layout(&self) -> Option<TraceLayout> {
        self.inner.trace_layout
    }

    /// Removes the internal trace-layout marker.
    ///
    /// Call this when converting a trace to a log. The marker is only meaningful
    /// to components that consume traces as traces; leaving it would let a later
    /// `TraceEvent` reconstructed from that log inherit a stale layout.
    pub fn clear_trace_layout(&mut self) {
        self.get_mut().trace_layout = None;
    }

    /// Sets the `upstream_id` in the metadata to the provided value.
    pub fn set_upstream_id(&mut self, upstream_id: Arc<OutputId>) {
        self.get_mut().upstream_id = Some(upstream_id);
    }

    /// Return the datadog API key, if it exists
    pub fn datadog_api_key(&self) -> Option<Arc<str>> {
        self.inner.secrets.get(DATADOG_API_KEY).cloned()
    }

    /// Set the datadog API key to passed value
    pub fn set_datadog_api_key(&mut self, secret: Arc<str>) {
        self.get_mut().secrets.insert(DATADOG_API_KEY, secret);
    }

    /// Return the splunk hec token, if it exists
    pub fn splunk_hec_token(&self) -> Option<Arc<str>> {
        self.inner.secrets.get(SPLUNK_HEC_TOKEN).cloned()
    }

    /// Set the splunk hec token to passed value
    pub fn set_splunk_hec_token(&mut self, secret: Arc<str>) {
        self.get_mut().secrets.insert(SPLUNK_HEC_TOKEN, secret);
    }

    /// Adds the value to the dropped fields list.
    /// There is currently no way to remove a field from this list, so if a field is dropped
    /// and then the field is re-added with a new value - the dropped value will still be
    /// retrieved.
    pub fn add_dropped_field(&mut self, meaning: KeyString, value: Value) {
        self.get_mut().dropped_fields.insert(meaning, value);
    }

    /// Fetches the dropped field by meaning.
    pub fn dropped_field(&self, meaning: impl AsRef<str>) -> Option<&Value> {
        self.inner.dropped_fields.get(meaning.as_ref())
    }

    /// Returns a reference to the `DatadogMetricOriginMetadata`.
    pub fn datadog_origin_metadata(&self) -> Option<&DatadogMetricOriginMetadata> {
        self.inner.datadog_origin_metadata.as_ref()
    }

    /// Returns the Datadog metric unit.
    pub fn datadog_metric_unit(&self) -> Option<&str> {
        self.inner.datadog_metric_unit.as_deref()
    }

    /// Sets the Datadog metric unit.
    pub fn set_datadog_metric_unit(&mut self, unit: impl Into<Arc<str>>) {
        self.get_mut().datadog_metric_unit = Some(unit.into());
    }

    /// Clears the Datadog metric unit.
    pub fn clear_datadog_metric_unit(&mut self) {
        self.get_mut().datadog_metric_unit = None;
    }

    /// Returns a reference to the event id.
    pub fn source_event_id(&self) -> Option<Uuid> {
        self.inner.source_event_id
    }

    /// Returns the timestamp of the last transform buffer enqueue operation, if it exists.
    #[must_use]
    pub fn last_transform_timestamp(&self) -> Option<Instant> {
        self.last_transform_timestamp
    }

    /// Sets the transform enqueue timestamp to the provided value.
    pub fn set_last_transform_timestamp(&mut self, timestamp: Instant) {
        self.last_transform_timestamp = Some(timestamp);
    }

    /// Returns the arrival timestamp of the event.
    #[must_use]
    pub fn get_arrival_timestamp_millis(&self) -> Option<i64> {
        self.arrival_timestamp_millis
    }

    /// Sets the arrival timestamp to the provided value. Overwrites a previous value
    /// if set.
    pub fn set_arrival_timestamp_millis(&mut self, timestamp: i64) {
        self.arrival_timestamp_millis = Some(timestamp);
    }

    /// Sets the arrival timestamp if not already set
    pub fn set_arrival_timestamp_millis_if_unset(&mut self, timestamp: i64) {
        self.arrival_timestamp_millis = match self.arrival_timestamp_millis {
            Some(current_ts) => Some(current_ts),
            None => Some(timestamp),
        };
    }
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            value: Value::Object(ObjectMap::new()),
            secrets: Secrets::new(),
            finalizers: EventFinalizers::default(),
            schema_definition: None,
            source_id: None,
            source_type: None,
            upstream_id: None,
            dropped_fields: ObjectMap::new(),
            datadog_origin_metadata: None,
            datadog_metric_unit: None,
            trace_layout: None,
            source_event_id: Some(Uuid::new_v4()),
        }
    }
}

impl Default for EventMetadata {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner::default()),
            last_transform_timestamp: None,
            arrival_timestamp_millis: None,
        }
    }
}

static DEFAULT_SCHEMA_DEFINITION: LazyLock<Arc<schema::Definition>> = LazyLock::new(|| {
    Arc::new(schema::Definition::new_with_default_metadata(
        Kind::any(),
        [LogNamespace::Legacy, LogNamespace::Vector],
    ))
});

fn default_schema_definition() -> &'static Arc<schema::Definition> {
    &DEFAULT_SCHEMA_DEFINITION
}

fn resolve_schema_definition(
    definition: Option<&Arc<schema::Definition>>,
) -> &Arc<schema::Definition> {
    definition.unwrap_or_else(|| default_schema_definition())
}

#[expect(clippy::ref_option, reason = "signature required by `derivative`")]
fn schema_definition_eq(
    left: &Option<Arc<schema::Definition>>,
    right: &Option<Arc<schema::Definition>>,
) -> bool {
    resolve_schema_definition(left.as_ref()) == resolve_schema_definition(right.as_ref())
}

impl ByteSizeOf for EventMetadata {
    fn allocated_bytes(&self) -> usize {
        // Most Arc-backed metadata points to allocations owned or accounted for elsewhere. The
        // Datadog metric unit is retained solely by event metadata, so include its allocation.
        // Charge each event conservatively. Arc owner counts are transient: fanout branches can
        // disappear after a memory queue has snapshotted this value, leaving that queue as the sole
        // owner without updating its reservation.
        let datadog_metric_unit_bytes = self
            .inner
            .datadog_metric_unit
            .as_ref()
            .map_or(0, |unit| unit.len());

        self.inner.finalizers.allocated_bytes() + datadog_metric_unit_bytes
    }
}

impl EventMetadata {
    /// Returns the size of the out-of-line allocation shared by cloned event metadata.
    ///
    /// This excludes allocations referenced by the metadata fields themselves. It is intended for
    /// ingestion paths that must budget for a later copy-on-write operation on every event.
    #[doc(hidden)]
    #[must_use]
    pub const fn allocated_inner_size() -> usize {
        std::mem::size_of::<Inner>()
    }

    /// Replaces the existing event finalizers with the given one.
    #[must_use]
    pub fn with_finalizer(mut self, finalizer: EventFinalizer) -> Self {
        self.get_mut().finalizers = EventFinalizers::new(finalizer);
        self
    }

    /// Replaces the existing event finalizers with the given ones.
    #[must_use]
    pub fn with_finalizers(mut self, finalizers: EventFinalizers) -> Self {
        self.get_mut().finalizers = finalizers;
        self
    }

    /// Replace the finalizer with a new one created from the given batch notifier.
    #[must_use]
    pub fn with_batch_notifier(self, batch: &BatchNotifier) -> Self {
        self.with_finalizer(EventFinalizer::new(batch.clone()))
    }

    /// Replace the finalizer with a new one created from the given optional batch notifier.
    #[must_use]
    pub fn with_batch_notifier_option(self, batch: &Option<BatchNotifier>) -> Self {
        match batch {
            Some(batch) => self.with_finalizer(EventFinalizer::new(batch.clone())),
            None => self,
        }
    }

    /// Replace the schema definition with the given one.
    #[must_use]
    pub fn with_schema_definition(mut self, schema_definition: &Arc<schema::Definition>) -> Self {
        self.get_mut().schema_definition = Some(Arc::clone(schema_definition));
        self
    }

    /// Replaces the existing `source_type` with the given one.
    #[must_use]
    pub fn with_source_type<S: Into<Cow<'static, str>>>(mut self, source_type: S) -> Self {
        self.get_mut().source_type = Some(source_type.into());
        self
    }

    /// Replaces the existing `DatadogMetricOriginMetadata` with the given one.
    #[must_use]
    pub fn with_origin_metadata(mut self, origin_metadata: DatadogMetricOriginMetadata) -> Self {
        self.get_mut().datadog_origin_metadata = Some(origin_metadata);
        self
    }

    /// Sets the Datadog metric unit.
    #[must_use]
    pub fn with_datadog_metric_unit(mut self, unit: impl Into<Arc<str>>) -> Self {
        self.get_mut().datadog_metric_unit = Some(unit.into());
        self
    }

    /// Replaces the existing `source_event_id` with the given one.
    #[must_use]
    pub fn with_source_event_id(mut self, source_event_id: Option<Uuid>) -> Self {
        self.get_mut().source_event_id = source_event_id;
        self
    }

    /// Merge the other `EventMetadata` into this.
    /// If a Datadog API key is not set in `self`, the one from `other` will be used.
    /// If a Splunk HEC token is not set in `self`, the one from `other` will be used.
    pub fn merge(&mut self, other: Self) {
        let other_timestamp = other.last_transform_timestamp;
        let other_arrival_timestamp_millis = other.arrival_timestamp_millis;
        let inner = self.get_mut();
        let other = other.into_owned();
        inner.finalizers.merge(other.finalizers);
        inner.secrets.merge(other.secrets);

        // Update `source_event_id` if necessary.
        if inner.source_event_id.is_none() {
            inner.source_event_id = other.source_event_id;
        }

        // Keep the earliest `last_transform_timestamp` for accurate latency measurement.
        match (self.last_transform_timestamp, other_timestamp) {
            (Some(self_ts), Some(other_ts)) if other_ts < self_ts => {
                self.last_transform_timestamp = Some(other_ts);
            }
            (None, Some(other_ts)) => {
                self.last_transform_timestamp = Some(other_ts);
            }
            _ => {}
        }

        match (
            self.arrival_timestamp_millis,
            other_arrival_timestamp_millis,
        ) {
            (Some(self_ts), Some(other_ts)) => {
                if self_ts > other_ts {
                    self.arrival_timestamp_millis = Some(other_ts);
                }
            }
            (None, Some(other_ts)) => {
                self.arrival_timestamp_millis = Some(other_ts);
            }
            _ => {}
        }
    }

    /// Update the finalizer(s) status.
    pub fn update_status(&self, status: EventStatus) {
        self.inner.finalizers.update_status(status);
    }

    /// Update the finalizers' sources.
    pub fn update_sources(&mut self) {
        self.get_mut().finalizers.update_sources();
    }

    /// Gets a reference to the event finalizers.
    pub fn finalizers(&self) -> &EventFinalizers {
        &self.inner.finalizers
    }

    /// Add a new event finalizer to the existing list of event finalizers.
    pub fn add_finalizer(&mut self, finalizer: EventFinalizer) {
        self.get_mut().finalizers.add(finalizer);
    }

    /// Consumes all event finalizers and returns them, leaving the list of event finalizers empty.
    pub fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.get_mut().finalizers)
    }

    /// Merges the given event finalizers into the existing list of event finalizers.
    pub fn merge_finalizers(&mut self, finalizers: EventFinalizers) {
        self.get_mut().finalizers.merge(finalizers);
    }

    /// Get the schema definition.
    pub fn schema_definition(&self) -> &Arc<schema::Definition> {
        resolve_schema_definition(self.inner.schema_definition.as_ref())
    }

    /// Set the schema definition.
    pub fn set_schema_definition(&mut self, definition: &Arc<schema::Definition>) {
        self.get_mut().schema_definition = Some(Arc::clone(definition));
    }

    /// Helper function to add a semantic meaning to the schema definition.
    ///
    /// This replaces the common code sequence of:
    ///
    /// ```ignore
    /// let new_schema = log_event
    ///     .metadata()
    ///     .schema_definition()
    ///     .as_ref()
    ///     .clone()
    ///     .with_meaning(target_path, meaning);
    /// log_event
    ///     .metadata_mut()
    ///     .set_schema_definition(new_schema);
    /// ````
    pub fn add_schema_meaning(&mut self, target_path: OwnedTargetPath, meaning: &str) {
        let schema = Arc::make_mut(
            self.get_mut()
                .schema_definition
                .get_or_insert_with(|| Arc::clone(default_schema_definition())),
        );
        schema.add_meaning(target_path, meaning);
    }
}

impl EventDataEq for EventMetadata {
    fn event_data_eq(&self, _other: &Self) -> bool {
        // Don't compare the metadata, it is not "event data".
        true
    }
}

/// This is a simple wrapper to allow attaching `EventMetadata` to any
/// other type. This is primarily used in conversion functions, such as
/// `impl From<X> for WithMetadata<Y>`.
pub struct WithMetadata<T> {
    /// The data item being wrapped.
    pub data: T,
    /// The additional metadata sidecar.
    pub metadata: EventMetadata,
}

impl<T> WithMetadata<T> {
    /// Convert from one wrapped type to another, where the underlying
    /// type allows direct conversion.
    // We would like to `impl From` instead, but this fails due to
    // conflicting implementations of `impl<T> From<T> for T`.
    pub fn into<T1: From<T>>(self) -> WithMetadata<T1> {
        WithMetadata {
            data: T1::from(self.data),
            metadata: self.metadata,
        }
    }
}

/// A container that holds secrets.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, PartialOrd, Serialize)]
pub struct Secrets(BTreeMap<String, Arc<str>>);

impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for key in self.0.keys() {
            map.entry(key, &"<redacted secret>");
        }
        map.finish()
    }
}

impl Secrets {
    /// Creates a new, empty container.
    #[must_use]
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Returns `true` if the container contains no secrets.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Gets a secret by its name.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Arc<str>> {
        self.0.get(key)
    }

    /// Inserts a new secret into the container.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<Arc<str>>) {
        self.0.insert(key.into(), value.into());
    }

    /// Removes a secret
    pub fn remove(&mut self, key: &str) {
        self.0.remove(key);
    }

    /// Merged both together. If there are collisions, the value from `self` is kept.
    pub fn merge(&mut self, other: Self) {
        for (key, value) in other.0 {
            self.0.entry(key).or_insert(value);
        }
    }
}

impl SecretTarget for Secrets {
    fn get_secret(&self, key: &str) -> Option<&str> {
        self.get(key).map(AsRef::as_ref)
    }

    fn insert_secret(&mut self, key: &str, value: &str) {
        self.insert(key, value);
    }

    fn remove_secret(&mut self, key: &str) {
        self.remove(key);
    }
}

impl IntoIterator for Secrets {
    type Item = (String, Arc<str>);
    type IntoIter = std::collections::btree_map::IntoIter<String, Arc<str>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const SECRET: &str = "secret";
    const SECRET2: &str = "secret2";

    #[test]
    fn trace_layout_round_trip() {
        let mut metadata = EventMetadata::default();
        assert_eq!(metadata.trace_layout(), None);
        metadata.set_trace_layout(TraceLayout::Datadog);
        assert_eq!(metadata.trace_layout(), Some(TraceLayout::Datadog));
        metadata.set_trace_layout(TraceLayout::OtelFlattened);
        assert_eq!(metadata.trace_layout(), Some(TraceLayout::OtelFlattened));
        metadata.set_trace_layout(TraceLayout::OtlpResourceSpans);
        assert_eq!(
            metadata.trace_layout(),
            Some(TraceLayout::OtlpResourceSpans)
        );
    }

    #[test]
    fn clear_trace_layout() {
        let mut metadata = EventMetadata::default();
        metadata.set_trace_layout(TraceLayout::Datadog);
        metadata.clear_trace_layout();
        assert_eq!(metadata.trace_layout(), None);
    }

    #[test]
    fn unrecognized_trace_layout_is_preserved() {
        let mut metadata = EventMetadata::default();
        metadata.set_trace_layout(TraceLayout::Unrecognized(99));
        assert_eq!(metadata.trace_layout(), Some(TraceLayout::Unrecognized(99)));
        metadata.set_trace_layout(TraceLayout::Unrecognized(0));
        assert_eq!(metadata.trace_layout(), Some(TraceLayout::Unrecognized(0)));
    }

    #[test]
    fn metadata_hardcoded_secrets_get_set() {
        let mut metadata = EventMetadata::default();
        metadata.set_datadog_api_key(Arc::from(SECRET));
        metadata.set_splunk_hec_token(Arc::from(SECRET2));
        assert_eq!(metadata.datadog_api_key().unwrap().as_ref(), SECRET);
        assert_eq!(metadata.splunk_hec_token().unwrap().as_ref(), SECRET2);
    }

    #[test]
    fn metadata_copy_on_write_keeps_datadog_metric_unit_shared() {
        let metadata = EventMetadata::default().with_datadog_metric_unit("byte");
        let mut cloned = metadata.clone();

        cloned.set_datadog_api_key(Arc::from(SECRET));

        let original_unit = metadata.inner.datadog_metric_unit.as_ref().unwrap();
        let cloned_unit = cloned.inner.datadog_metric_unit.as_ref().unwrap();
        assert!(Arc::ptr_eq(original_unit, cloned_unit));
    }

    #[test]
    fn metadata_byte_size_conservatively_accounts_for_shared_datadog_metric_unit() {
        let unit = "x".repeat(1024);
        let metadata = EventMetadata::default().with_datadog_metric_unit(unit);
        let mut shared_inner = metadata.clone();

        assert_eq!(metadata.allocated_bytes(), 1024);
        assert_eq!(shared_inner.allocated_bytes(), 1024);

        shared_inner.set_datadog_api_key(Arc::from(SECRET));
        assert_eq!(metadata.allocated_bytes(), 1024);
        assert_eq!(shared_inner.allocated_bytes(), 1024);
    }

    #[test]
    fn secrets_merge() {
        let mut a = Secrets::new();
        a.insert("key-a", "value-a1");
        a.insert("key-b", "value-b1");

        let mut b = Secrets::new();
        b.insert("key-b", "value-b2");
        b.insert("key-c", "value-c2");

        a.merge(b);

        assert_eq!(a.get("key-a").unwrap().as_ref(), "value-a1");
        assert_eq!(a.get("key-b").unwrap().as_ref(), "value-b1");
        assert_eq!(a.get("key-c").unwrap().as_ref(), "value-c2");
    }

    #[test]
    fn metadata_source_event_id_merging() {
        let m1 = EventMetadata::default();
        let m2 = EventMetadata::default();

        // Always maintain the original source event id when merging, similar to how we handle other metadata.
        {
            let mut merged = m1.clone();
            merged.merge(m2.clone());
            assert_eq!(merged.source_event_id(), m1.source_event_id());
        }

        {
            let mut merged = m2.clone();
            merged.merge(m1);
            assert_eq!(merged.source_event_id(), m2.source_event_id());
        }
    }

    #[test]
    fn set_arrival_timestamp_millis_if_unset() {
        let mut metadata = EventMetadata::default();
        assert_eq!(metadata.get_arrival_timestamp_millis(), None);

        // Sets the value when none is present.
        metadata.set_arrival_timestamp_millis_if_unset(1_000);
        assert_eq!(metadata.get_arrival_timestamp_millis(), Some(1_000));

        // Preserves the existing value, whether the new one is later or earlier.
        metadata.set_arrival_timestamp_millis_if_unset(2_000);
        assert_eq!(metadata.get_arrival_timestamp_millis(), Some(1_000));
        metadata.set_arrival_timestamp_millis_if_unset(500);
        assert_eq!(metadata.get_arrival_timestamp_millis(), Some(1_000));
    }

    #[test]
    fn metadata_arrival_timestamp_millis_merging_keeps_earliest() {
        const OLDER: i64 = 1_000;
        const NEWER: i64 = 2_000;

        let with_ts = |ts: Option<i64>| {
            let mut metadata = EventMetadata::default();
            if let Some(ts) = ts {
                metadata.set_arrival_timestamp_millis(ts);
            }
            metadata
        };

        let cases = [
            (Some(OLDER), Some(NEWER), Some(OLDER)),
            (Some(NEWER), Some(OLDER), Some(OLDER)),
            (None, Some(NEWER), Some(NEWER)),
            (Some(NEWER), None, Some(NEWER)),
            (None, None, None),
        ];

        for (lhs, rhs, expected) in cases {
            let mut merged = with_ts(lhs);
            merged.merge(with_ts(rhs));
            assert_eq!(
                merged.get_arrival_timestamp_millis(),
                expected,
                "merging {lhs:?} with {rhs:?}"
            );
        }
    }
}
