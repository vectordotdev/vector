//! Implementation of the `http` sink.

use std::collections::BTreeMap;
use vector_lib::internal_event::emit;

use crate::sinks::util::partitioner::render_partition_value;

use super::{batch::HttpBatchConfig, request_builder::HttpRequestBuilder};
use crate::sinks::{prelude::*, util::http::HttpRequest};
use crate::template::ConfinedUriTemplate;

pub(super) struct HttpSink<S> {
    service: S,
    uri: ConfinedUriTemplate,
    headers: BTreeMap<String, ConfinedTemplate>,
    batch_settings: BatcherSettings,
    request_builder: HttpRequestBuilder,
}

impl<S> HttpSink<S>
where
    S: Service<HttpRequest<PartitionKey>> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: std::fmt::Debug + Into<crate::Error> + Send,
{
    /// Creates a new `HttpSink`.
    pub(super) const fn new(
        service: S,
        uri: ConfinedUriTemplate,
        headers: BTreeMap<String, ConfinedTemplate>,
        batch_settings: BatcherSettings,
        request_builder: HttpRequestBuilder,
    ) -> Self {
        Self {
            service,
            uri,
            headers,
            batch_settings,
            request_builder,
        }
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let encoder = self.request_builder.encoder.encoder.clone();
        let cache_encoding = self.request_builder.encoder.can_cache_encoding();
        input
            // Batch the input stream with size calculation based on the configured codec
            .batched_partitioned(
                KeyPartitioner::new(self.uri, self.headers),
                self.batch_settings.timeout,
                |_| HttpBatchConfig::new(self.batch_settings, encoder.clone(), cache_encoding),
            )
            .filter_map(|result| async move { result.ok() })
            // Build requests with default concurrency limit.
            .request_builder(
                default_request_builder_concurrency_limit(),
                self.request_builder,
            )
            // Filter out any errors that occurred in the request building.
            .filter_map(|request| async move {
                match request {
                    Err(error) => {
                        emit(SinkRequestBuildError { error });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            // Generate the driver that will send requests and handle retries,
            // event finalization, and logging/internal metric reporting.
            .into_driver(self.service)
            .run()
            .await
    }
}

#[async_trait::async_trait]
impl<S> StreamSink<Event> for HttpSink<S>
where
    S: Service<HttpRequest<PartitionKey>> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: std::fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(
        self: Box<Self>,
        input: futures_util::stream::BoxStream<'_, Event>,
    ) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

#[derive(Eq, PartialEq, Clone, Debug, Hash)]
pub(super) struct PartitionKey {
    pub uri: String,
    pub headers: BTreeMap<String, String>,
}

struct KeyPartitioner {
    uri: ConfinedUriTemplate,
    headers: BTreeMap<String, ConfinedTemplate>,
}

impl KeyPartitioner {
    const fn new(uri: ConfinedUriTemplate, headers: BTreeMap<String, ConfinedTemplate>) -> Self {
        Self { uri, headers }
    }
}

impl Partitioner for KeyPartitioner {
    type Item = Event;
    type Key = PartitionKey;
    type Error = crate::template::TemplateRenderingError;

    fn partition(
        &self,
        event: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let PartitionDecision::Route(uri) =
            render_partition_value(self.uri.render_string(event), "uri")?
        else {
            return Ok(PartitionDecision::Discard);
        };

        let mut headers = BTreeMap::new();
        for (name, template) in &self.headers {
            let PartitionDecision::Route(value) =
                render_partition_value(template.render_string(event), "headers")?
            else {
                return Ok(PartitionDecision::Discard);
            };
            headers.insert(name.clone(), value);
        }

        Ok(PartitionDecision::Route(PartitionKey { uri, headers }))
    }
}
