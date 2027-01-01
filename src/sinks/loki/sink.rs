use std::{collections::HashMap, num::NonZeroUsize};
use vector_lib::internal_event::emit;

use bytes::{Bytes, BytesMut};
use snafu::Snafu;
use tokio_util::codec::Encoder as _;
use vrl::path::{OwnedTargetPath, parse_target_path};

use super::{
    config::{ExpandedKeyCase, LokiConfig, OutOfOrderAction, ValidatedLokiSink},
    event::{LokiBatchEncoder, LokiEvent, LokiRecord, PartitionKey},
    service::{LokiRequest, LokiRetryLogic, LokiService},
};
use crate::{
    common::expansion::pair_expansion,
    http::{HttpClient, get_http_scheme_from_uri},
    internal_events::{
        LokiEventUnlabeledError, LokiOutOfOrderEventDroppedError, LokiOutOfOrderEventRewritten,
        LokiTimestampNonParsableEventsDropped, SinkRequestBuildError,
    },
    sinks::{loki::event::LokiBatchEncoding, prelude::*},
    template::ConfinementConfig,
};

#[cfg(test)]
use crate::config::ValidatedSink;

/// Attach the sink's confinement config to every key template in a
/// `label`-style `HashMap`. Values are metadata and remain unconfined.
pub(super) fn confine_template_keys(
    map: HashMap<Template, UnconfinedTemplate>,
    config: &ConfinementConfig,
    component_name: &'static str,
    key_field_name: &'static str,
) -> crate::Result<HashMap<ConfinedTemplate, UnconfinedTemplate>> {
    map.into_iter()
        .map(|(k, v)| {
            let k = k.confine(config, component_name, key_field_name)?;
            Ok((k, v))
        })
        .collect()
}

#[derive(Clone)]
pub(super) struct KeyPartitioner(Option<ConfinedTemplate>);

impl KeyPartitioner {
    pub(super) const fn new(template: Option<ConfinedTemplate>) -> Self {
        Self(template)
    }

    /// Render the tenant ID for an event.
    ///
    /// Returns:
    /// - `Ok(Some(t))` — rendered successfully
    /// - `Ok(None)` — no template configured
    /// - `Err(())` — render failed with `Confined`; caller must drop the event
    fn render_tenant_id(&self, event: &Event) -> Result<Option<String>, ()> {
        match &self.0 {
            None => Ok(None),
            Some(t) => match t.render_string(event) {
                Ok(s) => Ok(Some(s)),
                Err(error) => {
                    let confined = matches!(
                        error,
                        crate::template::TemplateRenderingError::Confined { .. }
                    );
                    emit(TemplateRenderingError {
                        error,
                        field: Some("tenant_id"),
                        drop_event: confined,
                    });
                    if confined { Err(()) } else { Ok(None) }
                }
            },
        }
    }
}

#[derive(Default)]
struct RecordPartitioner;

impl Partitioner for RecordPartitioner {
    type Item = Option<FilteredRecord>;
    type Key = Option<PartitionKey>;
    type Error = std::convert::Infallible;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        Ok(PartitionDecision::Route(
            item.as_ref().map(FilteredRecord::partition),
        ))
    }
}

#[derive(Clone)]
pub(super) struct LokiRequestBuilder {
    compression: Compression,
    encoder: LokiBatchEncoder,
}

#[derive(Debug, Snafu)]
pub(super) enum RequestBuildError {
    #[snafu(display("Failed to build payload with error: {}", error))]
    Io { error: std::io::Error },
}

impl From<std::io::Error> for RequestBuildError {
    fn from(error: std::io::Error) -> RequestBuildError {
        RequestBuildError::Io { error }
    }
}

impl RequestBuilder<(PartitionKey, Vec<LokiRecord>)> for LokiRequestBuilder {
    type Metadata = Option<String>;
    type Events = Vec<LokiRecord>;
    type Encoder = LokiBatchEncoder;
    type Payload = Bytes;
    type Request = LokiRequest;
    type Error = RequestBuildError;

    fn compression(&self) -> Compression {
        self.compression
    }

    fn encoder(&self) -> &Self::Encoder {
        &self.encoder
    }

