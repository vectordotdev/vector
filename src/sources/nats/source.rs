use async_nats::jetstream::consumer::PullConsumer;
use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use snafu::ResultExt;
use vector_lib::internal_event::{emit, register};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::{DecoderFramedRead, decoding::StreamDecodingError},
    config::{LegacyKey, LogNamespace},
    internal_event::{
        ByteSize, BytesReceived, CountByteSize, EventsReceived, EventsReceivedHandle,
        InternalEventHandle as _, Protocol,
    },
    lookup::owned_value_path,
};
use vrl::value::{ObjectMap, Value};

use crate::{
    SourceSender,
    codecs::Decoder,
    common::backoff::ExponentialBackoff,
    event::Event,
    internal_events::StreamClosedError,
    shutdown::ShutdownSignal,
    sources::nats::config::{
        BuildError, ConsumerSnafu, JetStreamConfig, MessagesSnafu, NatsSourceConfig, SUBJECT_KEY,
        StreamSnafu, SubscribeSnafu,
    },
};

/// Converts a NATS [`HeaderMap`] into a [`Value`] suitable for insertion into an event.
///
/// Each header name maps to an array of its string values, since NATS headers
/// can be multi-valued.
fn headers_to_value(headers: &async_nats::HeaderMap) -> Value {
    let mut map = ObjectMap::new();
    for (name, values) in headers.iter() {
        let values = values
            .iter()
            .map(|value| Value::from(Bytes::copy_from_slice(value.as_str().as_bytes())))
            .collect::<Vec<_>>();
        map.insert(name.to_string().into(), Value::Array(values));
    }
    Value::Object(map)
}

/// The outcome of processing a single NATS message.
pub(super) enum ProcessingStatus {
    /// The message payload was fully decoded and sent downstream.
    Success,
    /// A non-recoverable error occurred while decoding the payload.
    Failed,
    /// The downstream channel is closed, and the source should shut down.
    ChannelClosed(vector_lib::source_sender::SendError),
}

/// Processes a single NATS message, sending decoded events downstream.
///
/// This function contains the common logic for both Core and JetStream NATS.
pub(super) async fn process_message(
    msg: &async_nats::Message,
    config: &NatsSourceConfig,
    decoder: &Decoder,
    log_namespace: LogNamespace,
    out: &mut SourceSender,
    events_received: &EventsReceivedHandle,
) -> ProcessingStatus {
    let mut framed = DecoderFramedRead::new(msg.payload.as_ref(), decoder.clone());
    let mut success = true;

    while let Some(next) = framed.next().await {
        match next {
            Ok((events, _byte_size)) => {
                let count = events.len();
                if count == 0 {
                    continue;
                }

                let byte_size = events.estimated_json_encoded_size_of();
                events_received.emit(CountByteSize(count, byte_size));
                let now = Utc::now();
                let events = events.into_iter().map(|mut event| {
                    if let Event::Log(ref mut log) = event {
                        log_namespace.insert_standard_vector_source_metadata(
                            log,
                            NatsSourceConfig::NAME,
                            now,
                        );
                        let legacy_subject_key_field = config
                            .subject_key_field
                            .path
                            .as_ref()
                            .map(LegacyKey::InsertIfEmpty);
                        log_namespace.insert_source_metadata(
                            NatsSourceConfig::NAME,
                            log,
                            legacy_subject_key_field,
                            &owned_value_path!(SUBJECT_KEY),
                            msg.subject.as_str(),
                        );

                        if let Some(headers_key) = config.headers_key.path.as_ref() {
                            // Always insert the field when `headers_key` is set so the event
                            // matches the declared schema, even if the message has no headers.
                            let headers = msg
                                .headers
                                .as_ref()
                                .map_or_else(|| Value::Object(ObjectMap::new()), headers_to_value);
                            log_namespace.insert_source_metadata(
                                NatsSourceConfig::NAME,
                                log,
                                Some(LegacyKey::Overwrite(headers_key)),
                                &owned_value_path!("headers"),
                                headers,
                            );
                        }
                    }
                    event
                });

                if let Err(error) = out.send_batch(events).await {
                    emit(StreamClosedError { count });
                    return ProcessingStatus::ChannelClosed(error);
                }
            }
            Err(error) => {
                success = false;
                // Error is logged by `vector_lib::codecs::Decoder`, no further
                // handling is needed here.
                if !error.can_continue() {
                    break;
                }
            }
        }
    }

    if success {
        ProcessingStatus::Success
    } else {
        ProcessingStatus::Failed
    }
}

pub(crate) async fn create_consumer_stream(
    connection: &async_nats::Client,
    js_config: &JetStreamConfig,
) -> Result<async_nats::jetstream::consumer::pull::Stream, BuildError> {
    let js = async_nats::jetstream::new(connection.clone());
    let stream = js
        .get_stream(&js_config.stream)
        .await
        .context(StreamSnafu)?;
    let consumer: PullConsumer = stream
        .get_consumer(&js_config.consumer)
        .await
        .context(ConsumerSnafu)?;
    consumer
        .stream()
        .max_messages_per_batch(js_config.batch_config.batch)
        .max_bytes_per_batch(js_config.batch_config.max_bytes)
        .messages()
        .await
        .context(MessagesSnafu)
}

