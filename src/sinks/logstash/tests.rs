//! Unit tests for the `logstash` sink.

use std::fmt::Display;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use vector_lib::event::{BatchNotifier, BatchStatus, LogEvent, Value};
use vrl::event_path;

use super::config::LogstashConfig;
use crate::{
    config::{SinkContext, ValidatedSink},
    sinks::VectorSink,
    test_util::{
        components::{
            COMPONENT_ERROR_TAGS, HTTP_SINK_TAGS, run_and_assert_sink_compliance,
            run_and_assert_sink_error,
        },
        random_lines_with_stream,
    },
};

/// Reads an uncompressed window and returns its sequence numbers.
pub(super) async fn read_window(stream: &mut TcpStream) -> Vec<u32> {
    read_frames(stream)
        .await
        .into_iter()
        .map(|(seq, _)| seq)
        .collect()
}

/// Reads an uncompressed window and returns its frames' sequence numbers and payloads.
async fn read_frames(stream: &mut TcpStream) -> Vec<(u32, Vec<u8>)> {
    let mut header = [0; 6];
    stream.read_exact(&mut header).await.unwrap();
    assert_eq!(&header[..2], b"2W");
    let count = u32::from_be_bytes(header[2..].try_into().unwrap());

    let mut frames = Vec::new();
    for _ in 0..count {
        let mut frame = [0; 10];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame[..2], b"2J");
        let seq = u32::from_be_bytes(frame[2..6].try_into().unwrap());
        let len = u32::from_be_bytes(frame[6..].try_into().unwrap());
        let mut payload = vec![0; len as usize];
        stream.read_exact(&mut payload).await.unwrap();
        frames.push((seq, payload));
    }
    frames
}

pub(super) async fn ack(stream: &mut TcpStream, seq: u32) {
    let mut frame = b"2A".to_vec();
    frame.extend(seq.to_be_bytes());
    stream.write_all(&frame).await.unwrap();
}

pub(super) async fn build_sink(endpoint: impl Display, extra_config: &str) -> VectorSink {
    let config: LogstashConfig = serde_yaml::from_str(&format!(
        "routing:\n  endpoints: [\"{endpoint}\"]\n{extra_config}"
    ))
    .unwrap();
    let validated = config.validate().unwrap();
    let (sink, _healthcheck) = ValidatedSink::build(&config, &validated, SinkContext::default())
        .await
        .unwrap();
    sink
}

#[tokio::test]
async fn component_spec_compliance() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink = build_sink(listener.local_addr().unwrap(), "compression: none").await;
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let seqs = read_window(&mut stream).await;
        ack(&mut stream, *seqs.last().unwrap()).await;
        seqs.len()
    });

    let (batch, mut batch_status) = BatchNotifier::new_with_receiver();
    let (_lines, events) = random_lines_with_stream(8, 10, Some(batch));
    run_and_assert_sink_compliance(sink, events, &HTTP_SINK_TAGS).await;

    assert_eq!(receiver.await.unwrap(), 10);
    assert_eq!(batch_status.try_recv(), Ok(BatchStatus::Delivered));
}

#[tokio::test]
async fn component_spec_compliance_on_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink = build_sink(
        listener.local_addr().unwrap(),
        "compression: none\nrequest:\n  retry_attempts: 0",
    )
    .await;
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        drop(stream);
    });

    let (batch, mut batch_status) = BatchNotifier::new_with_receiver();
    let (_lines, events) = random_lines_with_stream(8, 10, Some(batch));
    run_and_assert_sink_error(sink, events, &COMPONENT_ERROR_TAGS).await;

    assert_eq!(batch_status.try_recv(), Ok(BatchStatus::Rejected));
}

#[tokio::test]
async fn encodes_events_as_json_without_added_fields() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink = build_sink(
        listener.local_addr().unwrap(),
        "compression: none\nencoding:\n  except_fields: [secret]",
    )
    .await;
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let frames = read_frames(&mut stream).await;
        ack(&mut stream, 1).await;
        frames
    });

    let mut log = LogEvent::default();
    log.insert(event_path!("message"), "hello");
    log.insert(event_path!("fields", "index"), 1);
    log.insert(event_path!("secret"), "hidden");
    sink.run_events([log.into()]).await.unwrap();

    let frames = receiver.await.unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0, 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&frames[0].1).unwrap(),
        serde_json::json!({ "message": "hello", "fields": { "index": 1 } })
    );
}

