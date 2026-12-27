use std::{collections::BTreeMap, convert::Infallible, fmt};
use vector_lib::internal_event::emit;

use vector_lib::lookup::lookup_v2::ConfigValuePath;
use vrl::path::PathPrefix;

use super::{
    ElasticsearchCommon, ElasticsearchConfig, VersionType,
    encoder::{DocumentMetadata, DocumentVersion, DocumentVersionType},
};
use crate::{
    sinks::{
        elasticsearch::{
            ElasticsearchCommonMode, encoder::ProcessedEvent,
            request_builder::ElasticsearchRequestBuilder, service::ElasticsearchRequest,
        },
        prelude::*,
        util::partitioner::render_partition_value,
    },
    transforms::metric_to_log::MetricToLog,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PartitionKey {
    pub headers: BTreeMap<String, String>,
}

/// Event after header rendering and encoding transforms, carrying its partition key.
struct KeyedProcessedEvent {
    key: PartitionKey,
    event: ProcessedEvent,
}

impl Finalizable for KeyedProcessedEvent {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.event.take_finalizers()
    }
}

impl ByteSizeOf for KeyedProcessedEvent {
    fn allocated_bytes(&self) -> usize {
        // Batch limits must follow post-transform size (except_fields / only_fields),
        // and count retained rendered header strings that stay on the keyed event.
        self.event.allocated_bytes() + self.key.headers.allocated_bytes()
    }
}

pub struct ElasticsearchSink<S> {
    pub batch_settings: BatcherSettings,
    pub request_builder: ElasticsearchRequestBuilder,
    pub transformer: Transformer,
    pub service: S,
    pub metric_to_log: MetricToLog,
    pub mode: ElasticsearchCommonMode,
    pub id_key_field: Option<ConfigValuePath>,
    pub template_headers: BTreeMap<String, ConfinedTemplate>,
}

impl<S> ElasticsearchSink<S> {
    pub fn new(
        common: &ElasticsearchCommon,
        config: &ElasticsearchConfig,
        service: S,
        batch_settings: BatcherSettings,
        template_headers: BTreeMap<String, ConfinedTemplate>,
    ) -> Self {
        ElasticsearchSink {
            batch_settings,
            request_builder: common.request_builder.clone(),
            transformer: config.encoding.clone(),
            service,
            metric_to_log: common.metric_to_log.clone(),
            mode: common.mode.clone(),
            id_key_field: config.id_key.clone(),
            template_headers,
        }
    }
}

impl<S> ElasticsearchSink<S>
where
    S: Service<ElasticsearchRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    /// Sends input events through the Elasticsearch service.
    ///
    /// # Errors
    /// Returns an error if the service fails while waiting to become ready.
    #[expect(
        clippy::result_unit_err,
        reason = "The sink only reports whether service readiness failed"
    )]
    pub async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let mode = self.mode;
        let id_key_field = self.id_key_field;
        let transformer = self.transformer.clone();
        let batch_settings = self.batch_settings;
        let template_headers = self.template_headers;

        input
            .scan(self.metric_to_log, |metric_to_log, event| {
                future::ready(Some(match event {
                    Event::Metric(metric) => metric_to_log.transform_one(metric),
                    Event::Log(log) => Some(log),
                    Event::Trace(_) => {
                        // Although technically this will cause the event to be dropped, due to the sink
                        // config it is not possible to send traces to this sink - so this situation can
                        // never occur. We don't need to emit an `EventsDropped` event.
                        None
                    }
                }))
            })
            .filter_map(|x| async move { x })
            // Render header templates from the original event, then transform so
            // `batch.max_bytes` uses post-filter size while headers still see excluded fields.
            .filter_map(move |log| {
                future::ready(match render_header_key(&template_headers, &log) {
                    Ok(Some(key)) => process_log(
                        log,
                        &mode,
                        id_key_field.as_ref(),
                        &transformer,
                    )
                    .map(|event| KeyedProcessedEvent { key, event }),
                    Ok(None) => None, // confinement discard (already logged)
                    Err(error) => {
                        // Mark acknowledgements Rejected — do not silently Deliver.
                        let _ = error.record_failure(log.metadata().finalizers());
                        None
                    }
                })
            })
            .batched_partitioned(
                KeyedEventPartitioner,
                batch_settings.timeout,
                |_| batch_settings.as_byte_size_config(),
            )
            .filter_map(|result| async move { result.ok() })
            .map(|(key, keyed)| {
                (
                    key,
                    keyed.into_iter().map(|item| item.event).collect::<Vec<_>>(),
                )
            })
            .request_builder(
                default_request_builder_concurrency_limit(),
                self.request_builder,
            )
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
            .run()
            .await
    }
}

fn render_header_key(
    headers: &BTreeMap<String, ConfinedTemplate>,
    event: &LogEvent,
) -> Result<Option<PartitionKey>, PreparationError<crate::template::TemplateRenderingError>> {
    let mut rendered = BTreeMap::new();
    for (name, template) in headers {
        match render_partition_value(template.render_string(event), "headers")? {
            PartitionDecision::Route(value) => {
                rendered.insert(name.clone(), value);
            }
            PartitionDecision::Discard => return Ok(None),
        }
    }
    Ok(Some(PartitionKey { headers: rendered }))
}

struct KeyedEventPartitioner;

impl Partitioner for KeyedEventPartitioner {
    type Item = KeyedProcessedEvent;
    type Key = PartitionKey;
    type Error = Infallible;

    fn partition(
        &self,
        event: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        Ok(PartitionDecision::Route(event.key.clone()))
    }
}

/// Any `None` values returned from this function will already result in a `TemplateRenderingError`
/// being emitted, so no further `EventsDropped` event needs emitting.
pub(super) fn process_log(
    mut log: LogEvent,
    mode: &ElasticsearchCommonMode,
    id_key_field: Option<&ConfigValuePath>,
    transformer: &Transformer,
) -> Option<ProcessedEvent> {
    let index = mode.index(&log)?;
    let bulk_action = mode.bulk_action(&log)?;

    if let Some(cfg) = mode.as_data_stream_config() {
        cfg.sync_fields(&mut log);
        cfg.remap_timestamp(&mut log);
    }

    let id = id_key_field
        .and_then(|key| log.remove((PathPrefix::Event, key)))
        .and_then(|id| id.to_str_lossy().map(Into::into));
    let document_metadata = match (id, mode.version_type(), mode.version(&log)) {
        (None, _, _) => DocumentMetadata::WithoutId,
        (Some(id), _, None) => DocumentMetadata::Id(id),
        (Some(id), version_type, Some(version)) => match version_type {
            VersionType::Internal => DocumentMetadata::Id(id),
            VersionType::External => DocumentMetadata::IdAndVersion(
                id,
                DocumentVersion {
                    kind: DocumentVersionType::External,
                    value: version,
                },
            ),
            VersionType::ExternalGte => DocumentMetadata::IdAndVersion(
                id,
                DocumentVersion {
                    kind: DocumentVersionType::ExternalGte,
                    value: version,
                },
            ),
        },
    };

    let mut event = Event::from(log);
    transformer.transform(&mut event);
    Some(ProcessedEvent {
        index,
        bulk_action,
        log: event.into_log(),
        document_metadata,
    })
}

#[async_trait]
impl<S> StreamSink<Event> for ElasticsearchSink<S>
where
    S: Service<ElasticsearchRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}
