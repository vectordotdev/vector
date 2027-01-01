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
    stream::batcher::limiter::ItemBatchSize as _,
};

use vrl::{
    event_path,
    value::{KeyString, ObjectMap},
};

use super::{
    batch::HttpBatchSizer,
    config::{HttpSinkConfig, validate_headers, validate_payload_wrapper},
    encoder::HttpEncoder,
    request_builder::HttpRequestBuilder,
    sink::PartitionKey,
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
        .encode_input(vec![event], &mut output_buffer)
        .unwrap();

    assert_eq!(output_buffer, Vec::from("hello world\n"));
    assert_eq!(output_buffer.len(), encoded_size);
}

#[test]
fn http_request_metadata_distinguishes_encoded_and_wire_sizes() {
    let message = "repeated log 中文".repeat(100);
    let cfg = default_cfg((None::<FramingConfig>, TextSerializerConfig::default()).into());
    let encoder = HttpEncoder::new(
        cfg.build_encoder().unwrap(),
        cfg.encoding.transformer(),
        String::new(),
        String::new(),
    );
    let expected = format!("{message}\n");

    for compression in [Compression::None, Compression::gzip_default()] {
        let builder = HttpRequestBuilder {
            encoder: encoder.clone(),
            compression,
        };
        let partition = PartitionKey {
            uri: "http://localhost/".into(),
            headers: BTreeMap::default(),
        };
        let RequestParts {
            request_metadata_builder: metadata_builder,
            events,
            ..
        } = builder.split_input((partition, vec![Event::Log(LogEvent::from(message.clone()))]));
        let output = builder.encode_events(events).unwrap();
        let metadata = metadata_builder.build(&output);
        assert_eq!(metadata.request_encoded_size(), expected.len());
        assert_eq!(metadata.request_wire_size(), output.payload.len());

        if compression == Compression::None {
            assert_eq!(output.payload.as_ref(), expected.as_bytes());
        } else {
            let decoded = CappedDecoder::gzip(output.payload.as_ref())
                .decompress()
                .unwrap();
            assert_eq!(&decoded[..], expected.as_bytes());
            assert!(output.payload.len() < decoded.len());
        }
    }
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
        .encode_input(vec![event], &mut output_buffer)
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
    let sizer = HttpBatchSizer {
        encoder: encoder.clone(),
    };
    let expected = Event::Log(LogEvent::from("keep this event"));
    let mut event = expected.clone();
    let too_deep = (0..41).fold(Value::from("leaf"), |value, _| Value::Array(vec![value]));
    event.as_mut_log().insert(event_path!("bad"), too_deep);

    assert_eq!(sizer.size(&event), event.size_of());

    let filtered_encoder = HttpEncoder::new(
        encoder.clone(),
        config.encoding.transformer(),
        String::new(),
        String::new(),
    );
    let mut output = Vec::new();
    filtered_encoder
        .encode_input(vec![event.clone()], &mut output)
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
            .encode_input(vec![event], &mut Vec::new())
            .is_err()
    );
    let metrics = controller.capture_metrics();
    for name in ["component_errors_total", "component_discarded_events_total"] {
        let metric = metrics.iter().find(|metric| metric.name() == name).unwrap();
        assert_eq!(metric.value(), &MetricValue::Counter { value: 1.0 });
    }
}

