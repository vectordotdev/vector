//! Unit tests for the `http` sink.

use std::{
    collections::BTreeMap,
    future::ready,
    sync::{Arc, atomic},
};

use bytes::{Buf, Bytes};
use futures::stream;
use headers::{Authorization, HeaderMapExt};
use http::{Method, Response, StatusCode};
use http_body_util::Full;
use serde::{Deserialize, de};
use vector_common::decompression::CappedDecoder;
use vector_lib::{
    codecs::{
        JsonSerializerConfig, NativeJsonDeserializerConfig, NewlineDelimitedEncoderConfig,
        TextSerializerConfig, decoding::format::Deserializer as _, encoding::FramingConfig,
    },
    event::{BatchNotifier, BatchStatus, Event, LogEvent, MetricValue, Value},
    finalization::AddBatchNotifier,
    metrics::Controller,
    serde::AsciiChar,
    stream::batcher::BatchConfig as _,
};

use vrl::event_path;

use super::{
    batch::{HttpBatch, HttpBatchConfig, HttpBatchItem},
    config::{HttpSinkConfig, validate_headers, validate_payload_wrapper},
    encoder::HttpEncoder,
};
use crate::{
    assert_downcast_matches,
    codecs::EncodingConfigWithFraming,
    config::ProxyConfig,
    log_event,
    sinks::{
        prelude::*,
        util::{
            encoding::Encoder as _,
            http::HeaderValidationError,
            test::{
                build_test_server, build_test_server_generic, build_test_server_status,
                get_received_gzip,
            },
        },
    },
    test_util::{
        addr::next_addr,
        components::{
            self, COMPONENT_ERROR_TAGS, HTTP_SINK_TAGS, init_test, run_and_assert_sink_compliance,
            run_and_assert_sink_error_with_events,
        },
        create_events_batch_with_fn,
        http::spawn_authenticated_http_proxy,
        random_lines_with_stream,
    },
};

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<HttpSinkConfig>();
}

fn default_cfg(encoding: EncodingConfigWithFraming) -> HttpSinkConfig {
    HttpSinkConfig {
        uri: crate::template::UriTemplate::default(),
        method: super::config::HttpMethod::default(),
        auth: Option::default(),
        compression: Compression::default(),
        encoding,
        payload_prefix: String::default(),
        payload_suffix: String::default(),
        batch: BatchConfig::default(),
        request: crate::sinks::util::http::RequestConfig::default(),
        tls: Option::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        retry_strategy: crate::sinks::util::http::RetryStrategy::default(),
        confinement: crate::template::ConfinementConfig::default(),
    }
}

#[test]
fn http_encode_event_text() {
    let event = Event::Log(LogEvent::from("hello world"));

    let cfg = default_cfg((None::<FramingConfig>, TextSerializerConfig::default()).into());
    let encoder = cfg.build_encoder().unwrap();
    let transformer = cfg.encoding.transformer();

    let encoder = HttpEncoder::new(encoder, transformer, String::new(), String::new());

    let mut output_buffer = vec![];
    let (encoded_size, _byte_size) = encoder
        .encode_input(HttpBatch::from_events([event]), &mut output_buffer)
        .unwrap();

    assert_eq!(output_buffer, Vec::from("hello world\n"));
    assert_eq!(output_buffer.len(), encoded_size);
}

#[test]
fn http_encode_event_ndjson() {
    #[derive(Deserialize, Debug)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)] // deserialize all fields
    struct ExpectedEvent {
        message: String,
        timestamp: chrono::DateTime<chrono::Utc>,
    }

    let event = Event::Log(LogEvent::from("hello world"));

    let cfg = default_cfg(
        (
            Some(NewlineDelimitedEncoderConfig::new()),
            JsonSerializerConfig::default(),
        )
            .into(),
    );
    let encoder = cfg.build_encoder().unwrap();
    let transformer = cfg.encoding.transformer();

    let encoder = HttpEncoder::new(encoder, transformer, String::new(), String::new());

    let mut output_buffer = vec![];
    encoder
        .encode_input(HttpBatch::from_events([event]), &mut output_buffer)
        .unwrap();

    let output = serde_json::from_slice::<ExpectedEvent>(&output_buffer[..]).unwrap();

    assert_eq!(output.message, "hello world".to_string());
}

