use std::{collections::HashMap, panic, str::FromStr, sync::Arc};
use vector_lib::internal_event::{emit, register};

use aws_sdk_sqs::{
    Client as SqsClient,
    types::{DeleteMessageBatchRequestEntry, MessageSystemAttributeName},
};
use chrono::{DateTime, TimeZone, Utc};
use futures::{FutureExt, StreamExt};
use tokio::{pin, select, time::Instant};

use super::visibility::VisibilityRenewal;
use vector_lib::{
    config::LogNamespace,
    finalizer::UnorderedFinalizer,
    internal_event::{EventsReceived, Registered},
};

use crate::{
    SourceSender,
    codecs::Decoder,
    event::{BatchNotifier, BatchStatus},
    internal_events::{
        EndpointBytesReceived, SqsMessageDeleteError, SqsMessageReceiveError, StreamClosedError,
    },
    shutdown::ShutdownSignal,
    sources::util,
};

// This is the maximum SQS supports in a single batch request
const MAX_BATCH_SIZE: i32 = 10;

type Finalizer = UnorderedFinalizer<PendingBatch>;

#[derive(Debug)]
struct PendingBatch {
    receipts: Vec<String>,
    // Dropping the batch cancels renewal, including source cancellation before
    // send_batch completes. Keep it alive until acknowledged deletion finishes.
    _renewal: Option<VisibilityRenewal>,
}

#[derive(Clone)]
pub(super) struct SqsSource {
    pub client: SqsClient,
    pub queue_url: String,
    pub decoder: Decoder,
    pub poll_secs: u32,
    pub visibility_timeout_secs: u32,
    pub delete_message: bool,
    pub auto_visibility_renewal: bool,
    pub concurrency: usize,
    pub(super) acknowledgements: bool,
    pub(super) log_namespace: LogNamespace,
}

impl SqsSource {
    pub(super) async fn run(self, out: SourceSender, shutdown: ShutdownSignal) -> Result<(), ()> {
        let mut task_handles = vec![];
        let finalizer = self.acknowledgements.then(|| {
            // Drain the publication channel as well as registered statuses when
            // renewal is enabled. Otherwise shutdown may strand pending entries.
            let (finalizer, mut ack_stream) =
                Finalizer::new((!self.auto_visibility_renewal).then(|| shutdown.clone()));
            let drain_shutdown = self.auto_visibility_renewal.then(|| shutdown.clone());
            let client = self.client.clone();
            let queue_url = self.queue_url.clone();
            crate::spawn_in_current_span(async move {
                let _drain_shutdown = drain_shutdown;
                while let Some((status, pending)) = ack_stream.next().await {
                    if status == BatchStatus::Delivered {
                        delete_messages(
                            client.clone(),
                            pending.receipts.clone(),
                            queue_url.clone(),
                        )
                        .await;
                    }
                }
            });
            Arc::new(finalizer)
        });
        let events_received = register(EventsReceived);

        for _ in 0..self.concurrency {
            let source = self.clone();
            let shutdown = shutdown.clone().fuse();
            let mut out = out.clone();
            let finalizer = finalizer.clone();
            let events_received = events_received.clone();
            task_handles.push(crate::spawn_in_current_span(async move {
                let finalizer = finalizer.as_ref();
                pin!(shutdown);
                loop {
                    select! {
                        _ = &mut shutdown => break,
                        () = source.run_once(&mut out, finalizer, events_received.clone()) => {},
                    }
                }
            }));
        }

        // Wait for all of the processes to finish.  If any one of them panics, we resume
        // that panic here to properly shutdown Vector.
        for task_handle in task_handles.drain(..) {
            if let Err(e) = task_handle.await
                && e.is_panic()
            {
                panic::resume_unwind(e.into_panic());
            }
        }
        Ok(())
    }