    fn split_input(
        &self,
        input: (PartitionKey, Vec<LokiRecord>),
    ) -> RequestParts<Self::Metadata, Self::Events> {
        let (key, mut events) = input;

        let metadata_builder = RequestMetadataBuilder::from_events(&events);
        let finalizers = events.take_finalizers();

        RequestParts {
            metadata: key.tenant_id,
            request_metadata_builder: metadata_builder,
            events,
            finalizers,
        }
    }

    fn build_request(
        &self,
        tenant_id: Self::Metadata,
        finalizers: EventFinalizers,
        metadata: RequestMetadata,
        payload: EncodeResult<Self::Payload>,
    ) -> Self::Request {
        let compression = self.compression;

        LokiRequest {
            compression,
            finalizers,
            payload: payload.into_payload(),
            tenant_id,
            metadata,
        }
    }
}

#[derive(Clone)]
pub(super) struct EventEncoder {
    key_partitioner: KeyPartitioner,
    transformer: Transformer,
    encoder: Encoder<()>,
    labels: HashMap<ConfinedTemplate, UnconfinedTemplate>,
    remove_label_fields: bool,
    structured_metadata: HashMap<ConfinedTemplate, UnconfinedTemplate>,
    remove_structured_metadata_fields: bool,
    remove_timestamp: bool,
    expanded_key_case: ExpandedKeyCase,
}

/// Returns `true` if a `TemplateRenderingError` is a confinement violation.
const fn is_confined(err: &crate::template::TemplateRenderingError) -> bool {
    matches!(
        err,
        crate::template::TemplateRenderingError::Confined { .. }
    )
}

/// Renders a map of template key-value pairs into a resolved `Vec<(String, String)>`.
///
/// `key_kind` / `value_kind` are used in `TemplateRenderingError` field names.
/// `pair_kind` is used in warning messages (e.g. `"label"` or `"structured_metadata"`).
/// `lowercase_keys` controls whether keys expanded from `*` are lowercased.
/// Returns `Err(())` if a key template triggers a confinement violation.
fn build_template_pair_map(
    pairs: &HashMap<ConfinedTemplate, UnconfinedTemplate>,
    key_kind: &str,
    value_kind: &str,
    pair_kind: &str,
    lowercase_keys: bool,
    event: &Event,
) -> Result<Vec<(String, String)>, ()> {
    let mut static_map: HashMap<String, String> = HashMap::new();
    let mut dynamic_map: HashMap<String, String> = HashMap::new();

    for (key_template, value_template) in pairs {
        match (
            key_template.render_string(event),
            value_template.render_string(event),
        ) {
            (Ok(key_s), Ok(value_s)) => {
                if let Err(err) = pair_expansion(
                    &key_s,
                    &value_s,
                    &mut static_map,
                    &mut dynamic_map,
                    lowercase_keys,
                ) {
                    warn!(
                        value = %value_s,
                        error = %err,
                        "Failed to expand dynamic {pair_kind}."
                    );
                }
            }
            (Err(key_err), Err(val_err)) => {
                let key_confined = is_confined(&key_err);
                emit(TemplateRenderingError {
                    field: Some(
                        format!(
                            "{key_kind} \"{key_template}\" with {value_kind} \"{value_template}\""
                        )
                        .as_str(),
                    ),
                    drop_event: key_confined,
                    error: key_err,
                });
                emit(TemplateRenderingError {
                    field: Some(
                        format!(
                            "{value_kind} \"{value_template}\" with {key_kind} \"{key_template}\""
                        )
                        .as_str(),
                    ),
                    drop_event: false,
                    error: val_err,
                });
                if key_confined {
                    return Err(());
                }
            }
            (Err(key_err), Ok(_)) => {
                let key_confined = is_confined(&key_err);
                emit(TemplateRenderingError {
                    field: Some(
                        format!(
                            "{key_kind} \"{key_template}\" with {value_kind} \"{value_template}\""
                        )
                        .as_str(),
                    ),
                    drop_event: key_confined,
                    error: key_err,
                });
                if key_confined {
                    return Err(());
                }
            }
            (Ok(_), Err(val_err)) => {
                emit(TemplateRenderingError {
                    field: Some(
                        format!(
                            "{value_kind} \"{value_template}\" with {key_kind} \"{key_template}\""
                        )
                        .as_str(),
                    ),
                    drop_event: false,
                    error: val_err,
                });
            }
        }
    }

    for (k, v) in static_map {
        if let Some(discarded_v) = dynamic_map.insert(k.clone(), v.clone()) {
            warn!(
                key = %k,
                value = %v,
                discarded_value = %discarded_v,
                "Static {pair_kind} overrides dynamic {pair_kind}."
            );
        }
    }

    Ok(Vec::from_iter(dynamic_map))
}

