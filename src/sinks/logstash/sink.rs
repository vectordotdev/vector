use std::{fmt, num::NonZeroUsize};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use tower::Service;
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    config::telemetry,
    internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit},
    request_metadata::GroupedCountByteSize,
    stream::{BatcherSettings, DriverResponse, batcher::data::BatchReduce},
};

use super::{compression::LogstashCompression, protocol::encode_window, service::LogstashRequest};
use crate::{
    codecs::Transformer,
    event::{Event, EventFinalizers, EventStatus, Finalizable},
    internal_events::SinkRequestBuildError,
    sinks::util::{SinkBuilderExt, StreamSink, metadata::RequestMetadataBuilder},
};

/// Data for a single event.
struct EventData {
    byte_size: usize,
    json_byte_size: GroupedCountByteSize,
    finalizers: EventFinalizers,
    payload: Bytes,
}

/// Temporary struct to collect events during batching.
struct EventCollection {
    finalizers: EventFinalizers,
    payloads: Vec<Bytes>,
    events_byte_size: usize,
    events_json_byte_size: GroupedCountByteSize,
}

impl Default for EventCollection {
    fn default() -> Self {
        Self {
            finalizers: EventFinalizers::default(),
            payloads: Vec::default(),
            events_byte_size: Default::default(),
            events_json_byte_size: telemetry().create_request_count_byte_size(),
        }
    }
}

pub(super) struct LogstashSink<S> {
    pub batch_settings: BatcherSettings,
    pub transformer: Transformer,
    pub compression: LogstashCompression,
    pub service: S,
}

impl<S> LogstashSink<S>
where
    S: Service<LogstashRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let transformer = self.transformer;
        let compression = self.compression.as_flate2();

        input
            .filter_map(move |mut event| {
                transformer.transform(&mut event);
                let payload = if event.as_log().as_map().is_some() {
                    serde_json::to_vec(event.as_log()).map_err(|error| error.to_string())
                } else {
                    Err("Event is not an object.".to_string())
                };
                std::future::ready(match payload {
                    Ok(payload) => {
                        let mut byte_size = telemetry().create_request_count_byte_size();
                        byte_size.add_event(&event, event.estimated_json_encoded_size_of());

                        Some(EventData {
                            byte_size: event.size_of(),
                            json_byte_size: byte_size,
                            finalizers: event.take_finalizers(),
                            payload: payload.into(),
                        })
                    }
                    Err(error) => {
                        emit(SinkRequestBuildError { error });
                        emit(ComponentEventsDropped::<UNINTENTIONAL> {
                            count: 1,
                            reason: "Failed to encode event as a JSON object.",
                        });
                        event
                            .as_log()
                            .metadata()
                            .update_status(EventStatus::Rejected);
                        None
                    }
                })
            })
            .batched(self.batch_settings.as_reducer_config(
                |data: &EventData| data.payload.len(),
                BatchReduce::new(|event_collection: &mut EventCollection, item: EventData| {
                    event_collection.finalizers.merge(item.finalizers);
                    event_collection.payloads.push(item.payload);
                    event_collection.events_byte_size += item.byte_size;
                    event_collection.events_json_byte_size += item.json_byte_size;
                }),
            ))
            .filter_map(move |event_collection| {
                let builder = RequestMetadataBuilder::new(
                    event_collection.payloads.len(),
                    event_collection.events_byte_size,
                    event_collection.events_json_byte_size,
                );
                let last_seq = u32::try_from(event_collection.payloads.len())
                    .expect("batch event count should fit a sequence number");

                std::future::ready(
                    match encode_window(
                        event_collection.payloads.iter().map(AsRef::as_ref),
                        compression,
                    ) {
                        Ok(window) => {
                            let bytes_len = NonZeroUsize::new(window.len())
                                .expect("window should never be zero length");

                            Some(LogstashRequest {
                                finalizers: event_collection.finalizers,
                                metadata: builder.with_request_size(bytes_len),
                                window,
                                last_seq,
                            })
                        }
                        Err(error) => {
                            emit(SinkRequestBuildError { error });
                            emit(ComponentEventsDropped::<UNINTENTIONAL> {
                                count: event_collection.payloads.len(),
                                reason: "Failed to encode window.",
                            });
                            event_collection
                                .finalizers
                                .update_status(EventStatus::Rejected);
                            None
                        }
                    },
                )
            })
            .into_driver(self.service)
            .run()
            .await
    }
}

#[async_trait]
impl<S> StreamSink<Event> for LogstashSink<S>
where
    S: Service<LogstashRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        self.run_inner(input).await
    }
}