#[test]
fn http_native_json_batch_sizing_does_not_report_dropped_events() {
    init_test();
    let controller = Controller::get().unwrap();
    controller.reset();

    let config = indoc::indoc! {r#"
        uri: "http://127.0.0.1:8080"
        encoding:
          codec: native_json
          except_fields: [bad]
        framing:
          method: newline_delimited
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();
    let encoder = config.build_encoder().unwrap();
    let expected = Event::Log(LogEvent::from("keep this event"));
    let mut event = expected.clone();
    let too_deep = (0..41).fold(Value::from("leaf"), |value, _| Value::Array(vec![value]));
    event.as_mut_log().insert(event_path!("bad"), too_deep);

    let filtered_encoder = HttpEncoder::new(
        encoder.clone(),
        config.encoding.transformer(),
        String::new(),
        String::new(),
    );
    let (_, (size, frame)) = http_batch_config(&filtered_encoder).item_fits_in_batch(&event);
    assert_eq!(size, event.size_of());
    assert!(frame.is_none());
    let mut output = Vec::new();
    filtered_encoder
        .encode_input(
            prepare_http_batch(&filtered_encoder, vec![event.clone()]),
            &mut output,
        )
        .expect("excluding the deeply nested field should allow encoding");
    let decoded = NativeJsonDeserializerConfig::default()
        .build()
        .parse(output.into(), crate::config::LogNamespace::Legacy)
        .unwrap();
    assert_eq!(decoded.as_slice(), &[expected]);

    let metrics = controller.capture_metrics();
    for name in ["component_errors_total", "component_discarded_events_total"] {
        assert!(
            !metrics.iter().any(|metric| metric.name() == name),
            "batch sizing must not report {name} for an event that encodes after filtering"
        );
    }

    let unfiltered_encoder = HttpEncoder::new(
        encoder,
        Transformer::default(),
        String::new(),
        String::new(),
    );
    assert!(
        unfiltered_encoder
            .encode_input(HttpBatch::from_events([event]), &mut Vec::new())
            .is_err()
    );
    let metrics = controller.capture_metrics();
    for name in ["component_errors_total", "component_discarded_events_total"] {
        let metric = metrics.iter().find(|metric| metric.name() == name).unwrap();
        assert_eq!(metric.value(), &MetricValue::Counter { value: 1.0 });
    }
}

fn http_batch_config(encoder: &HttpEncoder) -> HttpBatchConfig {
    HttpBatchConfig::new(
        BatcherSettings {
            timeout: std::time::Duration::from_secs(1),
            size_limit: usize::MAX,
            item_limit: usize::MAX,
        },
        encoder.encoder.clone(),
        encoder.can_cache_encoding(),
    )
}

fn prepare_http_batch(encoder: &HttpEncoder, events: Vec<Event>) -> HttpBatch {
    let mut batch = http_batch_config(encoder);
    for event in events {
        let (fits, metadata) = batch.item_fits_in_batch(&event);
        assert!(fits);
        batch.push(event, metadata);
    }
    batch.take_batch()
}

#[test]
fn native_json_transformers_preserve_bytes_and_telemetry() {
    for options in [
        "except_fields: [message]",
        "only_fields: [message]",
        "timestamp_format: unix",
    ] {
        let config: HttpSinkConfig = serde_yaml::from_str(&format!(
            "uri: http://127.0.0.1:8080\nencoding:\n  codec: native_json\n  {options}\nframing:\n  method: newline_delimited\n"
        )).unwrap();
        let encoder = HttpEncoder::new(
            config.build_encoder().unwrap(),
            config.encoding.transformer(),
            String::new(),
            String::new(),
        );
        assert!(!encoder.can_cache_encoding());
        let event = Event::Log(LogEvent::from("hello"));
        let batch = prepare_http_batch(&encoder, vec![event.clone()]);
        assert!(
            batch
                .items
                .iter()
                .all(|item| matches!(item, HttpBatchItem::Event(_))),
            "a configured transformation must keep events for request-time encoding"
        );
        let mut expected = Vec::new();
        let (_, expected_size) = encoder
            .encode_input(HttpBatch::from_events([event]), &mut expected)
            .unwrap();
        let mut actual = Vec::new();
        let (_, actual_size) = encoder.encode_input(batch, &mut actual).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(actual_size.size(), expected_size.size());
    }
}

#[tokio::test]
async fn native_json_retained_frames_preserve_request_metadata_and_finalizers() {
    let config: HttpSinkConfig =
        serde_yaml::from_str("uri: http://127.0.0.1:8080\nencoding:\n  codec: native_json\n")
            .unwrap();
    let encoder = HttpEncoder::new(
        config.build_encoder().unwrap(),
        config.encoding.transformer(),
        String::new(),
        String::new(),
    );
    assert!(encoder.can_cache_encoding());
    let (notifier, status) = BatchNotifier::new_with_receiver();
    let mut log = LogEvent::from("hello");
    for index in 0..16 {
        log.insert(vrl::event_path!(format!("field{index}").as_str()), index);
    }
    let events = vec![
        Event::Log(log.with_batch_notifier(&notifier)),
        // Expands well past its own allocation once base64 encoded.
        Event::Log(
            LogEvent::from(Value::Bytes(vec![0xff; 8192].into())).with_batch_notifier(&notifier),
        ),
    ];
    drop(notifier);
    // The control batch must hold the same events, because identifiers and timestamps
    // are part of the payload.
    let control_events = events.clone();
    let builder = super::request_builder::HttpRequestBuilder {
        encoder: encoder.clone(),
        compression: Compression::None,
    };
    let split = |batch: HttpBatch| {
        builder.split_input((
            super::sink::PartitionKey {
                uri: "http://127.0.0.1:8080".into(),
                headers: BTreeMap::default(),
            },
            batch,
        ))
    };

    let original_size = events[0].size_of() + events[1].size_of();
    let json_size =
        events[0].estimated_json_encoded_size_of() + events[1].estimated_json_encoded_size_of();
    let batch = prepare_http_batch(&encoder, events);
    assert!(
        batch
            .items
            .iter()
            .all(|item| matches!(item, HttpBatchItem::Encoded(_))),
        "both events should be retained as frames"
    );
    let parts = split(batch);
    assert_eq!(parts.finalizers.len(), 2);
    let payload = builder.encode_events(parts.events).unwrap();
    let retained = parts.request_metadata_builder.build(&payload);
    assert_eq!(retained.event_count(), 2);
    assert_eq!(retained.events_byte_size(), original_size);
    assert_eq!(
        retained.events_estimated_json_encoded_byte_size().size(),
        Some(CountByteSize(2, json_size))
    );
    assert_eq!(retained.request_wire_size(), payload.payload.len());
    let retained_payload = payload.payload.clone();
    let retained_json = retained.events_estimated_json_encoded_byte_size().size();
    let (retained_count, retained_bytes, retained_wire_size) = (
        retained.event_count(),
        retained.events_byte_size(),
        retained.request_wire_size(),
    );
    let mut request = builder.build_request(parts.metadata, parts.finalizers, retained, payload);
    let finalizers = request.take_finalizers();
    finalizers.update_status(EventStatus::Delivered);
    drop(finalizers);

    // Encoding the same events at request time must produce the same bytes and telemetry.
    let parts = split(HttpBatch::from_events(control_events));
    assert_eq!(parts.finalizers.len(), 2);
    let control_payload = builder.encode_events(parts.events).unwrap();
    let control = parts.request_metadata_builder.build(&control_payload);
    assert_eq!(control_payload.payload, retained_payload);
    assert_eq!(control.event_count(), retained_count);
    assert_eq!(control.events_byte_size(), retained_bytes);
    assert_eq!(
        control.events_estimated_json_encoded_byte_size().size(),
        retained_json
    );
    assert_eq!(control.request_wire_size(), retained_wire_size);
    let mut request =
        builder.build_request(parts.metadata, parts.finalizers, control, control_payload);
    let finalizers = request.take_finalizers();
    finalizers.update_status(EventStatus::Delivered);
    drop(finalizers);
    assert_eq!(status.await, BatchStatus::Delivered);
}

#[tokio::test]
async fn native_json_retained_frames_preserve_routing_compression_and_retry() {
    init_test();
    let (_guard, address) = next_addr();
    let attempts = Arc::new(atomic::AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let (rx, trigger, server) = build_test_server_generic(address, move || {
        let status = if count.fetch_add(1, atomic::Ordering::Relaxed) == 0 {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::OK
        };
        Response::builder()
            .status(status)
            .body(Full::default())
            .unwrap()
    });
    tokio::spawn(server);
    let config: HttpSinkConfig = serde_yaml::from_str(&format!(
        r#"
        uri: "http://{address}/{{{{tenant}}}}"
        compression: gzip
        encoding:
          codec: native_json
        framing:
          method: newline_delimited
        batch:
          max_events: 2
        request:
          retry_initial_backoff_secs: 1
          retry_max_duration_secs: 1
          headers:
            X-Tenant: "tenant-{{{{tenant}}}}"
    "#
    ))
    .unwrap();
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();
    let (notifier, receiver) = BatchNotifier::new_with_receiver();
    let events: Vec<_> = ["a", "b", "a", "b"]
        .into_iter()
        .map(|tenant| {
            let mut log = LogEvent::from("payload");
            log.insert(event_path!("tenant"), tenant);
            for index in 0..16 {
                log.insert(vrl::event_path!(format!("field{index}").as_str()), index);
            }
            Event::Log(log.with_batch_notifier(&notifier))
        })
        .collect();
    let serializer = vector_lib::codecs::NativeJsonSerializerConfig.build();
    let expected: Vec<_> = events
        .iter()
        .map(|event| serializer.to_json_value(event.clone()).unwrap())
        .collect();
    drop(notifier);
    sink.run_events(events).await.unwrap();
    assert_eq!(receiver.await, BatchStatus::Delivered);
    drop(trigger);
    let requests = rx.collect::<Vec<_>>().await;
    assert_eq!(
        requests.len(),
        2,
        "two successfully delivered partitioned batches"
    );
    assert_eq!(attempts.load(atomic::Ordering::Relaxed), 3);
    let decoder = NativeJsonDeserializerConfig::default().build();
    let mut delivered = Vec::new();
    for (parts, body) in requests {
        let bytes =
            std::io::read_to_string(CappedDecoder::gzip(body.reader()).into_reader()).unwrap();
        for line in bytes.lines() {
            let events = decoder
                .parse(
                    Bytes::copy_from_slice(line.as_bytes()),
                    crate::config::LogNamespace::Legacy,
                )
                .unwrap();
            for event in events {
                let tenant = event
                    .as_log()
                    .get(event_path!("tenant"))
                    .unwrap()
                    .to_string_lossy();
                assert_eq!(parts.uri.path(), format!("/{tenant}"));
                assert_eq!(
                    parts.headers.get("X-Tenant").unwrap(),
                    format!("tenant-{tenant}").as_str()
                );
                delivered.push(serializer.to_json_value(event).unwrap());
            }
        }
    }
    assert_eq!(delivered.len(), expected.len());
    for event in expected {
        let index = delivered
            .iter()
            .position(|actual| actual == &event)
            .expect("expected event should be delivered exactly once");
        drop(delivered.swap_remove(index));
    }
}

#[tokio::test]
async fn native_json_encoding_failure_rejects_the_whole_batch() {
    init_test();
    let (_guard, address) = next_addr();
    let (rx, trigger, server) = build_test_server(address);
    tokio::spawn(server);
    let config: HttpSinkConfig = serde_yaml::from_str(&format!(
        r#"
        uri: "http://{address}/"
        encoding:
          codec: native_json
        framing:
          method: newline_delimited
        batch:
          max_events: 2
    "#
    ))
    .unwrap();
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();
    let make_event = |deep| {
        let (notifier, receiver) = BatchNotifier::new_with_receiver();
        let mut log = LogEvent::from("hello");
        for index in 0..16 {
            log.insert(vrl::event_path!(format!("field{index}").as_str()), index);
        }
        if deep {
            let value = (0..41).fold(Value::from("leaf"), |value, _| Value::Array(vec![value]));
            log.insert(event_path!("bad"), value);
        }
        (Event::Log(log.with_batch_notifier(&notifier)), receiver)
    };
    let (first, first_status) = make_event(false);
    let (invalid, invalid_status) = make_event(true);
    let (next, next_status) = make_event(false);
    sink.run_events([first, invalid, next]).await.unwrap();
    assert_eq!(first_status.await, BatchStatus::Rejected);
    assert_eq!(invalid_status.await, BatchStatus::Rejected);
    assert_eq!(next_status.await, BatchStatus::Delivered);
    drop(trigger);
    assert_eq!(rx.collect::<Vec<_>>().await.len(), 1);
}

#[test]
fn http_validates_normal_headers() {
    let config = indoc::indoc! {r#"
        uri: "http://$IN_ADDR/frames"
        encoding:
          codec: text
        request:
          headers:
            Auth: "token:thing_and-stuff"
            X-Custom-Nonsense: "_%_{}_-_&_._`_|_~_!_#_&_$_"
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();

    assert!(validate_headers(&config.request.headers, false).is_ok());
}

#[test]
fn http_catches_bad_header_names() {
    let config = indoc::indoc! {r#"
        uri: "http://$IN_ADDR/frames"
        encoding:
          codec: text
        request:
          headers:
            "\x01": "bad"
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();

    assert_downcast_matches!(
        validate_headers(&config.request.headers, false).unwrap_err(),
        HeaderValidationError,
        HeaderValidationError::InvalidHeaderName { .. }
    );
}

#[test]
fn http_validates_payload_prefix_and_suffix() {
    let config = indoc::indoc! {r#"
        uri: "http://$IN_ADDR/"
        encoding:
          codec: json
        payload_prefix: '{"data":'
        payload_suffix: "}"
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();
    let serializer = config.encoding.config().1;
    let framer = config.encoding.config().0.clone().unwrap_or_else(|| {
        // Message-based default for JSON is comma-delimited framing.
        FramingConfig::CharacterDelimited(vector_lib::codecs::CharacterDelimitedEncoderConfig::new(
            AsciiChar::new(','),
        ))
    });
    assert!(
        validate_payload_wrapper(
            &config.payload_prefix,
            &config.payload_suffix,
            serializer,
            &framer,
        )
        .is_ok()
    );
}

#[test]
fn http_validates_payload_prefix_and_suffix_fails_on_invalid_json() {
    let config = indoc::indoc! {r#"
        uri: "http://$IN_ADDR/"
        encoding:
          codec: json
        payload_prefix: '{"data":'
        payload_suffix: ""
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();
    let serializer = config.encoding.config().1;
    let framer = config.encoding.config().0.clone().unwrap_or_else(|| {
        // Message-based default for JSON is comma-delimited framing.
        FramingConfig::CharacterDelimited(vector_lib::codecs::CharacterDelimitedEncoderConfig::new(
            AsciiChar::new(','),
        ))
    });
    assert!(
        validate_payload_wrapper(
            &config.payload_prefix,
            &config.payload_suffix,
            serializer,
            &framer,
        )
        .is_err()
    );
}

// TODO: Fix failure on GH Actions using macos-latest image.
#[cfg(not(target_os = "macos"))]
#[tokio::test]
#[should_panic(expected = "Authorization header can not be used with defined auth options")]
async fn http_headers_auth_conflict() {
    let config = indoc::indoc! {r#"
        uri: "http://$IN_ADDR/"
        encoding:
          codec: text
        request:
          headers:
            Authorization: "Basic base64encodedstring"
        auth:
          strategy: basic
          user: user
          password: password
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();

    let cx = SinkContext::default();

    _ = config.build(cx).await.unwrap();
}

#[tokio::test]
async fn http_happy_path_post() {
    run_sink(
        indoc::indoc! {r"
        auth:
          strategy: basic
          user: waldo
          password: hunter2
        "},
        |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some(Authorization::basic("waldo", "hunter2")),
                parts.headers.typed_get()
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_happy_path_put() {
    run_sink(
        indoc::indoc! {r"
        method: put
        auth:
          strategy: basic
          user: waldo
          password: hunter2
        "},
        |parts| {
            assert_eq!(Method::PUT, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some(Authorization::basic("waldo", "hunter2")),
                parts.headers.typed_get()
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_passes_custom_headers() {
    run_sink(
        indoc::indoc! {r"
        request:
          headers:
            foo: bar
            baz: quux
        "},
        |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
            assert_eq!(
                Some("bar"),
                parts.headers.get("foo").map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("quux"),
                parts.headers.get("baz").map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_passes_template_headers() {
    run_sink_with_events(
        indoc::indoc! {r#"
        request:
          headers:
            Static-Header: static-value
            Accept: "application/vnd.api+json"
            X-Event-Level: "level-{{level}}"
            X-Event-Message: "message-{{message}}"
            X-Static-Template: constant-value
        "#},
        || {
            let mut event = Event::Log(LogEvent::from("test message"));
            event.as_mut_log().insert(event_path!("level"), "info");
            event
                .as_mut_log()
                .insert(event_path!("message"), "templated message");
            event
        },
        10,
        |parts| {
            assert_eq!(
                Some("static-value"),
                parts
                    .headers
                    .get("Static-Header")
                    .map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("application/vnd.api+json"),
                parts.headers.get("Accept").map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("constant-value"),
                parts
                    .headers
                    .get("X-Static-Template")
                    .map(|v| v.to_str().unwrap())
            );

            assert_eq!(
                Some("level-info"),
                parts
                    .headers
                    .get("X-Event-Level")
                    .map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("message-templated message"),
                parts
                    .headers
                    .get("X-Event-Message")
                    .map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn http_template_headers_missing_fields() {
    run_sink_with_events(
        indoc::indoc! {r#"
        request:
          headers:
            X-Required-Field: "required-{{required_field}}"
            X-Static: static-value
        "#},
        || {
            let mut event = Event::Log(LogEvent::from("good event"));
            event
                .as_mut_log()
                .insert(event_path!("required_field"), "present");
            event
        },
        10,
        |parts| {
            assert_eq!(
                Some("required-present"),
                parts
                    .headers
                    .get("X-Required-Field")
                    .map(|v| v.to_str().unwrap())
            );
            assert_eq!(
                Some("static-value"),
                parts.headers.get("X-Static").map(|v| v.to_str().unwrap())
            );
        },
    )
    .await;
}

#[tokio::test]
async fn retries_on_no_connection() {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 10;

        let (in_addr, sink) = build_sink("").await;

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = tokio::spawn(sink.run(events));

        // This ordering starts the sender before the server has built
        // its accepting socket. The delay below ensures that the sink
        // attempts to connect at least once before creating the
        // listening socket.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (rx, trigger, server) = build_test_server(in_addr);
        tokio::spawn(server);

        pump.await.unwrap().unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = get_received_gzip(rx, |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
        })
        .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn retries_on_temporary_error() {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        const NUM_LINES: usize = 1000;
        const NUM_FAILURES: usize = 2;

        let (in_addr, sink) = build_sink("").await;

        let counter = Arc::new(atomic::AtomicUsize::new(0));
        let in_counter = Arc::clone(&counter);
        let (rx, trigger, server) = build_test_server_generic(in_addr, move || {
            let count = in_counter.fetch_add(1, atomic::Ordering::Relaxed);
            if count < NUM_FAILURES {
                // Send a temporary error for the first two responses
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Full::default())
                    .unwrap_or_else(|_| unreachable!())
            } else {
                Response::new(Full::default())
            }
        });

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, NUM_LINES, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = get_received_gzip(rx, |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
        })
        .await;

        let tries = counter.load(atomic::Ordering::Relaxed);
        assert!(tries > NUM_FAILURES);
        assert_eq!(NUM_LINES, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn custom_retry_retries_only_configured_status_code() {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        const NUM_LINES: usize = 1;
        const NUM_FAILURES: usize = 2;
        const CUSTOM_RETRY_CONFIG: &str = indoc::indoc! {r"
            request:
              retry_attempts: 2
              retry_initial_backoff_secs: 1
              retry_max_duration_secs: 1
            retry_strategy:
              type: custom
              status_codes: [408, 425, 429, 503]
        "};

        let (in_addr, sink) = build_sink(CUSTOM_RETRY_CONFIG).await;

        let counter = Arc::new(atomic::AtomicUsize::new(0));
        let in_counter = Arc::clone(&counter);
        let (rx, trigger, server) = build_test_server_generic(in_addr, move || {
            let count = in_counter.fetch_add(1, atomic::Ordering::Relaxed);
            if count < NUM_FAILURES {
                Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Full::default())
                    .unwrap_or_else(|_| unreachable!())
            } else {
                Response::new(Full::default())
            }
        });

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, NUM_LINES, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = get_received_gzip(rx, |parts| {
            assert_eq!(Method::POST, parts.method);
            assert_eq!("/frames", parts.uri.path());
        })
        .await;

        let tries = counter.load(atomic::Ordering::Relaxed);
        assert_eq!(tries, NUM_FAILURES + 1);
        assert_eq!(NUM_LINES, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn custom_retry_does_not_retry_unconfigured_status_code() {
    components::assert_sink_error(&COMPONENT_ERROR_TAGS, async {
        const NUM_LINES: usize = 1;
        const CUSTOM_RETRY_CONFIG: &str = indoc::indoc! {r"
            request:
              retry_attempts: 2
              retry_initial_backoff_secs: 1
              retry_max_duration_secs: 1
            retry_strategy:
              type: custom
              status_codes: [408, 425, 429, 503]
        "};

        let (in_addr, sink) = build_sink(CUSTOM_RETRY_CONFIG).await;

        let counter = Arc::new(atomic::AtomicUsize::new(0));
        let in_counter = Arc::clone(&counter);
        let (rx, trigger, server) = build_test_server_generic(in_addr, move || {
            in_counter.fetch_add(1, atomic::Ordering::Relaxed);
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::default())
                .unwrap_or_else(|_| unreachable!())
        });

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (_input_lines, events) = random_lines_with_stream(100, NUM_LINES, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));
        assert_eq!(counter.load(atomic::Ordering::Relaxed), 1);

        let output_lines = get_received_gzip(rx, |_| {
            unreachable!("There should be no successful requests")
        })
        .await;
        assert_eq!(output_lines, [] as [std::string::String; 0]);
    })
    .await;
}

#[tokio::test]
async fn fails_on_permanent_error() {
    components::assert_sink_error(&COMPONENT_ERROR_TAGS, async {
        let num_lines = 1000;

        let (in_addr, sink) = build_sink("").await;

        let (rx, trigger, server) = build_test_server_status(in_addr, StatusCode::FORBIDDEN);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (_input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

        let output_lines =
            get_received_gzip(rx, |_| unreachable!("There should be no lines")).await;
        assert_eq!(output_lines, [] as [std::string::String; 0]);
    })
    .await;
}

#[tokio::test]
async fn json_gzip_compression() {
    json_compression("gzip").await;
}

#[tokio::test]
async fn json_zstd_compression() {
    json_compression("zstd").await;
}

#[tokio::test]
async fn json_zlib_compression() {
    json_compression("zlib").await;
}

#[tokio::test]
async fn json_gzip_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("gzip").await;
}

#[tokio::test]
async fn json_zlib_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("zlib").await;
}

#[tokio::test]
async fn json_zstd_compression_with_payload_wrapper() {
    json_compression_with_payload_wrapper("zstd").await;
}

async fn json_compression(compression: &str) {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 1000;

        let (_guard, in_addr) = next_addr();

        let config = r#"
        uri: "http://$IN_ADDR/frames"
        compression: "$COMPRESSION"
        encoding:
          codec: json
        method: post
        auth:
          strategy: basic
          user: waldo
          password: hunter2
    "#
        .replace("$IN_ADDR", &in_addr.to_string())
        .replace("$COMPRESSION", compression);

        let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

        let cx = SinkContext::default();

        let (sink, _) = config.build(cx).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = rx
            .flat_map(|(parts, body)| {
                assert_eq!(Method::POST, parts.method);
                assert_eq!("/frames", parts.uri.path());
                assert_eq!(
                    Some(Authorization::basic("waldo", "hunter2")),
                    parts.headers.typed_get()
                );
                let lines: Vec<serde_json::Value> = parse_compressed_json(compression, body);
                stream::iter(lines)
            })
            .map(|line| line.get("message").unwrap().as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

async fn json_compression_with_payload_wrapper(compression: &str) {
    components::assert_sink_compliance(&HTTP_SINK_TAGS, async {
        let num_lines = 1000;

        let (_guard, in_addr) = next_addr();

        let config = r#"
        uri: "http://$IN_ADDR/frames"
        compression: "$COMPRESSION"
        encoding:
          codec: json
        payload_prefix: '{"data":'
        payload_suffix: "}"
        method: post
        auth:
          strategy: basic
          user: waldo
          password: hunter2
    "#
        .replace("$IN_ADDR", &in_addr.to_string())
        .replace("$COMPRESSION", compression);

        let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

        let cx = SinkContext::default();

        let (sink, _) = config.build(cx).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
        let pump = sink.run(events);

        tokio::spawn(server);

        pump.await.unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let output_lines = rx
            .flat_map(|(parts, body)| {
                assert_eq!(Method::POST, parts.method);
                assert_eq!("/frames", parts.uri.path());
                assert_eq!(
                    Some(Authorization::basic("waldo", "hunter2")),
                    parts.headers.typed_get()
                );

                let message: serde_json::Value = parse_compressed_json(compression, body);

                let lines: Vec<serde_json::Value> = message["data"].as_array().unwrap().clone();
                stream::iter(lines)
            })
            .map(|line| line.get("message").unwrap().as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .await;

        assert_eq!(num_lines, output_lines.len());
        assert_eq!(input_lines, output_lines);
    })
    .await;
}

#[tokio::test]
async fn templateable_uri_path() {
    fn create_event_with_id(id: i64) -> Event {
        log_event!["id" => id]
    }

    init_test();

    let num_events_per_id = 100;
    let an_id = 1;
    let another_id = 2;
    let (_guard, in_addr) = next_addr();

    let config = format!(
        r#"
        uri: "http://{in_addr}/id/{{{{id}}}}"
        encoding:
          codec: json
        "#
    );

    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (some_events_with_an_id, mut a_receiver) =
        create_events_batch_with_fn(|| create_event_with_id(an_id), num_events_per_id);
    let (some_events_with_another_id, mut another_receiver) =
        create_events_batch_with_fn(|| create_event_with_id(another_id), num_events_per_id);
    let all_events = some_events_with_an_id
        .into_iter()
        .chain(some_events_with_another_id);
    let event_stream = stream::iter(all_events);

    tokio::spawn(server);

    run_and_assert_sink_compliance(sink, event_stream, &HTTP_SINK_TAGS).await;

    drop(trigger);

    assert_eq!(a_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(another_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let request_batches = rx
        .inspect(|(parts, body)| {
            let events: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();

            // Assert that all the events are received
            assert_eq!(events.len(), num_events_per_id);

            // Assert that all events have the same id
            let expected_event_id = events[0]["id"].as_i64().unwrap();

            for event in events {
                let event_id = event["id"].as_i64().unwrap();
                assert_eq!(event_id, expected_event_id);
            }

            // Assert that the uri path is the expected one for the given id
            let expected_uri_path = format!("/id/{expected_event_id}");
            assert_eq!(parts.uri.path(), expected_uri_path);
        })
        .collect::<Vec<_>>()
        .await;
    assert_eq!(request_batches.len(), 2);
}

#[tokio::test]
async fn templateable_uri_auth() {
    fn create_event_with_user_and_pass(user: &str, pass: &str) -> Event {
        log_event!["user" => user, "pass" => pass]
    }

    init_test();

    let num_events_per_auth = 100;
    let an_user = "an_user";
    let a_pass = "a_pass";
    let another_user = "another_user";
    let another_pass = "another_pass";
    let (_guard, in_addr) = next_addr();
    // Event-controlled credentials have no static URI authority, so they
    // require the opt-out flag. This is intentional: an attacker who controls
    // the `user` or `pass` fields could inject `@evil.com` as the username and
    // redirect the request. Operators using this pattern accept that risk.
    let config = format!(
        r#"
        uri: "http://{{{{user}}}}:{{{{pass}}}}@{in_addr}/"
        encoding:
          codec: json
        dangerously_allow_unconfined_template_resolution: true
        "#
    );

    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (some_events_with_an_auth, mut a_receiver) = create_events_batch_with_fn(
        || create_event_with_user_and_pass(an_user, a_pass),
        num_events_per_auth,
    );
    let (some_events_with_another_auth, mut another_receiver) = create_events_batch_with_fn(
        || create_event_with_user_and_pass(another_user, another_pass),
        num_events_per_auth,
    );
    let all_events = some_events_with_an_auth
        .into_iter()
        .chain(some_events_with_another_auth);
    let event_stream = stream::iter(all_events);

    tokio::spawn(server);

    run_and_assert_sink_compliance(sink, event_stream, &HTTP_SINK_TAGS).await;

    drop(trigger);

    assert_eq!(a_receiver.try_recv(), Ok(BatchStatus::Delivered));
    assert_eq!(another_receiver.try_recv(), Ok(BatchStatus::Delivered));

    let request_batches = rx
        .inspect(|(parts, body)| {
            let events: Vec<serde_json::Value> = serde_json::from_slice(body).unwrap();

            // Assert that all the events are received
            assert_eq!(events.len(), num_events_per_auth);

            // Assert that all events have the same user & pass
            let expected_user = events[0]["user"].as_str().unwrap().to_string();
            let expected_pass = events[0]["pass"].as_str().unwrap().to_string();

            for event in events {
                let event_user = event["user"].as_str().unwrap();
                let event_pass = event["pass"].as_str().unwrap();
                assert_eq!(event_user, expected_user);
                assert_eq!(event_pass, expected_pass);
            }

            // Assert that the auth is the expected one for the given user & pass
            let expected_auth = Authorization::basic(&expected_user, &expected_pass);
            assert_eq!(parts.headers.typed_get(), Some(expected_auth));
        })
        .collect::<Vec<_>>()
        .await;
    assert_eq!(request_batches.len(), 2);
}

#[tokio::test]
async fn missing_field_in_uri_template() {
    init_test();

    let (_guard, in_addr) = next_addr();
    let config = format!(
        r#"
        uri: "http://{in_addr}/{{{{missing_field}}}}"
        encoding:
          codec: json
        "#
    );
    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let mut event = Event::Log(LogEvent::default());
    event.add_batch_notifier(batch);

    tokio::spawn(server);
    let expected_emitted_error_events = ["TemplateRenderingError"];
    run_and_assert_sink_error_with_events(
        sink,
        stream::once(ready(event)),
        &expected_emitted_error_events,
        &COMPONENT_ERROR_TAGS,
    )
    .await;

    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

    // No requests should have been made to the server
    let requests = rx.collect::<Vec<_>>().await;
    assert!(requests.is_empty());
}

#[tokio::test]
async fn encode_error_rejects_the_unsent_request_and_keeps_draining() {
    let (_guard, in_addr) = next_addr();
    let config: HttpSinkConfig = serde_yaml::from_str(&format!(
        r#"
        uri: "http://{in_addr}/"
        encoding:
          codec: avro
          avro:
            schema: '{{"type":"record","name":"Log","fields":[{{"name":"required_field","type":"string"}}]}}'
        batch:
          max_events: 2
        compression: none
        "#,
    ))
    .unwrap();
    let (sink, _) = config.build(SinkContext::default()).await.unwrap();
    let (rx, trigger, server) = build_test_server(in_addr);
    tokio::spawn(server);

    let event = |has_required_field| {
        let mut log = LogEvent::from("test message");
        if has_required_field {
            log.insert(event_path!("required_field"), "present");
        }
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        (Event::Log(log.with_batch_notifier(&batch)), receiver)
    };
    let (first, first_status) = event(true);
    let (invalid, invalid_status) = event(false);
    let (next, next_status) = event(true);

    sink.run_events([first, invalid, next]).await.unwrap();
    drop(trigger);

    assert_eq!(first_status.await, BatchStatus::Rejected);
    assert_eq!(invalid_status.await, BatchStatus::Rejected);
    assert_eq!(next_status.await, BatchStatus::Delivered);
    assert_eq!(rx.collect::<Vec<_>>().await.len(), 1);
}

#[tokio::test]
async fn http_uri_auth_conflict() {
    init_test();

    let (_guard, in_addr) = next_addr();
    let config = format!(
        r#"
        uri: "http://user:pass@{in_addr}/"
        encoding:
          codec: json
        auth:
          strategy: basic
          user: user
          password: pass
        "#
    );
    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    // The URI embeds credentials that conflict with the explicit `auth`;
    // validation now rejects this configuration up front instead of failing
    // at request time.
    match config.build(cx).await {
        Err(err) => assert!(
            err.to_string().contains("Two authorization credentials"),
            "unexpected error: {err}"
        ),
        Ok(_) => panic!("build should reject the URI/auth credential conflict"),
    }
}

fn parse_compressed_json<T>(compression: &str, buf: Bytes) -> T
where
    T: de::DeserializeOwned,
{
    match compression {
        "gzip" => serde_json::from_reader(CappedDecoder::gzip(buf.reader()).into_reader()).unwrap(),
        "zstd" => serde_json::from_reader(CappedDecoder::zstd(buf.reader()).unwrap().into_reader())
            .unwrap(),
        "zlib" => serde_json::from_reader(CappedDecoder::zlib(buf.reader()).into_reader()).unwrap(),
        _ => panic!("undefined compression: {compression}"),
    }
}

async fn run_sink(extra_config: &str, assert_parts: impl Fn(http::request::Parts)) {
    let num_lines = 1000;

    let (in_addr, sink) = build_sink(extra_config).await;

    let (rx, trigger, server) = build_test_server(in_addr);
    tokio::spawn(server);

    let (batch, mut receiver) = BatchNotifier::new_with_receiver();
    let (input_lines, events) = random_lines_with_stream(100, num_lines, Some(batch));
    components::run_and_assert_sink_compliance(sink, events, &HTTP_SINK_TAGS).await;
    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

    let output_lines = get_received_gzip(rx, assert_parts).await;

    assert_eq!(num_lines, output_lines.len());
    assert_eq!(input_lines, output_lines);
}

async fn run_sink_with_events(
    extra_config: &str,
    event_generator: impl Fn() -> Event + Clone,
    num_events: usize,
    assert_parts: impl Fn(http::request::Parts),
) {
    let (in_addr, sink) = build_sink(extra_config).await;
    let (rx, trigger, server) = build_test_server(in_addr);
    tokio::spawn(server);

    let (events, mut receiver) = create_events_batch_with_fn(event_generator, num_events);
    let events = stream::iter(events);

    components::run_and_assert_sink_compliance(sink, events, &HTTP_SINK_TAGS).await;
    drop(trigger);

    assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    let _output_lines = get_received_gzip(rx, assert_parts).await;
}

async fn build_sink(extra_config: &str) -> (std::net::SocketAddr, crate::sinks::VectorSink) {
    let (_guard, in_addr) = next_addr();

    let config = indoc::formatdoc! {r#"
        uri: "http://{in_addr}/frames"
        compression: gzip
        framing:
          method: newline_delimited
        encoding:
          codec: json
        {extra_config}
    "#};
    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();
    (in_addr, sink)
}

/// Events should be delivered through the configured authenticated HTTP proxy,
/// which forwards the request to the origin without leaking the proxy credentials.
#[tokio::test]
async fn sends_through_authenticated_proxy() {
    init_test();

    let (_guard, in_addr) = next_addr();
    let (origin_rx, trigger, origin) = build_test_server(in_addr);
    tokio::spawn(origin);

    let mut proxy = spawn_authenticated_http_proxy();
    let proxy_config = ProxyConfig {
        enabled: true,
        http: Some(proxy.url().to_owned()),
        https: None,
        no_proxy: vector_lib::config::proxy::NoProxy::default(),
    };

    let config = indoc::formatdoc! {r#"
        uri: "http://{in_addr}/frames"
        framing:
          method: newline_delimited
        encoding:
          codec: json
    "#};
    let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();

    let cx = SinkContext {
        proxy: proxy_config,
        ..SinkContext::default()
    };

    let (sink, _) = config.build(cx).await.unwrap();
    let event = Event::Log(LogEvent::from("simple message"));

    run_and_assert_sink_compliance(sink, stream::once(ready(event)), &HTTP_SINK_TAGS).await;

    let observation = proxy.next_request().await;
    assert_eq!(observation.method, Method::POST);
    assert_eq!(
        observation.uri.to_string(),
        format!("http://{in_addr}/frames")
    );
    assert!(
        observation
            .headers
            .contains_key(http::header::PROXY_AUTHORIZATION)
    );

    // The proxy forwards the request to the origin without the proxy credentials,
    // and the origin receives the encoded event.
    let (parts, body) = origin_rx.into_future().await.0.unwrap();
    assert_eq!(Method::POST, parts.method);
    assert_eq!("/frames", parts.uri.path());
    assert!(
        !parts
            .headers
            .contains_key(http::header::PROXY_AUTHORIZATION)
    );
    let event: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(event["message"], "simple message");

    drop(trigger);
}