fn remove_event_fields(event: &mut Event, enabled: bool, paths: &[OwnedTargetPath]) {
    if enabled {
        for path in paths {
            event.as_mut_log().remove(path);
        }
    }
}

impl EventEncoder {
    /// Renders each label pair. Returns `Err(())` if a key template rendered a
    /// confined value — the caller must drop the event as an intentional
    /// security discard (matches the `tenant_id` contract).
    fn build_labels(&self, event: &Event) -> Result<Vec<(String, String)>, ()> {
        build_template_pair_map(
            &self.labels,
            "label_key",
            "label_value",
            "label",
            self.expanded_key_case.lowercases(),
            event,
        )
    }

    fn remove_label_fields(&self, event: &mut Event) {
        if self.remove_label_fields {
            let paths: Vec<OwnedTargetPath> = self
                .labels
                .values()
                .filter_map(UnconfinedTemplate::get_fields)
                .flatten()
                .filter_map(|f| parse_target_path(f.as_str()).ok())
                .collect();
            remove_event_fields(event, true, &paths);
        }
    }

    fn build_structured_metadata(&self, event: &Event) -> Result<Vec<(String, String)>, ()> {
        build_template_pair_map(
            &self.structured_metadata,
            "structured_metadata_key",
            "structured_metadata_value",
            "structured_metadata",
            self.expanded_key_case.lowercases(),
            event,
        )
    }

    fn remove_structured_metadata_fields(&self, event: &mut Event) {
        if self.remove_structured_metadata_fields {
            let paths: Vec<OwnedTargetPath> = self
                .structured_metadata
                .values()
                .filter_map(UnconfinedTemplate::get_fields)
                .flatten()
                .filter_map(|f| parse_target_path(f.as_str()).ok())
                .collect();
            remove_event_fields(event, true, &paths);
        }
    }

    pub(super) fn encode_event(&mut self, mut event: Event) -> Option<LokiRecord> {
        let Ok(tenant_id) = self.key_partitioner.render_tenant_id(&event) else {
            return None; // Confined — intentional security drop
        };
        let finalizers = event.take_finalizers();
        let json_byte_size = event.estimated_json_encoded_size_of();
        let mut labels: Vec<(String, String)> = match self.build_labels(&event) {
            Ok(labels) => labels,
            Err(()) => return None, // Confined label — intentional security drop
        };
        self.remove_label_fields(&mut event);
        let structured_metadata: Vec<(String, String)> =
            match self.build_structured_metadata(&event) {
                Ok(md) => md,
                Err(()) => return None, // Confined structured_metadata — intentional security drop
            };
        self.remove_structured_metadata_fields(&mut event);

        let timestamp = match event.as_log().get_timestamp() {
            Some(Value::Timestamp(ts)) => {
                if let Some(timestamp) = ts.timestamp_nanos_opt() {
                    timestamp
                } else {
                    finalizers.update_status(EventStatus::Errored);
                    emit(LokiTimestampNonParsableEventsDropped);
                    return None;
                }
            }
            _ => chrono::Utc::now()
                .timestamp_nanos_opt()
                .expect("Timestamp out of range"),
        };

        if self.remove_timestamp {
            event.as_mut_log().remove_timestamp();
        }

        let event_count_tags = event.get_tags();

        self.transformer.transform(&mut event);
        let mut bytes = BytesMut::new();
        if self.encoder.encode(event, &mut bytes).is_err() {
            // The serializer already emitted an `EncoderSerializeError`. The
            // event can never be encoded, so reject it instead of sending an
            // empty line and reporting it as delivered.
            finalizers.update_status(EventStatus::Rejected);
            return None;
        }

        // If no labels are provided we set our own default
        // `{agent="vector"}` label. This can happen if the only
        // label is a templatable one but the event doesn't match.
        if labels.is_empty() {
            emit(LokiEventUnlabeledError);
            labels = vec![("agent".to_string(), "vector".to_string())];
        }

        let partition = PartitionKey { tenant_id };

        Some(LokiRecord {
            labels,
            event: LokiEvent {
                timestamp,
                event: bytes.freeze(),
                structured_metadata,
            },
            partition,
            finalizers,
            json_byte_size,
            event_count_tags,
        })
    }
}

