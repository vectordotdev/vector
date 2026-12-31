use std::fmt;

use vector_lib::{
    byte_size_of::ByteSizeOf,
    event::{Metric, MetricKind},
    internal_event::emit,
    stream::batcher::{data::BatchData, limiter::ByteSizeOfItemSize},
};

use super::{
    PartitionKey, PrometheusMetricNormalize,
    request_builder::{RemoteWriteEncoder, RemoteWriteRequest, RemoteWriteRequestBuilder},
};
use crate::sinks::{
    prelude::*,
    util::{
        buffer::metrics::{MetricNormalizer, MetricSet},
        builder::metric_ttl,
    },
};

pub(super) struct RemoteWriteMetric {
    pub(super) metric: Metric,
    tenant_id: Option<String>,
}

impl Finalizable for RemoteWriteMetric {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.metric.take_finalizers()
    }
}

impl GetEventCountTags for RemoteWriteMetric {
    fn get_tags(&self) -> TaggedEventsSent {
        self.metric.get_tags()
    }
}

impl EstimatedJsonEncodedSizeOf for RemoteWriteMetric {
    fn estimated_json_encoded_size_of(&self) -> JsonSize {
        self.metric.estimated_json_encoded_size_of()
    }
}

impl ByteSizeOf for RemoteWriteMetric {
    fn allocated_bytes(&self) -> usize {
        self.metric.allocated_bytes()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PrometheusRemoteWriteDefaultBatchSettings;

impl SinkBatchSettings for PrometheusRemoteWriteDefaultBatchSettings {
    const MAX_EVENTS: Option<usize> = Some(1_000);
    const MAX_BYTES: Option<usize> = None;
    const TIMEOUT_SECS: f64 = 1.0;
}

pub(super) struct PrometheusTenantIdPartitioner;

impl Partitioner for PrometheusTenantIdPartitioner {
    type Item = RemoteWriteMetric;
    type Key = PartitionKey;
    type Error = std::convert::Infallible;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        Ok(PartitionDecision::Route(PartitionKey {
            tenant_id: item.tenant_id.clone(),
        }))
    }
}

pub(super) enum BatchedMetrics {
    Aggregated(MetricSet),
    Unaggregated(Vec<Metric>),
}

impl BatchedMetrics {
    pub(super) fn into_metrics(self) -> Vec<Metric> {
        match self {
            BatchedMetrics::Aggregated(metrics) => metrics.into_metrics(),
            BatchedMetrics::Unaggregated(metrics) => metrics,
        }
    }

    pub(super) fn insert_update(&mut self, metric: Metric) {
        match self {
            BatchedMetrics::Aggregated(metrics) => metrics.insert_update(metric),
            BatchedMetrics::Unaggregated(metrics) => metrics.push(metric),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            BatchedMetrics::Aggregated(metrics) => metrics.len(),
            BatchedMetrics::Unaggregated(metrics) => metrics.len(),
        }
    }
}

pub(super) struct EventCollection {
    pub(super) finalizers: EventFinalizers,
    pub(super) events: BatchedMetrics,
    pub(super) events_byte_size: usize,
    pub(super) events_json_byte_size: GroupedCountByteSize,
}

impl EventCollection {
    /// Creates a new event collection that will either aggregate the incremental metrics
    /// or store all the metrics, depending on the value of the `aggregate` parameter.
    fn new(aggregate: bool) -> Self {
        Self {
            finalizers: EventFinalizers::default(),
            events: if aggregate {
                BatchedMetrics::Aggregated(MetricSet::default())
            } else {
                BatchedMetrics::Unaggregated(Vec::default())
            },
            events_byte_size: Default::default(),
            events_json_byte_size: telemetry().create_request_count_byte_size(),
        }
    }

    const fn is_aggregated(&self) -> bool {
        matches!(self.events, BatchedMetrics::Aggregated(_))
    }
}

impl BatchData<RemoteWriteMetric> for EventCollection {
    type Batch = Self;

    fn len(&self) -> usize {
        self.events.len()
    }