pub(super) async fn run_nats_jetstream(
    config: NatsSourceConfig,
    connection: async_nats::Client,
    initial_messages: async_nats::jetstream::consumer::pull::Stream,
    decoder: Decoder,
    log_namespace: LogNamespace,
    mut shutdown: ShutdownSignal,
    mut out: SourceSender,
) -> vector_lib::source_sender::SendResult {
    let events_received = register(EventsReceived);
    let bytes_received = register(BytesReceived::from(Protocol::TCP));
    let mut backoff = ExponentialBackoff::default().max_delay(std::time::Duration::from_secs(30));

    let js_config = config
        .jetstream
        .as_ref()
        .expect("jetstream config must be present");

    let mut messages = initial_messages;

    loop {
        // `ShutdownSignal` fires once then polls `Pending` forever, so shutdown must be handled here via `select!`, not re-polled afterwards.
        loop {
            tokio::select! {
                biased;

                _ = &mut shutdown => return Ok(()),

                maybe_msg = messages.next() => {
                    match maybe_msg {
                        Some(Ok(msg)) => {
                            backoff.reset();
                            bytes_received.emit(ByteSize(msg.payload.len()));

                            let status = process_message(
                                &msg,
                                &config,
                                &decoder,
                                log_namespace,
                                &mut out,
                                &events_received,
                            )
                            .await;

                            match status {
                                ProcessingStatus::Success => {
                                    if let Err(err) = msg.ack().await {
                                        error!(message = "Failed to acknowledge JetStream message.", %err);
                                    }
                                }
                                ProcessingStatus::ChannelClosed(error) => return Err(error),
                                // Do not acknowledge on failure; the message will be redelivered.
                                ProcessingStatus::Failed => {}
                            }
                        }
                        Some(Err(err)) => {
                            warn!(message = "JetStream consumer stream error, recreating.", %err);
                            break;
                        }
                        // The pull stream ended; recover the consumer.
                        None => break,
                    }
                }
            }
        }

        // Reconnect: rebuild the consumer stream with backoff.
        // The durable consumer on the server tracks delivery state,
        // so we pick up where we left off.
        warn!(message = "JetStream pull stream terminated. Recovering consumer...");
        // Drop the failed stream so its background pull task stops issuing pulls and
        // buffering ack-pending deliveries while we back off.
        drop(messages);
        loop {
            let delay = backoff.next().expect("backoff never ends");
            tokio::select! {
                _ = &mut shutdown => return Ok(()),
                () = tokio::time::sleep(delay) => {},
            }

            match create_consumer_stream(&connection, js_config).await {
                Ok(m) => {
                    // Don't reset backoff on construction; a built stream hasn't pulled
                    // yet. Backoff is reset only after a message is successfully pulled.
                    messages = m;
                    break;
                }
                Err(err) => {
                    warn!(message = "Failed to recreate JetStream consumer stream, retrying.", %err);
                }
            }
        }
    }
}

pub(super) async fn run_nats_core(
    config: NatsSourceConfig,
    _connection: async_nats::Client,
    mut subscriber: async_nats::Subscriber,
    decoder: Decoder,
    log_namespace: LogNamespace,
    mut shutdown: ShutdownSignal,
    mut out: SourceSender,
) -> vector_lib::source_sender::SendResult {
    let events_received = register(EventsReceived);
    let bytes_received = register(BytesReceived::from(Protocol::TCP));

    loop {
        tokio::select! {
            biased;

             _ = &mut shutdown => {
                info!("Shutdown signal received. Draining NATS subscription...");
                if let Err(err) = subscriber.drain().await {
                    error!(message = "Failed to drain NATS subscription.", %err);
                }
            },

            maybe_msg = subscriber.next() => {
                match maybe_msg {
                    Some(msg) => {
                        bytes_received.emit(ByteSize(msg.payload.len()));
                        let status = process_message(
                            &msg,
                            &config,
                            &decoder,
                            log_namespace,
                            &mut out,
                            &events_received,
                        )
                        .await;

                        if let ProcessingStatus::ChannelClosed(error) = status {
                            return Err(error);
                        }
                    },
                    None => {
                        // The stream has ended. This happens naturally after a successful
                        // drain or if the connection is lost.
                        break;
                    }
                }
            }
        }
    }

    info!("NATS source drained and shut down gracefully.");
    Ok(())
}

pub(super) async fn create_subscription(
    config: &NatsSourceConfig,
) -> Result<(async_nats::Client, async_nats::Subscriber), BuildError> {
    let nc = config.connect().await?;

    let subscription = match &config.queue {
        None => nc.subscribe(config.subject.clone()).await,
        Some(queue) => {
            nc.queue_subscribe(config.subject.clone(), queue.clone())
                .await
        }
    };

    let subscription = subscription.context(SubscribeSnafu)?;

    Ok((nc, subscription))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_to_value_maps_names_to_arrays_of_values() {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("X-My-Custom-Header", "A");
        headers.insert("X-My-Custom-Timestamp", "1771517040123456000");

        let value = headers_to_value(&headers);

        let mut expected = ObjectMap::new();
        expected.insert(
            "X-My-Custom-Header".into(),
            Value::Array(vec![Value::from("A")]),
        );
        expected.insert(
            "X-My-Custom-Timestamp".into(),
            Value::Array(vec![Value::from("1771517040123456000")]),
        );

        assert_eq!(value, Value::Object(expected));
    }

    #[test]
    fn headers_to_value_collects_multiple_values_per_name() {
        let mut headers = async_nats::HeaderMap::new();
        headers.append("X-Multi", "one");
        headers.append("X-Multi", "two");

        let value = headers_to_value(&headers);

        let object = value.as_object().expect("headers should be an object");
        let values = object
            .get("X-Multi")
            .and_then(|v| v.as_array())
            .expect("X-Multi should be an array");

        assert_eq!(values.len(), 2);
        assert!(values.contains(&Value::from("one")));
        assert!(values.contains(&Value::from("two")));
    }

    #[test]
    fn headers_to_value_empty_map_is_empty_object() {
        let headers = async_nats::HeaderMap::new();
        let value = headers_to_value(&headers);
        assert_eq!(value, Value::Object(ObjectMap::new()));
    }
}