struct FilteredRecord {
    pub rewritten: bool,
    pub inner: LokiRecord,
}

impl FilteredRecord {
    const fn rewritten(inner: LokiRecord) -> Self {
        Self {
            rewritten: true,
            inner,
        }
    }

    const fn valid(inner: LokiRecord) -> Self {
        Self {
            rewritten: false,
            inner,
        }
    }

    fn partition(&self) -> PartitionKey {
        self.inner.partition.clone()
    }
}

impl Finalizable for FilteredRecord {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.inner.take_finalizers()
    }
}

impl ByteSizeOf for FilteredRecord {
    fn size_of(&self) -> usize {
        self.inner.size_of()
    }

    fn allocated_bytes(&self) -> usize {
        self.inner.allocated_bytes()
    }
}

struct RecordFilter {
    timestamps: HashMap<PartitionKey, i64>,
    out_of_order_action: OutOfOrderAction,
}

impl RecordFilter {
    fn new(out_of_order_action: OutOfOrderAction) -> Self {
        Self {
            timestamps: HashMap::new(),
            out_of_order_action,
        }
    }
}

impl RecordFilter {
    fn filter_record(&mut self, mut record: LokiRecord) -> Option<FilteredRecord> {
        if let Some(latest) = self.timestamps.get_mut(&record.partition) {
            if record.event.timestamp < *latest {
                match self.out_of_order_action {
                    OutOfOrderAction::Drop => None,
                    OutOfOrderAction::RewriteTimestamp => {
                        record.event.timestamp = *latest;
                        Some(FilteredRecord::rewritten(record))
                    }
                    OutOfOrderAction::Accept => Some(FilteredRecord::valid(record)),
                }
            } else {
                *latest = record.event.timestamp;
                Some(FilteredRecord::valid(record))
            }
        } else {
            self.timestamps
                .insert(record.partition.clone(), record.event.timestamp);
            Some(FilteredRecord::valid(record))
        }
    }
}

pub(super) struct LokiSink {
    request_builder: LokiRequestBuilder,
    pub(super) encoder: EventEncoder,
    batch_settings: BatcherSettings,
    out_of_order_action: OutOfOrderAction,
    service: Svc<LokiService, LokiRetryLogic>,
    protocol: &'static str,
}

impl LokiSink {
    #[cfg(test)]
    pub(super) fn new(config: &LokiConfig, client: HttpClient) -> crate::Result<Self> {
        let validated = config.validate()?;
        Self::from_validated(config, validated, client)
    }

