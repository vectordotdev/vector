//! The stream driver of the `gcp_secops_logs` sink.

use std::{fmt, sync::Arc};

use tracing::Instrument as _;

use super::{request_builder::SecOpsLogsRequestBuilder, service::SecOpsLogsRequest};
use crate::sinks::{gcp_chronicle_unstructured::partitioner::ChroniclePartitioner, prelude::*};

pub(super) struct SecOpsLogsSink<S> {
    service: S,
    request_builder: SecOpsLogsRequestBuilder,
    partitioner: ChroniclePartitioner,
    batch_settings: BatcherSettings,
    protocol: &'static str,
}

impl<S> SecOpsLogsSink<S> {
    pub(super) const fn new(
        service: S,
        request_builder: SecOpsLogsRequestBuilder,
        partitioner: ChroniclePartitioner,
        batch_settings: BatcherSettings,
        protocol: &'static str,
    ) -> Self {
        Self {
            service,
            request_builder,
            partitioner,
            batch_settings,
            protocol,
        }
    }
}

impl<S> SecOpsLogsSink<S>
where
    S: Service<SecOpsLogsRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let batch_settings = self.batch_settings;
        let request_builder = Arc::new(self.request_builder);

        input
            .batched_partitioned(self.partitioner, batch_settings.timeout, |_| {
                batch_settings.as_byte_size_config()
            })
            .filter_map(|result| async move { result.ok() })
            // One batch can become several requests, so this cannot use `request_builder`.
            .concurrent_map(
                default_request_builder_concurrency_limit(),
                move |(key, batch)| {
                    let request_builder = Arc::clone(&request_builder);
                    Box::pin(
                        async move { request_builder.build_requests(&key, batch) }
                            .in_current_span(),
                    )
                },
            )
            .flat_map(futures::stream::iter)
            .into_driver(self.service)
            .protocol(self.protocol)
            .run()
            .await
    }
}

#[async_trait]
impl<S> StreamSink<Event> for SecOpsLogsSink<S>
where
    S: Service<SecOpsLogsRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}