    #[allow(
        clippy::cast_possible_wrap,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn run_once(
        &self,
        out: &mut SourceSender,
        finalizer: Option<&Arc<Finalizer>>,
        events_received: Registered<EventsReceived>,
    ) {
        // Start conservatively before the receive request: long polling and
        // network/SDK retries must never extend AWS's maximum receipt lifetime.
        let received_at = Instant::now();
        let result = self
            .client
            .receive_message()
            .queue_url(&self.queue_url)
            .max_number_of_messages(MAX_BATCH_SIZE)
            .wait_time_seconds(self.poll_secs as i32)
            .visibility_timeout(self.visibility_timeout_secs as i32)
            .message_system_attribute_names(MessageSystemAttributeName::from("SentTimestamp"))
            // I think this should be a known attribute
            // https://github.com/awslabs/aws-sdk-rust/issues/411
            .send()
            .await;

        let receive_message_output = match result {
            Ok(output) => output,
            Err(err) => {
                emit(SqsMessageReceiveError { error: &err });
                return;
            }
        };

        if let Some(messages) = receive_message_output.messages {
            let byte_size = messages
                .iter()
                .map(|message| message.body().map_or(0, str::len))
                .sum();
            emit(EndpointBytesReceived {
                byte_size,
                protocol: "http",
                endpoint: &self.queue_url,
            });

            let mut receipts_to_ack = Vec::with_capacity(messages.len());
            let mut events = Vec::with_capacity(messages.len());

            let (batch, batch_receiver) =
                BatchNotifier::maybe_new_with_receiver(finalizer.is_some());
            for message in messages {
                if let Some(body) = message.body {
                    // a receipt handle should always exist
                    if let Some(receipt_handle) = message.receipt_handle {
                        receipts_to_ack.push(receipt_handle);
                    }
                    let timestamp = get_timestamp(message.attributes.as_ref());
                    // Error is logged by `vector_lib::codecs::Decoder`, no further handling
                    // is needed here.
                    let decoded = util::decode_message(
                        self.decoder.clone(),
                        "aws_sqs",
                        body.as_bytes(),
                        timestamp,
                        &batch,
                        self.log_namespace,
                        &events_received,
                    );
                    events.extend(decoded);
                }
            }
            drop(batch); // Drop last reference to batch acknowledgement finalizer
            let count = events.len();
            let pending = PendingBatch {
                _renewal: (self.auto_visibility_renewal && !receipts_to_ack.is_empty()).then(
                    || {
                        VisibilityRenewal::start(
                            self.client.clone(),
                            self.queue_url.clone(),
                            receipts_to_ack.clone(),
                            self.visibility_timeout_secs,
                            received_at,
                        )
                    },
                ),
                receipts: receipts_to_ack,
            };

            match out.send_batch(events).await {
                Ok(()) => {
                    if self.delete_message {
                        match batch_receiver {
                            Some(receiver) => finalizer
                                .expect("Finalizer must exist for the batch receiver to be created")
                                .add(pending, receiver),
                            None => {
                                delete_messages(
                                    self.client.clone(),
                                    pending.receipts,
                                    self.queue_url.clone(),
                                )
                                .await;
                            }
                        }
                    }
                }
                Err(_) => emit(StreamClosedError { count }),
            }
        }
    }
}

fn get_timestamp(
    attributes: Option<&HashMap<MessageSystemAttributeName, String>>,
) -> Option<DateTime<Utc>> {
    attributes.and_then(|attributes| {
        let sent_time_str = attributes.get(&MessageSystemAttributeName::SentTimestamp)?;
        Some(
            Utc.timestamp_millis_opt(i64::from_str(sent_time_str).ok()?)
                .single()
                .expect("invalid timestamp"),
        )
    })
}