    /// Builds the sink from already-validated state. No pure validation is
    /// repeated here: auth, request limits, encoder, confined templates and
    /// batch settings all come from `validated`.
    pub(super) fn from_validated(
        config: &LokiConfig,
        validated: ValidatedLokiSink,
        client: HttpClient,
    ) -> crate::Result<Self> {
        let compression = config.compression;

        let protocol = get_http_scheme_from_uri(validated.endpoint.as_uri());
        let service = tower::ServiceBuilder::new()
            .settings(validated.request_limits.clone(), LokiRetryLogic)
            .service(LokiService::new(
                client,
                validated.endpoint.clone(),
                validated.auth.clone(),
                config.keep_alive_requests,
            )?);

        let batch_encoder = match config.compression {
            Compression::Snappy => LokiBatchEncoder(LokiBatchEncoding::Protobuf),
            _ => LokiBatchEncoder(LokiBatchEncoding::Json),
        };

        let serializer = config.encoding.build()?;
        let encoder = Encoder::<()>::new(serializer);

        Ok(Self {
            request_builder: LokiRequestBuilder {
                compression,
                encoder: batch_encoder,
            },
            encoder: EventEncoder {
                key_partitioner: KeyPartitioner::new(validated.tenant_id),
                transformer: validated.transformer,
                encoder,
                labels: validated.labels,
                structured_metadata: validated.structured_metadata,
                remove_label_fields: config.remove_label_fields,
                remove_structured_metadata_fields: config.remove_structured_metadata_fields,
                remove_timestamp: config.remove_timestamp,
                expanded_key_case: config.expanded_key_case,
            },
            batch_settings: validated.batch_settings,
            out_of_order_action: config.out_of_order_action,
            service,
            protocol,
        })
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let mut encoder = self.encoder.clone();
        let mut filter = RecordFilter::new(self.out_of_order_action);

        // out_of_order_action's that require a complete ordering are limited to building 1 request
        // at a time
        let request_builder_concurrency = match self.out_of_order_action {
            OutOfOrderAction::Accept => default_request_builder_concurrency_limit(),
            OutOfOrderAction::Drop | OutOfOrderAction::RewriteTimestamp => {
                NonZeroUsize::new(1).expect("static")
            }
        };
        let batch_settings = self.batch_settings;

        input
            .map(|event| encoder.encode_event(event))
            .filter_map(|event| async { event })
            .map(|record| filter.filter_record(record))
            .batched_partitioned(RecordPartitioner, batch_settings.timeout, |_| {
                batch_settings.as_byte_size_config()
            })
            .unwrap_infallible()
            .filter_map(|(partition, batch)| async {
                if let Some(partition) = partition {
                    let mut count: usize = 0;
                    let result = batch
                        .into_iter()
                        .flatten()
                        .map(|event| {
                            if event.rewritten {
                                count += 1;
                            }
                            event.inner
                        })
                        .collect::<Vec<_>>();
                    if count > 0 {
                        emit(LokiOutOfOrderEventRewritten { count });
                    }
                    Some((partition, result))
                } else {
                    emit(LokiOutOfOrderEventDroppedError { count: batch.len() });
                    None
                }
            })
            .request_builder(request_builder_concurrency, self.request_builder)
            .filter_map(|request| async move {
                match request {
                    Err(error) => {
                        emit(SinkRequestBuildError { error });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(self.service)
            .protocol(self.protocol)
            .run()
            .await
    }
}

#[async_trait::async_trait]
impl StreamSink<Event> for LokiSink {
    async fn run(mut self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use futures::stream::StreamExt;
    use vector_lib::{
        codecs::{JsonSerializerConfig, Transformer, encoding::AvroSerializerConfig},
        event::{BatchNotifier, BatchStatus, Event, LogEvent, ObjectMap, Value},
        finalization::AddBatchNotifier,
        lookup::PathPrefix,
    };

    use vrl::event_path;

    use super::{EventEncoder, KeyPartitioner, RecordFilter, confine_template_keys};
    use crate::{
        codecs::Encoder,
        config::log_schema,
        sinks::loki::config::{ExpandedKeyCase, LokiConfig, OutOfOrderAction},
        template::{ConfinedTemplate, ConfinementConfig, Template, UnconfinedTemplate},
        test_util::random_lines,
    };

    // Tests exercise the encoder, not confinement; build a checkerless confined label template.
    fn confined_label(s: &str) -> ConfinedTemplate {
        Template::try_from(s)
            .unwrap()
            .confine(&ConfinementConfig::unconfined(), LokiConfig::NAME, "labels")
            .unwrap()
    }

    fn unconfined_value(s: &str) -> UnconfinedTemplate {
        UnconfinedTemplate::try_from(s).unwrap()
    }

    #[test]
    fn confinement_allows_unprefixed_label_values() {
        let labels = HashMap::from([(
            Template::try_from("host").unwrap(),
            unconfined_value("{{ host }}"),
        )]);

        assert!(
            confine_template_keys(
                labels,
                &ConfinementConfig::default(),
                LokiConfig::NAME,
                "labels[key]",
            )
            .is_ok()
        );
    }

    #[test]
    fn confinement_still_rejects_unprefixed_label_keys() {
        let labels = HashMap::from([(
            Template::try_from("{{ label_name }}").unwrap(),
            unconfined_value("{{ label_value }}"),
        )]);

        assert!(
            confine_template_keys(
                labels,
                &ConfinementConfig::default(),
                LokiConfig::NAME,
                "labels[key]",
            )
            .is_err()
        );
    }

    #[test]
    fn encoder_no_labels() {
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels: HashMap::default(),
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };
        let mut event = Event::Log(LogEvent::from("hello world"));
        let log = event.as_mut_log();
        log.insert(
            (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
            chrono::Utc::now(),
        );
        let record = encoder.encode_event(event).unwrap();
        assert!(
            String::from_utf8_lossy(&record.event.event)
                .contains(log_schema().timestamp_key().unwrap().to_string().as_str())
        );
        assert_eq!(record.labels.len(), 1);
        assert_eq!(
            record.labels[0],
            ("agent".to_string(), "vector".to_string())
        );
    }

    #[test]
    fn encoder_encode_failure_rejects_event() {
        // Avro schema with a required `message` field; the event below does
        // not have one, so encoding must fail. The event must not be turned
        // into an (empty) Loki record, and its finalizer must report
        // `Rejected`, not `Delivered`.
        let schema = r#"{
            "type": "record",
            "name": "log",
            "fields": [{ "name": "message", "type": "string" }]
        }"#;
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(
                AvroSerializerConfig::new(schema.to_string())
                    .build()
                    .unwrap()
                    .into(),
            ),
            labels: HashMap::default(),
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let mut log = LogEvent::default();
        log.insert(event_path!("foo"), "bar");
        let mut event = Event::Log(log);
        event.add_batch_notifier(batch);

        let record = encoder.encode_event(event);
        assert!(
            record.is_none(),
            "an event that fails to encode must not produce a Loki record"
        );
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));
    }

    #[test]
    fn encoder_with_labels() {
        let mut labels = HashMap::default();
        labels.insert(confined_label("static"), unconfined_value("value"));
        labels.insert(
            confined_label("{{ name }}"),
            unconfined_value("{{ value }}"),
        );
        labels.insert(confined_label("test_key_*"), unconfined_value("{{ dict }}"));
        labels.insert(
            confined_label("going_to_fail_*"),
            unconfined_value("{{ value }}"),
        );
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };
        let mut event = Event::Log(LogEvent::from("hello world"));
        let log = event.as_mut_log();
        log.insert(
            (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
            chrono::Utc::now(),
        );
        log.insert(event_path!("name"), "foo");
        log.insert(event_path!("value"), "bar");

        let mut test_dict = ObjectMap::default();
        test_dict.insert("one".into(), Value::from("foo"));
        test_dict.insert("two".into(), Value::from("baz"));
        log.insert(event_path!("dict"), Value::from(test_dict));

        let record = encoder.encode_event(event).unwrap();
        assert!(
            String::from_utf8_lossy(&record.event.event)
                .contains(log_schema().timestamp_key().unwrap().to_string().as_str())
        );
        assert_eq!(record.labels.len(), 4);

        let labels: HashMap<String, String> = record.labels.into_iter().collect();
        assert_eq!(labels["static"], "value".to_string());
        assert_eq!(labels["foo"], "bar".to_string());
        assert_eq!(labels["test_key_one"], "foo".to_string());
        assert_eq!(labels["test_key_two"], "baz".to_string());
    }

    #[test]
    fn encoder_with_dynamic_labels() -> Result<(), serde_json::Error> {
        let mut labels = HashMap::default();
        labels.insert(
            confined_label("pod_labels_*"),
            unconfined_value("{{ kubernetes.pod_labels }}"),
        );
        labels.insert(confined_label("*"), unconfined_value("{{ metadata }}"));
        labels.insert(
            confined_label("cluster_name"),
            unconfined_value("static_cluster_name"),
        );

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };

        let message = r#"
        {
        	"kubernetes": {
        		"pod_labels": {
        			"app": "web-server",
        			"name": "unicorn"
        		}
        	},
        	"metadata": {
        		"cluster_name": "operations",
        		"cluster_environment": "development",
        		"cluster_version": "1.2.3"
        	}
        }
        "#;
        let msg: ObjectMap = serde_json::from_str(message)?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();

        assert_eq!(record.labels.len(), 5);
        let labels: HashMap<String, String> = record.labels.into_iter().collect();
        assert_eq!(labels["pod_labels_app"], "web-server".to_string());
        assert_eq!(labels["pod_labels_name"], "unicorn".to_string());
        assert_eq!(labels["cluster_name"], "static_cluster_name".to_string());
        assert_eq!(labels["cluster_environment"], "development".to_string());
        assert_eq!(labels["cluster_version"], "1.2.3".to_string());
        Ok(())
    }

    #[test]
    fn encoder_with_colliding_dynamic_labels() -> Result<(), serde_json::Error> {
        let mut labels = HashMap::default();
        labels.insert(confined_label("l1_*"), unconfined_value("{{ map1 }}"));
        labels.insert(confined_label("*"), unconfined_value("{{ map2 }}"));

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };

        let message = r#"
        {
        	"map1": {
        		"key1": "val1"
        	},
        	"map2": {
        		"l1_key1": "val2"
        	}
        }
        "#;
        let msg: ObjectMap = serde_json::from_str(message)?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();

        assert_eq!(record.labels.len(), 1);
        let labels: HashMap<String, String> = record.labels.into_iter().collect();
        // EventEncoder.labels is type HashMap (unordered) -> both values can be valid
        assert!(["val1".to_string(), "val2".to_string()].contains(&labels["l1_key1"]));
        Ok(())
    }

