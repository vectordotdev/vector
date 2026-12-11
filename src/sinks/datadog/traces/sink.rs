use std::{fmt::Debug, sync::Arc};

use async_trait::async_trait;
use futures_util::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::sync::oneshot::{Sender, channel};
use tower::Service;
use vector_lib::{
    config::log_schema,
    event::{Event, TraceLayout, Value},
    internal_event::emit,
    partition::{PartitionDecision, Partitioner},
    sink::{PreparationError, StreamSink},
    stream::{BatcherSettings, DriverResponse},
};
use vrl::{event_path, path::PathPrefix};

use super::service::TraceApiRequest;
use crate::{
    internal_events::DatadogTracesEncodingError,
    sinks::{datadog::traces::request_builder::DatadogTracesRequestBuilder, util::SinkBuilderExt},
};

#[derive(Default)]
struct EventPartitioner;

// Use all fields from the top level protobuf construct associated with the API key
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub(crate) struct PartitionKey {
    pub(crate) api_key: Option<Arc<str>>,
    pub(crate) env: Option<String>,
    pub(crate) hostname: Option<String>,
    pub(crate) agent_version: Option<String>,
    // Those two last fields are configuration value and not a per-trace/span information, they come from the Datadog
    // trace-agent config directly: https://github.com/DataDog/datadog-agent/blob/0f73a78/pkg/trace/config/config.go#L293-L294
    pub(crate) target_tps: Option<i64>,
    pub(crate) error_tps: Option<i64>,
    /// When set, the batch is encoded as `idxTracerPayloads` instead of legacy tracer payloads.
    pub(crate) idx: bool,
}

impl Partitioner for EventPartitioner {
    type Item = Event;
    type Key = PartitionKey;
    type Error = std::convert::Infallible;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let key = match item {
            Event::Metric(_) => {
                panic!("unexpected metric");
            }
            Event::Log(_) => {
                panic!("unexpected log");
            }
            Event::Trace(t) => PartitionKey {
                api_key: item.metadata().datadog_api_key(),
                env: t
                    .get(event_path!("env"))
                    .map(|s| s.to_string_lossy().into_owned()),
                hostname: log_schema().host_key().and_then(|key| {
                    t.get((PathPrefix::Event, key))
                        .map(|s| s.to_string_lossy().into_owned())
                }),
                agent_version: t
                    .get(event_path!("agent_version"))
                    .map(|s| s.to_string_lossy().into_owned()),
                target_tps: t.get(event_path!("target_tps")).and_then(Value::as_integer),
                error_tps: t.get(event_path!("error_tps")).and_then(Value::as_integer),
                idx: t.metadata().trace_layout() == Some(TraceLayout::DatadogIdx),
            },
        };
        Ok(PartitionDecision::Route(key))
    }
}

pub(super) struct TracesSink<S> {
    service: S,
    request_builder: DatadogTracesRequestBuilder,
    batch_settings: BatcherSettings,
    shutdown: Sender<Sender<()>>,
    protocol: String,
}

impl<S> TracesSink<S>
where
    S: Service<TraceApiRequest> + Send,
    S::Error: Debug + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse,
{
    pub(super) const fn new(
        service: S,
        request_builder: DatadogTracesRequestBuilder,
        batch_settings: BatcherSettings,
        shutdown: Sender<Sender<()>>,
        protocol: String,
    ) -> Self {
        TracesSink {
            service,
            request_builder,
            batch_settings,
            shutdown,
            protocol,
        }
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let batch_settings = self.batch_settings;

        input
            .batched_partitioned(EventPartitioner, batch_settings.timeout, |_| {
                batch_settings.as_byte_size_config()
            })
            .unwrap_infallible()
            .incremental_request_builder(self.request_builder)
            .flat_map(stream::iter)
            .filter_map(|request| async move {
                match request {
                    Err(e) => {
                        let (error_message, error_reason, dropped_events) = e.into_parts();
                        emit(DatadogTracesEncodingError {
                            error_message,
                            error_reason,
                            dropped_events,
                        });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(self.service)
            .protocol(self.protocol)
            .run()
            .await?;

        // Create a channel for the stats flushing thread to communicate back that it has flushed
        // remaining stats. This is necessary so that we do not terminate the process while the
        // stats flushing thread is trying to complete the HTTP request.
        let (sender, receiver) = channel();

        // Signal the stats thread task to flush remaining payloads and shutdown.
        _ = self.shutdown.send(sender);

        // The stats flushing thread has until the component shutdown grace period to end
        // gracefully. Otherwise the sink + stats flushing thread will be killed and an error
        // reported upstream.
        receiver.await.map_err(|_| ())
    }
}

#[async_trait]
impl<S> StreamSink<Event> for TracesSink<S>
where
    S: Service<TraceApiRequest> + Send,
    S::Error: Debug + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::event::TraceLayout;

    use vector_lib::partition::{PartitionDecision, Partitioner};

    use super::{EventPartitioner, PartitionKey};
    use crate::event::{Event, TraceEvent};

    fn routed_key(event: &Event) -> PartitionKey {
        match EventPartitioner.partition(event).unwrap() {
            PartitionDecision::Route(key) => key,
            PartitionDecision::Discard => panic!("trace events are routed"),
        }
    }

    #[test]
    fn idx_layout_is_partitioned_separately_from_legacy() {
        let legacy = Event::Trace(TraceEvent::default());
        let mut native_trace = TraceEvent::default();
        native_trace
            .metadata_mut()
            .set_trace_layout(TraceLayout::DatadogIdx);
        let native = Event::Trace(native_trace);

        let legacy_key = routed_key(&legacy);
        let native_key = routed_key(&native);
        assert!(!legacy_key.idx);
        assert!(native_key.idx);
        assert_ne!(legacy_key, native_key);
    }
}
