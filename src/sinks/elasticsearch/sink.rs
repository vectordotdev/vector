use std::{cell::Cell, fmt};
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
            BulkAction, ElasticsearchCommonMode, encoder::ProcessedEvent,
            request_builder::ElasticsearchRequestBuilder, service::ElasticsearchRequest,
        },
        prelude::*,
    },
    transforms::metric_to_log::MetricToLog,
};

#[derive(Clone, Eq, Hash, PartialEq)]
pub struct PartitionKey {
    pub index: String,
    pub bulk_action: BulkAction,
}

pub struct ElasticsearchSink<S> {
    pub batch_settings: BatcherSettings,
    pub request_builder: ElasticsearchRequestBuilder,
    pub transformer: Transformer,
    pub service: S,
    pub metric_to_log: MetricToLog,
    pub mode: ElasticsearchCommonMode,
    pub id_key_field: Option<ConfigValuePath>,
}

impl<S> ElasticsearchSink<S> {
    pub fn new(
        common: &ElasticsearchCommon,
        config: &ElasticsearchConfig,
        service: S,
        batch_settings: BatcherSettings,
    ) -> Self {
        ElasticsearchSink {
            batch_settings,
            request_builder: common.request_builder.clone(),
            transformer: config.encoding.clone(),
            service,
            metric_to_log: common.metric_to_log.clone(),
            mode: common.mode.clone(),
            id_key_field: config.id_key.clone(),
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
        let id_key = self.id_key_field.as_ref().map(IdKey::new);
        let transformer = self.transformer.clone();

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
            .filter_map(move |log| {
                future::ready(process_log(log, &mode, id_key.as_ref(), &transformer))
            })
            .batched(self.batch_settings.as_byte_size_config())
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

/// The `id_key` of a sink, and whether the sink has logged a value that cannot be used as an ID.
pub(super) struct IdKey<'a> {
    field: &'a ConfigValuePath,
    invalid_type_logged: Cell<bool>,
}

impl<'a> IdKey<'a> {
    pub(super) const fn new(field: &'a ConfigValuePath) -> Self {
        Self {
            field,
            invalid_type_logged: Cell::new(false),
        }
    }

    #[cfg(test)]
    pub(super) const fn invalid_type_logged(&self) -> bool {
        self.invalid_type_logged.get()
    }

    /// Removes the value from the event and converts it to a document ID, which is always a string
    /// in Elasticsearch. A missing or null value is a valid way to send an event without one.
    fn take_document_id(&self, log: &mut LogEvent) -> Option<String> {
        let value = log.remove((PathPrefix::Event, self.field))?;
        let id = match &value {
            Value::Null => return None,
            Value::Integer(id) => Some(id.to_string()),
            value => value.to_str_lossy().map(Into::into),
        };
        // Log this only once. The sink may receive Vector's own logs, and then a warning for each
        // event could trigger the next one without end.
        if id.is_none() && !self.invalid_type_logged.replace(true) {
            warn!(
                message = "The value of `id_key` must be a string or an integer. Events with other types are sent without a document ID. This is only logged once.",
                kind = value.kind_str(),
            );
        }
        id
    }
}

/// Any `None` values returned from this function will already result in a `TemplateRenderingError`
/// being emitted, so no further `EventsDropped` event needs emitting.
pub(super) fn process_log(
    mut log: LogEvent,
    mode: &ElasticsearchCommonMode,
    id_key: Option<&IdKey<'_>>,
    transformer: &Transformer,
) -> Option<ProcessedEvent> {
    let index = mode.index(&log)?;
    let bulk_action = mode.bulk_action(&log)?;

    if let Some(cfg) = mode.as_data_stream_config() {
        cfg.sync_fields(&mut log);
        cfg.remap_timestamp(&mut log);
    }

    let id = id_key.and_then(|key| key.take_document_id(&mut log));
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