    #[test]
    fn encoder_with_failing_dynamic_label_expansion() -> Result<(), serde_json::Error> {
        let mut labels = HashMap::default();
        labels.insert(confined_label("missing_*"), unconfined_value("{{ map }}"));

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };

        let msg: ObjectMap = serde_json::from_str("{}")?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();

        assert_eq!(record.labels.len(), 1);
        let labels: HashMap<String, String> = record.labels.into_iter().collect();
        assert_eq!(labels["agent"], "vector".to_string());
        Ok(())
    }

    #[test]
    fn encoder_no_ts() {
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels: HashMap::default(),
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: true,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };
        let mut event = Event::Log(LogEvent::from("hello world"));
        let log = event.as_mut_log();
        log.insert(
            (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
            chrono::Utc::now(),
        );
        let record = encoder.encode_event(event).unwrap();
        assert!(
            !String::from_utf8_lossy(&record.event.event)
                .contains(log_schema().timestamp_key().unwrap().to_string().as_str())
        );
    }

    #[test]
    fn encoder_no_record_labels() {
        let mut labels = HashMap::default();
        labels.insert(confined_label("static"), unconfined_value("value"));
        labels.insert(
            confined_label("{{ name }}"),
            unconfined_value("{{ value }}"),
        );
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: true,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };
        let mut event = Event::Log(LogEvent::from("hello world"));
        let log = event.as_mut_log();
        log.insert(
            (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
            chrono::Utc::now(),
        );
        log.insert(event_path!("name"), "foo");
        log.insert(event_path!("value"), "bar");
        let record = encoder.encode_event(event).unwrap();
        assert!(!String::from_utf8_lossy(&record.event.event).contains("value"));
    }

    #[test]
    fn encoder_with_structured_metadata() -> Result<(), serde_json::Error> {
        let mut structured_metadata = HashMap::default();
        structured_metadata.insert(
            confined_label("pod_labels_*"),
            unconfined_value("{{ kubernetes.pod_labels }}"),
        );
        structured_metadata.insert(confined_label("*"), unconfined_value("{{ metadata }}"));
        structured_metadata.insert(
            confined_label("cluster_name"),
            unconfined_value("static_cluster_name"),
        );

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels: HashMap::default(),
            structured_metadata,
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };

        let message = r#"
        {
        	"kubernetes": {
        		"pod_labels": {
        			"app": "web-server",
        			"name": "unicorn"
        		}
        	},
        	"metadata": {
        		"cluster_name": "operations",
        		"cluster_environment": "development",
        		"cluster_version": "1.2.3"
        	}
        }
        "#;
        let msg: ObjectMap = serde_json::from_str(message)?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();

        assert_eq!(record.event.structured_metadata.len(), 5);
        let structured_metadata: HashMap<String, String> =
            record.event.structured_metadata.into_iter().collect();
        assert_eq!(
            structured_metadata["pod_labels_app"],
            "web-server".to_string()
        );
        assert_eq!(
            structured_metadata["pod_labels_name"],
            "unicorn".to_string()
        );
        assert_eq!(
            structured_metadata["cluster_name"],
            "static_cluster_name".to_string()
        );
        assert_eq!(
            structured_metadata["cluster_environment"],
            "development".to_string()
        );
        assert_eq!(structured_metadata["cluster_version"], "1.2.3".to_string());
        Ok(())
    }

    fn encode_structured_metadata_keys(
        expanded_key_case: ExpandedKeyCase,
    ) -> Result<HashMap<String, String>, serde_json::Error> {
        let mut structured_metadata = HashMap::default();
        structured_metadata.insert(confined_label("*"), unconfined_value("{{ attributes }}"));
        structured_metadata.insert(confined_label("ClusterName"), unconfined_value("ops"));

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels: HashMap::default(),
            structured_metadata,
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case,
        };

        let message = r#"
        {
        	"attributes": {
        		"userId": "1",
        		"userid": "2",
        		"workspace.Id": "3"
        	}
        }
        "#;
        let msg: ObjectMap = serde_json::from_str(message)?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();
        Ok(record.event.structured_metadata.into_iter().collect())
    }

    #[test]
    fn encoder_lowercases_expanded_structured_metadata_keys_by_default()
    -> Result<(), serde_json::Error> {
        let structured_metadata = encode_structured_metadata_keys(ExpandedKeyCase::Lowercase)?;

        // `userId` and `userid` collide after lowercasing, so only one of them is kept.
        assert_eq!(structured_metadata.len(), 3);
        assert!(structured_metadata.contains_key("userid"));
        assert!(!structured_metadata.contains_key("userId"));
        assert_eq!(structured_metadata["workspace_id"], "3");
        assert_eq!(structured_metadata["ClusterName"], "ops");
        Ok(())
    }

    #[test]
    fn encoder_keeps_expanded_label_key_case() -> Result<(), serde_json::Error> {
        let mut labels = HashMap::default();
        labels.insert(confined_label("*"), unconfined_value("{{ attributes }}"));

        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels,
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Preserve,
        };

        let message = r#"{"attributes": {"appName": "web", "appname": "worker"}}"#;
        let msg: ObjectMap = serde_json::from_str(message)?;
        let event = Event::Log(LogEvent::from(msg));
        let record = encoder.encode_event(event).unwrap();

        let labels: HashMap<String, String> = record.labels.into_iter().collect();
        assert_eq!(labels.get("appName").map(String::as_str), Some("web"));
        assert_eq!(labels.get("appname").map(String::as_str), Some("worker"));
        Ok(())
    }

    #[test]
    fn encoder_keeps_expanded_structured_metadata_key_case() -> Result<(), serde_json::Error> {
        let structured_metadata = encode_structured_metadata_keys(ExpandedKeyCase::Preserve)?;

        assert_eq!(structured_metadata.len(), 4);
        assert_eq!(structured_metadata["userId"], "1");
        assert_eq!(structured_metadata["userid"], "2");
        assert_eq!(structured_metadata["workspace_Id"], "3");
        assert_eq!(structured_metadata["ClusterName"], "ops");
        Ok(())
    }

    #[tokio::test]
    async fn filter_encoder_drop() {
        let mut encoder = EventEncoder {
            key_partitioner: KeyPartitioner::new(None),
            transformer: Transformer::default(),
            encoder: Encoder::<()>::new(JsonSerializerConfig::default().build().into()),
            labels: HashMap::default(),
            structured_metadata: HashMap::default(),
            remove_label_fields: false,
            remove_structured_metadata_fields: false,
            remove_timestamp: false,
            expanded_key_case: ExpandedKeyCase::Lowercase,
        };
        let base = chrono::Utc::now();
        let events = random_lines(100)
            .take(20)
            .map(|e| Event::Log(LogEvent::from(e)))
            .enumerate()
            .map(|(i, mut event)| {
                let log = event.as_mut_log();
                let ts = if i % 5 == 1 {
                    base
                } else {
                    base + chrono::Duration::seconds(
                        i64::try_from(i).expect("test index fits in i64"),
                    )
                };
                log.insert(
                    (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                    ts,
                );
                event
            })
            .collect::<Vec<_>>();
        let mut filter = RecordFilter::new(OutOfOrderAction::Drop);
        let stream = futures::stream::iter(events)
            .map(|event| encoder.encode_event(event))
            .filter_map(|event| async { event })
            .filter_map(|event| {
                let res = filter.filter_record(event);
                async { res }
            });
        tokio::pin!(stream);
        let mut result = Vec::new();
        while let Some(item) = stream.next().await {
            result.push(item);
        }
        assert_eq!(result.len(), 17);
    }
}
