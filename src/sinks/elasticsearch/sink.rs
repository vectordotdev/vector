use std::{collections::BTreeMap, fmt};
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
            // Partition by rendered `request.headers` templates before encoding so fields
            // removed by `except_fields` (etc.) are still available for header templating.
            .batched_partitioned(
                HeaderPartitioner::new(self.template_headers),
                batch_settings.timeout,
                |_| batch_settings.as_byte_size_config(),
            )
            .filter_map(|result| async move { result.ok() })
            .filter_map(move |(key, logs)| {
                let processed: Vec<_> = logs
                    .into_iter()
                    .filter_map(|log| {
                        process_log(log, &mode, id_key_field.as_ref(), &transformer)
                    })
                    .collect();
                future::ready((!processed.is_empty()).then_some((key, processed)))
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

struct HeaderPartitioner {
    headers: BTreeMap<String, ConfinedTemplate>,
}

impl HeaderPartitioner {
    const fn new(headers: BTreeMap<String, ConfinedTemplate>) -> Self {
        Self { headers }
    }
}

impl Partitioner for HeaderPartitioner {
    type Item = LogEvent;
    type Key = PartitionKey;
    type Error = crate::template::TemplateRenderingError;

    fn partition(
        &self,
        event: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let mut headers = BTreeMap::new();
        for (name, template) in &self.headers {
            let PartitionDecision::Route(value) =
                render_partition_value(template.render_string(event), "headers")?
            else {
                return Ok(PartitionDecision::Discard);
            };
            headers.insert(name.clone(), value);
        }

        Ok(PartitionDecision::Route(PartitionKey { headers }))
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
    let log = {
        let mut event = Event::from(log);
        transformer.transform(&mut event);
        event.into_log()
    };
    Some(ProcessedEvent {
        index,
        bulk_action,
        log,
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
