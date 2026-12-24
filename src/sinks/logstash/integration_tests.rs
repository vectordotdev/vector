//! Integration tests against Logstash Beats inputs.

use std::time::Duration;

use futures::stream;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    time::timeout,
};
use vector_lib::event::{BatchNotifier, BatchStatus, Event, LogEvent};
use vrl::event_path;

use super::tests::build_sink;
use crate::test_util::{
    components::{HTTP_SINK_TAGS, run_and_assert_sink_compliance},
    random_string,
};

const EVENTS: usize = 10;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set."))
}

/// Reads the events Logstash forwards to `listener` as JSON lines, keeping those from `run_id`.
async fn read_events(listener: TcpListener, run_id: &str) -> Vec<serde_json::Value> {
    let (stream, _) = listener.accept().await.unwrap();
    let mut lines = BufReader::new(stream).lines();
    let mut events = Vec::new();
    while events.len() < EVENTS {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("Logstash closed the connection");
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        if event["message"]
            .as_str()
            .is_some_and(|message| message.starts_with(run_id))
        {
            events.push(event);
        }
    }
    // Logstash pipeline workers may reorder events.
    events.sort_by_key(|event| event["fields"]["index"].as_u64());
    events
}

async fn delivers(endpoint: &str, output_address: &str, sink_config: &str) {
    let output = TcpListener::bind(env(output_address)).await.unwrap();
    let sink = build_sink(env(endpoint), sink_config).await;

    let run_id = random_string(10);
    let (batch, mut batch_status) = BatchNotifier::new_with_receiver();
    let events = (0..EVENTS)
        .map(|index| {
            let mut log = LogEvent::default();
            log.insert(event_path!("message"), format!("{run_id} {index}"));
            log.insert(event_path!("fields", "index"), index);
            Event::from(log.with_batch_notifier(&batch))
        })
        .collect::<Vec<_>>();
    drop(batch);

    // Logstash may still be starting; the sink retries until it accepts the window.
    timeout(
        Duration::from_mins(3),
        run_and_assert_sink_compliance(sink, stream::iter(events), &HTTP_SINK_TAGS),
    )
    .await
    .expect("Logstash did not acknowledge the events.");
    assert_eq!(batch_status.try_recv(), Ok(BatchStatus::Delivered));

    let received = timeout(Duration::from_mins(1), read_events(output, &run_id))
        .await
        .expect("Logstash did not forward the events.");
    for (index, event) in received.iter().enumerate() {
        assert_eq!(event["message"], format!("{run_id} {index}"));
        assert_eq!(event["fields"]["index"], index);
        assert!(event["@timestamp"].is_string());
    }
}

#[tokio::test]
async fn delivers_to_beats_input() {
    delivers("LOGSTASH_BEATS_ADDRESS", "LOGSTASH_OUTPUT_ADDRESS", "").await;
}

#[tokio::test]
async fn delivers_to_beats_input_over_tls_uncompressed() {
    delivers(
        "LOGSTASH_BEATS_TLS_ADDRESS",
        "LOGSTASH_TLS_OUTPUT_ADDRESS",
        "compression: none
tls:
  enabled: true
  ca_file: tests/integration/shared/data/host.docker.internal.crt
  verify_hostname: false",
    )
    .await;
}
