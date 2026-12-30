//! Implementation of the `http` sink.

use vector_lib::internal_event::emit;

use crate::sinks::util::partitioner::render_partition_value;

use super::{batch::HttpBatchSizer, request_builder::HttpRequestBuilder};
use crate::sinks::{prelude::*, util::http::HttpRequest};
use crate::template::ConfinedUriTemplate;

pub(super) struct HttpSink<S> {
    service: S,
    uri: Option<ConfinedUriTemplate>,
    headers: Box<[ConfinedTemplate]>,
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
        uri: Option<ConfinedUriTemplate>,
        headers: Box<[ConfinedTemplate]>,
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
        let batch_sizer = HttpBatchSizer {
            encoder: self.request_builder.encoder.encoder.clone(),
        };
        input
            // Batch the input stream with size calculation based on the configured codec
            .batched_partitioned(
                KeyPartitioner::new(self.uri, self.headers),
                self.batch_settings.timeout,
                |_| self.batch_settings.as_item_size_config(batch_sizer.clone()),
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
    /// Rendered URI for dynamic URI templates, or `None` when the sink uses a
    /// pre-parsed static URI.
    pub uri: Option<String>,
    /// Rendered templated header values in the same order as
    /// `HttpSinkRequestBuilder::template_header_names`.
    pub headers: Box<[String]>,
}

struct KeyPartitioner {
    uri: Option<ConfinedUriTemplate>,
    headers: Box<[ConfinedTemplate]>,
}

impl KeyPartitioner {
    const fn new(uri: Option<ConfinedUriTemplate>, headers: Box<[ConfinedTemplate]>) -> Self {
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
        let uri = match &self.uri {
            Some(uri_template) => {
                let PartitionDecision::Route(uri) =
                    render_partition_value(uri_template.render_string(event), "uri")?
                else {
                    return Ok(PartitionDecision::Discard);
                };
                Some(uri)
            }
            None => None,
        };

        let headers = if self.headers.is_empty() {
            Box::new([])
        } else {
            let mut values = Vec::with_capacity(self.headers.len());
            for template in &self.headers {
                let PartitionDecision::Route(value) =
                    render_partition_value(template.render_string(event), "headers")?
                else {
                    return Ok(PartitionDecision::Discard);
                };
                values.push(value);
            }
            values.into_boxed_slice()
        };

        Ok(PartitionDecision::Route(PartitionKey { uri, headers }))
    }
}