async fn delete_messages(client: SqsClient, receipts: Vec<String>, queue_url: String) {
    if !receipts.is_empty() {
        let mut batch = client.delete_message_batch().queue_url(queue_url);

        for (id, receipt) in receipts.into_iter().enumerate() {
            batch = batch.entries(
                DeleteMessageBatchRequestEntry::builder()
                    .id(id.to_string())
                    .receipt_handle(receipt)
                    .build()
                    .expect("all required builder parameters specified"),
            );
        }
        if let Err(err) = batch.send().await {
            emit(SqsMessageDeleteError { error: &err });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::SecondsFormat;
    use serde_json::{Value, json};
    use vector_lib::lookup::path;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::header};

    use super::*;
    use crate::{
        aws::{RegionOrEndpoint, auth::AwsAuthentication},
        codecs::DecodingConfig,
        config::{SourceConfig, SourceContext, log_schema},
        event::{EventStatus, LogEvent},
        sources::aws_sqs::AwsSqsConfig,
    };

    #[tokio::test]
    async fn test_decode_vector_namespace() {
        let config = AwsSqsConfig {
            log_namespace: Some(true),
            ..Default::default()
        };
        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let message = "test";
        let now = Utc::now();
        let events: Vec<_> = util::decode_message(
            DecodingConfig::new(
                config.framing.clone(),
                config.decoding,
                LogNamespace::Vector,
            )
            .build()
            .unwrap(),
            "aws_sqs",
            b"test",
            Some(now),
            &None,
            LogNamespace::Vector,
            &register(EventsReceived),
        )
        .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]
                .clone()
                .as_log()
                .get(vrl::event_path!())
                .unwrap()
                .to_string_lossy(),
            message
        );
        assert_eq!(
            events[0]
                .clone()
                .as_log()
                .metadata()
                .value()
                .get(path!(AwsSqsConfig::NAME, "timestamp"))
                .unwrap()
                .to_string_lossy(),
            now.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        );
        definitions.unwrap().assert_valid_for_event(&events[0]);
    }

    #[tokio::test]
    async fn test_decode_legacy_namespace() {
        let config = AwsSqsConfig {
            log_namespace: None,
            ..Default::default()
        };
        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let message = "test";
        let now = Utc::now();
        let events: Vec<_> = util::decode_message(
            DecodingConfig::new(
                config.framing.clone(),
                config.decoding,
                LogNamespace::Legacy,
            )
            .build()
            .unwrap(),
            "aws_sqs",
            b"test",
            Some(now),
            &None,
            LogNamespace::Legacy,
            &register(EventsReceived),
        )
        .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]
                .clone()
                .as_log()
                .get(log_schema().message_key_target_path().unwrap())
                .unwrap()
                .to_string_lossy(),
            message
        );
        assert_eq!(
            events[0]
                .clone()
                .as_log()
                .get_timestamp()
                .unwrap()
                .to_string_lossy(),
            now.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        );
        definitions.unwrap().assert_valid_for_event(&events[0]);
    }

    async fn queue(renewal_response: Value) -> MockServer {
        crate::test_util::trace_init();
        let server = MockServer::start().await;
        let receive = || header("x-amz-target", "AmazonSQS.ReceiveMessage");
        Mock::given(receive())
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"Messages": [
                    {"MessageId": "one", "ReceiptHandle": "receipt-one", "Body": "one"},
                    {"MessageId": "two", "ReceiptHandle": "receipt-two", "Body": "two"}
                ]})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(receive())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({}))
                    .set_delay(Duration::from_millis(50)),
            )
            .mount(&server)
            .await;
        Mock::given(header(
            "x-amz-target",
            "AmazonSQS.ChangeMessageVisibilityBatch",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(renewal_response))
        .mount(&server)
        .await;
        Mock::given(header("x-amz-target", "AmazonSQS.DeleteMessageBatch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"Successful": [
                    {"Id": "0"}, {"Id": "1"}
                ]})),
            )
            .mount(&server)
            .await;
        server
    }

    fn renewal_config(server: &MockServer) -> AwsSqsConfig {
        AwsSqsConfig {
            region: RegionOrEndpoint::with_both("us-east-1", server.uri().as_str()),
            auth: AwsAuthentication::AccessKey {
                access_key_id: "test".to_owned().into(),
                secret_access_key: "test".to_owned().into(),
                session_token: None,
                assume_role: None,
                external_id: None,
                region: None,
                session_name: None,
            },
            queue_url: format!("{}/queue", server.uri()),
            auto_visibility_renewal: true,
            visibility_timeout_secs: 1,
            client_concurrency: std::num::NonZeroUsize::new(1),
            ..Default::default()
        }
    }

    async fn calls(server: &MockServer, operation: &str) -> Vec<Request> {
        let target = format!("AmazonSQS.{operation}");
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| {
                request
                    .headers
                    .get("x-amz-target")
                    .is_some_and(|value| value == target.as_str())
            })
            .collect()
    }

    async fn wait_for_calls(server: &MockServer, operation: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while calls(server, operation).await.len() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn renewal_covers_blocked_source_send_and_stops_on_cancellation() {
        let server = queue(json!({"Successful": [{"Id": "0"}, {"Id": "1"}]})).await;
        let (mut out, _receiver) = SourceSender::new_test_sender_with_options(1, None);
        out.send_event(LogEvent::from("fill source buffer"))
            .await
            .unwrap();
        let (stop, shutdown, done) = ShutdownSignal::new_wired();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        cx.acknowledgements = true;
        let task = tokio::spawn(renewal_config(&server).build(cx).await.unwrap());
        wait_for_calls(&server, "ChangeMessageVisibilityBatch", 3).await;
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap();
        task.await.unwrap().unwrap();
        // Allow an already-sent HTTP request to arrive before measuring quiescence.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stopped_count = calls(&server, "ChangeMessageVisibilityBatch").await.len();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            calls(&server, "ChangeMessageVisibilityBatch").await.len(),
            stopped_count
        );
        assert_eq!(calls(&server, "ReceiveMessage").await.len(), 1);
        assert!(calls(&server, "DeleteMessageBatch").await.is_empty());
    }

    #[rstest::rstest]
    #[case::delivered(EventStatus::Delivered, false)]
    #[case::rejected(EventStatus::Rejected, false)]
    #[case::errored(EventStatus::Errored, false)]
    #[case::partial_renewal_failure(EventStatus::Delivered, true)]
    #[tokio::test]
    async fn renewal_preserves_pending_acknowledgements_through_shutdown(
        #[case] status: EventStatus,
        #[case] renewal_fails: bool,
    ) {
        let response = if renewal_fails {
            json!({"Successful": [{"Id": "0"}], "Failed": [{
                "Id": "1", "Code": "RequestThrottled", "SenderFault": false
            }]})
        } else {
            json!({"Successful": [{"Id": "0"}, {"Id": "1"}]})
        };
        let server = queue(response).await;
        let (out, mut receiver) = SourceSender::new_test();
        let (stop, shutdown, mut done) = ShutdownSignal::new_wired();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        cx.acknowledgements = true;
        let task = tokio::spawn(renewal_config(&server).build(cx).await.unwrap());
        let first = tokio::time::timeout(Duration::from_secs(5), receiver.next())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), receiver.next())
            .await
            .unwrap()
            .unwrap();
        // Finish one event, but retain the other as a slow/retrying downstream sink would.
        first.metadata().update_status(EventStatus::Delivered);
        drop(first);
        stop.cancel();
        // Outlive the original one-second visibility window while shutdown is pending.
        tokio::time::sleep(Duration::from_secs(2)).await;
        wait_for_calls(&server, "ChangeMessageVisibilityBatch", 3).await;
        assert!(futures::poll!(&mut done).is_pending());
        assert!(calls(&server, "DeleteMessageBatch").await.is_empty());
        let renewed: Value =
            serde_json::from_slice(&calls(&server, "ChangeMessageVisibilityBatch").await[0].body)
                .unwrap();
        assert_eq!(
            renewed["Entries"],
            json!([
                {"Id": "0", "ReceiptHandle": "receipt-one", "VisibilityTimeout": 1},
                {"Id": "1", "ReceiptHandle": "receipt-two", "VisibilityTimeout": 1}
            ])
        );
        second.metadata().update_status(status);
        drop(second);
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap();
        task.await.unwrap().unwrap();
        let deleted = calls(&server, "DeleteMessageBatch").await;
        assert_eq!(deleted.len(), usize::from(status == EventStatus::Delivered));
        if let Some(request) = deleted.first() {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body["Entries"],
                json!([
                    {"Id": "0", "ReceiptHandle": "receipt-one"},
                    {"Id": "1", "ReceiptHandle": "receipt-two"}
                ])
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stopped_count = calls(&server, "ChangeMessageVisibilityBatch").await.len();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            calls(&server, "ChangeMessageVisibilityBatch").await.len(),
            stopped_count
        );
    }

    #[rstest::rstest]
    #[case::request_failure(false)]
    #[case::partial_batch_failure(true)]
    #[tokio::test]
    async fn retries_transient_renewal_failures_before_visibility_expires(
        #[case] partial_failure: bool,
    ) {
        let server = queue(json!({"Successful": [{"Id": "0"}, {"Id": "1"}]})).await;
        let failure = if partial_failure {
            ResponseTemplate::new(200).set_body_json(json!({
                "Successful": [{"Id": "0"}],
                "Failed": [{"Id": "1", "Code": "RequestThrottled", "SenderFault": false}]
            }))
        } else {
            ResponseTemplate::new(503).set_body_json(json!({
                "__type": "ServiceUnavailable", "message": "Retry this request"
            }))
        };
        Mock::given(header(
            "x-amz-target",
            "AmazonSQS.ChangeMessageVisibilityBatch",
        ))
        .respond_with(failure)
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
        let (out, mut receiver) = SourceSender::new_test();
        let (stop, shutdown, done) = ShutdownSignal::new_wired();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        cx.acknowledgements = true;
        let mut config = renewal_config(&server);
        config.visibility_timeout_secs = 4;
        let task = tokio::spawn(config.build(cx).await.unwrap());
        let mut events = Vec::new();
        for _ in 0..2 {
            events.push(
                tokio::time::timeout(Duration::from_secs(5), receiver.next())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        stop.cancel();
        wait_for_calls(&server, "ChangeMessageVisibilityBatch", 1).await;
        // The normal two-second cadence would let the original lease expire.
        // Both HTTP errors and failed entries must take the faster retry path.
        tokio::time::timeout(
            Duration::from_millis(1500),
            wait_for_calls(&server, "ChangeMessageVisibilityBatch", 2),
        )
        .await
        .unwrap();
        assert!(calls(&server, "DeleteMessageBatch").await.is_empty());
        let requests = calls(&server, "ChangeMessageVisibilityBatch").await;
        assert_eq!(requests[0].body, requests[1].body);
        for event in events {
            event.metadata().update_status(EventStatus::Delivered);
        }
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(calls(&server, "DeleteMessageBatch").await.len(), 1);
    }

    #[tokio::test]
    async fn short_window_retries_preserve_successful_entries_in_partial_batches() {
        let server = queue(json!({})).await;
        let (attempts, mut observed) = tokio::sync::mpsc::unbounded_channel();
        Mock::given(header(
            "x-amz-target",
            "AmazonSQS.ChangeMessageVisibilityBatch",
        ))
        .respond_with(move |_: &Request| {
            attempts.send(tokio::time::Instant::now()).unwrap();
            // Receipt 0 is extended when SQS processes the request, before the
            // response arrives. Receipt 1 keeps the batch-wide deadline stale.
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "Successful": [{"Id": "0"}],
                    "Failed": [{"Id": "1", "Code": "RequestThrottled", "SenderFault": false}]
                }))
                .set_delay(Duration::from_millis(50))
        })
        .with_priority(1)
        .mount(&server)
        .await;
        let (out, mut receiver) = SourceSender::new_test();
        let (stop, shutdown, done) = ShutdownSignal::new_wired();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        cx.acknowledgements = true;
        let task = tokio::spawn(renewal_config(&server).build(cx).await.unwrap());
        let mut events = Vec::new();
        for _ in 0..2 {
            events.push(
                tokio::time::timeout(Duration::from_secs(5), receiver.next())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        stop.cancel();
        let requests = tokio::time::timeout(Duration::from_secs(5), async {
            let first = observed.recv().await.unwrap();
            let mut requests = vec![first];
            loop {
                let at = observed.recv().await.unwrap();
                requests.push(at);
                // Continue well past the original one-second batch deadline.
                if at - first >= Duration::from_secs(2) {
                    break requests;
                }
            }
        })
        .await
        .unwrap();
        assert!(calls(&server, "DeleteMessageBatch").await.is_empty());
        for event in events {
            event.metadata().update_status(EventStatus::Delivered);
        }
        tokio::time::timeout(Duration::from_secs(2), done)
            .await
            .unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(calls(&server, "DeleteMessageBatch").await.len(), 1);
        for pair in requests.windows(2) {
            assert!(
                pair[1] - pair[0] < Duration::from_secs(1),
                "the successfully renewed receipt expired between attempts: {:?}",
                pair[1] - pair[0]
            );
        }
    }

    #[test]
    fn test_get_timestamp() {
        let attributes = HashMap::from([(
            MessageSystemAttributeName::SentTimestamp,
            "1636408546018".to_string(),
        )]);

        assert_eq!(
            get_timestamp(Some(&attributes)),
            Some(
                Utc.timestamp_millis_opt(1_636_408_546_018)
                    .single()
                    .expect("invalid timestamp")
            )
        );
    }
}