    fn take_batch(&mut self) -> Self::Batch {
        let mut new = Self::new(self.is_aggregated());
        std::mem::swap(self, &mut new);
        new
    }

    fn push_item(&mut self, mut item: RemoteWriteMetric) {
        self.finalizers
            .merge(item.metric.metadata_mut().take_finalizers());
        self.events_byte_size += item.size_of();
        self.events_json_byte_size
            .add_event(&item.metric, item.estimated_json_encoded_size_of());
        self.events.insert_update(item.metric);
    }
}

pub(super) struct RemoteWriteSink<S> {
    pub(super) tenant_id: Option<ConfinedTemplate>,
    pub(super) batch_settings: BatcherSettings,
    pub(super) aggregate: bool,
    pub(super) compression: super::Compression,
    pub(super) default_namespace: Option<String>,
    pub(super) buckets: Vec<f64>,
    pub(super) quantiles: Vec<f64>,
    pub(super) expire_metrics_secs: Option<f64>,
    pub(super) service: S,
}

impl<S> RemoteWriteSink<S>
where
    S: Service<RemoteWriteRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let request_builder = RemoteWriteRequestBuilder {
            compression: self.compression,
            encoder: RemoteWriteEncoder {
                default_namespace: self.default_namespace.clone(),
                buckets: self.buckets.clone(),
                quantiles: self.quantiles.clone(),
            },
        };

        let batch_settings = self.batch_settings;
        let tenant_id = self.tenant_id.clone();
        let service = self.service;
        let mut normalizer = match metric_ttl(self.expire_metrics_secs) {
            Some(ttl) => MetricNormalizer::with_ttl(PrometheusMetricNormalize, ttl),
            None => MetricNormalizer::default(),
        };

        input
            .filter_map(|event| future::ready(event.try_into_metric()))
            .filter_map(move |event| {
                future::ready(make_remote_write_event(
                    tenant_id.as_ref(),
                    event,
                    &mut normalizer,
                ))
            })
            .batched_partitioned(
                PrometheusTenantIdPartitioner,
                batch_settings.timeout,
                |_| {
                    batch_settings
                        .as_reducer_config(ByteSizeOfItemSize, EventCollection::new(self.aggregate))
                },
            )
            .unwrap_infallible()
            .request_builder(default_request_builder_concurrency_limit(), request_builder)
            .filter_map(|request| async move {
                match request {
                    Err(e) => {
                        error!("Failed to build Remote Write request: {e:?}.");
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(service)
            .run()
            .await
    }
}

#[async_trait]
impl<S> StreamSink<Event> for RemoteWriteSink<S>
where
    S: Service<RemoteWriteRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

fn make_remote_write_event(
    tenant_id: Option<&ConfinedTemplate>,
    mut metric: Metric,
    normalizer: &mut MetricNormalizer<PrometheusMetricNormalize>,
) -> Option<RemoteWriteMetric> {
    let partitioned = tenant_id.is_some();
    let tenant_id = match tenant_id {
        None => None,
        Some(template) => match template.render_string(&metric) {
            Ok(s) => Some(s),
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
                if confined {
                    return None; // Confined — intentional security drop
                }
                None
            }
        },
    };

    // Match the collector's single-value projection only after rendering the template.
    if let Some(tags) = metric.tags_mut() {
        tags.retain(|_, values| values.as_single().is_some_and(|value| !value.is_empty()));
    }
    metric.reduce_tags_to_single();

    // MetricSet keys increments by series. Scope the cache key to the tenant
    // without reserving a user label or keeping a separate cache per tenant.
    // Length-prefix tenant IDs and distinguish a missing tenant from an empty ID.
    let metric = if partitioned && metric.kind() == MetricKind::Incremental {
        let name = metric.name().to_owned();
        let key = match &tenant_id {
            Some(id) => format!("{}:{id}{name}", id.len()),
            None => format!(":{name}"),
        };
        normalizer.normalize(metric.with_name(key))?.with_name(name)
    } else {
        normalizer.normalize(metric)?
    };

    Some(RemoteWriteMetric { metric, tenant_id })
}