#[tokio::test]
async fn rejects_non_object_events() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink = build_sink(listener.local_addr().unwrap(), "compression: none").await;
    let receiver = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let frames = read_frames(&mut stream).await;
        ack(&mut stream, 1).await;
        frames
    });

    let (rejected_batch, mut rejected_status) = BatchNotifier::new_with_receiver();
    let (delivered_batch, mut delivered_status) = BatchNotifier::new_with_receiver();
    let scalar = LogEvent::from(Value::from("hello")).with_batch_notifier(&rejected_batch);
    let mut object = LogEvent::default().with_batch_notifier(&delivered_batch);
    object.insert(event_path!("message"), "hello");
    drop((rejected_batch, delivered_batch));
    sink.run_events([scalar.into(), object.into()])
        .await
        .unwrap();

    let frames = receiver.await.unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&frames[0].1).unwrap(),
        serde_json::json!({ "message": "hello" })
    );
    assert_eq!(rejected_status.try_recv(), Ok(BatchStatus::Rejected));
    assert_eq!(delivered_status.try_recv(), Ok(BatchStatus::Delivered));
}

#[cfg(feature = "sources-logstash")]
mod round_trip {
    use vector_lib::event::{Event, EventStatus};

    use super::*;
    use crate::{
        SourceSender,
        config::{SourceConfig, SourceContext},
        sources::logstash::LogstashConfig as LogstashSourceConfig,
        test_util::{addr::next_addr, collect_n, wait_for_tcp},
        tls::{TEST_PEM_CA_PATH, TEST_PEM_CRT_PATH, TEST_PEM_KEY_PATH},
    };

    const EVENTS: usize = 10;

    fn event(index: usize, batch: &BatchNotifier) -> Event {
        let mut log = LogEvent::default();
        log.insert(event_path!("message"), format!("line {index}"));
        log.insert(event_path!("fields", "index"), index);
        log.insert(event_path!("secret"), "hidden");
        log.with_batch_notifier(batch).into()
    }

    /// Sends events through the sink into a `logstash` source and checks they arrive unchanged
    /// apart from the fields the sink's `encoding` removes.
    async fn round_trip(sink_config: &str, source_config: &str) {
        let (_guard, addr) = next_addr();
        let source: LogstashSourceConfig = serde_yaml::from_str(&format!(
            "address: \"{addr}\"\nacknowledgements: true\n{source_config}"
        ))
        .unwrap();
        let (tx, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let source = source
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);
        wait_for_tcp(addr).await;

        let sink = build_sink(
            addr,
            &format!("encoding:\n  except_fields: [secret]\n{sink_config}"),
        )
        .await;
        let (batch, mut batch_status) = BatchNotifier::new_with_receiver();
        let events = (0..EVENTS).map(|i| event(i, &batch)).collect::<Vec<_>>();
        drop(batch);
        let sent = tokio::spawn(sink.run_events(events));

        let received = collect_n(rx, EVENTS).await;
        sent.await.unwrap().unwrap();

        for (index, event) in received.iter().enumerate() {
            let log = event.as_log();
            assert_eq!(
                log.get(event_path!("message")),
                Some(&Value::from(format!("line {index}")))
            );
            assert_eq!(
                log.get(event_path!("fields", "index")),
                Some(&Value::from(index))
            );
            assert_eq!(log.get(event_path!("secret")), None);
        }
        assert_eq!(batch_status.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[tokio::test]
    async fn round_trip_zlib() {
        round_trip("", "").await;
    }

    #[tokio::test]
    async fn round_trip_uncompressed() {
        round_trip("compression: none", "").await;
    }

    #[tokio::test]
    async fn round_trip_tls() {
        round_trip(
            &format!(
                "tls:\n  enabled: true\n  ca_file: {TEST_PEM_CA_PATH}\n  verify_hostname: false"
            ),
            &format!(
                "tls:\n  enabled: true\n  crt_file: {TEST_PEM_CRT_PATH}\n  key_file: {TEST_PEM_KEY_PATH}"
            ),
        )
        .await;
    }
}