/// A failing event aborts the whole batch, so the events that were already
/// encoded must be reported as dropped too.
#[test]
fn http_encode_failure_counts_every_discarded_event() {
    init_test();
    let controller = Controller::get().unwrap();
    controller.reset();

    let config = indoc::indoc! {r#"
        uri: "http://127.0.0.1:8080"
        encoding:
          codec: native_json
        framing:
          method: newline_delimited
        "#};
    let config: HttpSinkConfig = serde_yaml::from_str(config).unwrap();
    let encoder = HttpEncoder::new(
        config.build_encoder().unwrap(),
        config.encoding.transformer(),
        String::new(),
        String::new(),
    );

    // Nesting past the serializer's limit makes the third event fail to encode.
    let too_deep = (0..41).fold(Value::from("leaf"), |value, _| Value::Array(vec![value]));
    let input = vec![
        Event::Log(LogEvent::from("first")),
        Event::Log(LogEvent::from("second")),
        Event::Log(LogEvent::from(ObjectMap::from([(
            KeyString::from("bad"),
            too_deep,
        )]))),
    ];

    assert!(encoder.encode_input(input, &mut Vec::new()).is_err());

    let metrics = controller.capture_metrics();
    let discarded = metrics
        .iter()
        .find(|metric| metric.name() == "component_discarded_events_total")
        .expect("the discarded events counter must be incremented");
    // All three events are lost: the codec reports the failing one and the
    // encoder reports the other two.
    assert_eq!(discarded.value(), &MetricValue::Counter { value: 3.0 });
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

#[cfg(all(feature = "codecs-opentelemetry", feature = "typed-trace"))]
mod otlp_native_traces {
    use std::io::Read as _;

    use prost::Message as _;
    use vector_lib::{
        codecs::encoding::{
            BytesEncoder, Encoder as CodecEncoder, Framer, Serializer, Transformer,
            format::OtlpSerializerConfig,
        },
        event::{MetricValue, TraceEvent, TraceLayout},
        metrics::Controller,
        opentelemetry::proto::{
            collector::trace::v1::ExportTraceServiceRequest,
            trace::v1::{ResourceSpans, ScopeSpans, Span},
        },
    };
    use vrl::event_path;

    use super::*;

    const GOOD_SPAN_ID: [u8; 8] = [2; 8];
    const REJECTED_SPAN_ID: [u8; 8] = [3; 8];

    /// One native trace event, decoded the way the `opentelemetry` source does without
    /// `use_otlp_decoding`. An all-zero trace ID is invalid, so that span is rejected.
    fn native_trace(trace_id: [u8; 16], span_id: [u8; 8]) -> Event {
        let resource_spans = ResourceSpans {
            resource: None,
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans: vec![Span {
                    trace_id: trace_id.to_vec(),
                    span_id: span_id.to_vec(),
                    name: "GET /cart".into(),
                    start_time_unix_nano: 1_000,
                    end_time_unix_nano: 2_000,
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        };
        let mut events: Vec<Event> = resource_spans.into_event_iter().collect();
        assert_eq!(events.len(), 1);
        events.remove(0)
    }

    fn good_trace() -> Event {
        native_trace([1; 16], GOOD_SPAN_ID)
    }

    fn rejected_trace() -> Event {
        native_trace([0; 16], REJECTED_SPAN_ID)
    }

    /// Runs the events through an OTLP `http` sink as one batch and returns the request
    /// bodies the server received, decompressed, with the batch status.
    async fn run_otlp_sink(
        compression: &str,
        mut events: Vec<Event>,
    ) -> (Vec<ExportTraceServiceRequest>, BatchStatus) {
        let (_guard, in_addr) = next_addr();
        let config = indoc::formatdoc! {r#"
            uri: "http://{in_addr}/v1/traces"
            compression: {compression}
            encoding:
              codec: otlp
        "#};
        let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();
        let (sink, _) = config.build(SinkContext::default()).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);
        let server = tokio::spawn(server);

        let mut receiver = BatchNotifier::apply_to(&mut events);
        sink.run_events(events).await.unwrap();
        drop(trigger);
        server.await.unwrap().unwrap();

        let requests = rx
            .map(|(_parts, body)| {
                let body = match compression {
                    "none" => body.to_vec(),
                    "gzip" => {
                        let mut decoded = Vec::new();
                        CappedDecoder::gzip(body.reader())
                            .into_reader()
                            .read_to_end(&mut decoded)
                            .unwrap();
                        decoded
                    }
                    _ => panic!("undefined compression: {compression}"),
                };
                ExportTraceServiceRequest::decode(body.as_slice()).unwrap()
            })
            .collect()
            .await;
        (requests, receiver.try_recv().unwrap())
    }

    fn metric_total(name: &str) -> f64 {
        Controller::get()
            .unwrap()
            .capture_metrics()
            .into_iter()
            .filter(|metric| metric.name() == name)
            .map(|metric| match metric.value() {
                MetricValue::Counter { value } => *value,
                value => panic!("unexpected metric value {value:?}"),
            })
            .sum()
    }

    fn otlp_http_encoder() -> HttpEncoder {
        let serializer = OtlpSerializerConfig::default()
            .build()
            .expect("otlp serializer");
        let encoder =
            CodecEncoder::<Framer>::new(Framer::Bytes(BytesEncoder), Serializer::Otlp(serializer));
        HttpEncoder::new(
            encoder,
            Transformer::default(),
            String::new(),
            String::new(),
        )
    }

    #[test]
    fn datadog_trace_error_keeps_codec_message() {
        let mut trace = TraceEvent::default();
        trace.insert(event_path!("spans"), vrl::value::Value::Array(Vec::new()));
        trace.metadata_mut().set_trace_layout(TraceLayout::Datadog);

        let error = otlp_http_encoder()
            .encode_input(vec![Event::Trace(trace)], &mut Vec::new())
            .expect_err("a Datadog trace is not an OTLP layout");
        assert!(
            error.to_string().contains("not a recognized OTLP layout"),
            "{error}"
        );
    }

    async fn assert_all_rejected_batch_is_not_posted(compression: &str) {
        init_test();
        vector_lib::metrics::init_test();
        Controller::get().unwrap().reset();
        let (requests, status) =
            run_otlp_sink(compression, vec![rejected_trace(), rejected_trace()]).await;
        assert!(requests.is_empty(), "unexpected requests: {requests:?}");
        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(metric_total("component_sent_events_total"), 0.0);
        assert_eq!(metric_total("component_discarded_events_total"), 2.0);
    }

    #[tokio::test]
    async fn all_rejected_batch_is_not_posted_uncompressed() {
        assert_all_rejected_batch_is_not_posted("none").await;
    }

    #[tokio::test]
    async fn all_rejected_batch_is_not_posted_gzip() {
        assert_all_rejected_batch_is_not_posted("gzip").await;
    }

    #[tokio::test]
    async fn mixed_batch_posts_only_the_good_span() {
        init_test();
        vector_lib::metrics::init_test();
        Controller::get().unwrap().reset();

        let (requests, status) = run_otlp_sink("gzip", vec![good_trace(), rejected_trace()]).await;

        assert_eq!(status, BatchStatus::Delivered);
        assert_eq!(requests.len(), 1);
        let span_ids: Vec<_> = requests[0]
            .resource_spans
            .iter()
            .flat_map(|resource_spans| &resource_spans.scope_spans)
            .flat_map(|scope_spans| &scope_spans.spans)
            .map(|span| span.span_id.as_slice())
            .collect();
        assert_eq!(span_ids, [GOOD_SPAN_ID.as_slice()]);
        assert_eq!(metric_total("component_sent_events_total"), 1.0);
    }

    #[tokio::test]
    async fn all_rejected_batch_with_length_delimited_framing_is_not_posted() {
        init_test();
        vector_lib::metrics::init_test();
        Controller::get().unwrap().reset();

        let (_guard, in_addr) = next_addr();
        let config = indoc::formatdoc! {r#"
            uri: "http://{in_addr}/v1/traces"
            compression: none
            encoding:
              codec: otlp
            framing:
              method: length_delimited
              length_delimited: {{}}
        "#};
        let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();
        let (sink, _) = config.build(SinkContext::default()).await.unwrap();
        let (rx, trigger, server) = build_test_server(in_addr);
        let server = tokio::spawn(server);

        let mut events = vec![rejected_trace(), rejected_trace()];
        let mut receiver = BatchNotifier::apply_to(&mut events);
        sink.run_events(events).await.unwrap();
        drop(trigger);
        server.await.unwrap().unwrap();

        let requests: Vec<_> = rx.collect().await;
        assert!(requests.is_empty(), "unexpected requests: {requests:?}");
        assert_eq!(receiver.try_recv().unwrap(), BatchStatus::Delivered);
        assert_eq!(metric_total("component_sent_events_total"), 0.0);
        assert_eq!(metric_total("component_discarded_events_total"), 2.0);
    }

    #[tokio::test]
    async fn mixed_batch_http_400_counts_each_discard_once() {
        init_test();
        vector_lib::metrics::init_test();
        Controller::get().unwrap().reset();

        let (_guard, in_addr) = next_addr();
        let config = indoc::formatdoc! {r#"
            uri: "http://{in_addr}/v1/traces"
            compression: none
            encoding:
              codec: otlp
        "#};
        let config: HttpSinkConfig = serde_yaml::from_str(&config).unwrap();
        let (sink, _) = config.build(SinkContext::default()).await.unwrap();
        let request_count = Arc::new(atomic::AtomicUsize::new(0));
        let in_request_count = Arc::clone(&request_count);
        let (_rx, trigger, server) = build_test_server_generic(in_addr, move || {
            in_request_count.fetch_add(1, atomic::Ordering::Relaxed);
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::default())
                .unwrap_or_else(|_| unreachable!())
        });
        let server = tokio::spawn(server);

        let mut good = vec![good_trace()];
        let mut good_ack = BatchNotifier::apply_to(&mut good);
        let mut rejected = vec![rejected_trace()];
        let mut rejected_ack = BatchNotifier::apply_to(&mut rejected);
        let mut events = good;
        events.extend(rejected);

        sink.run_events(events).await.unwrap();
        drop(trigger);
        server.await.unwrap().unwrap();

        assert_eq!(request_count.load(atomic::Ordering::Relaxed), 1);
        assert_eq!(metric_total("component_sent_events_total"), 0.0);
        assert_eq!(
            metric_total("component_discarded_events_total"),
            2.0,
            "the codec counts the invalid span once and the 400 driver counts only the encoded span"
        );
        assert_eq!(good_ack.try_recv().unwrap(), BatchStatus::Rejected);
        // Known Stage 2 limitation (RFC 25329): finalizers are extracted before encoding, so the
        // rejected span's finalizer rides along on the batch request and also becomes Rejected on
        // a 400. Stage 3/4 intake conversion resolves this when rejected traces are consumed
        // before batching.
        assert_eq!(rejected_ack.try_recv().unwrap(), BatchStatus::Rejected);
    }

    #[test]
    fn grouped_native_otlp_logs_encoder_omits_rejected_trace_from_sent_count() {
        let encoder = otlp_http_encoder().with_native_otlp_log_grouping(true);
        let mut out = Vec::new();
        let (written, byte_size) = encoder
            .encode_input(vec![good_trace(), rejected_trace()], &mut out)
            .expect("mixed batch encodes the good span");
        assert!(written > 0);
        assert_eq!(byte_size.event_count(), 1);

        let request = ExportTraceServiceRequest::decode(out.as_slice()).unwrap();
        let span_ids: Vec<_> = request
            .resource_spans
            .iter()
            .flat_map(|resource_spans| &resource_spans.scope_spans)
            .flat_map(|scope_spans| &scope_spans.spans)
            .map(|span| span.span_id.as_slice())
            .collect();
        assert_eq!(span_ids, [GOOD_SPAN_ID.as_slice()]);
    }
}
