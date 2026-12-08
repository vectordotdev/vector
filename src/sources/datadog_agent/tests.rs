use crate::config::SourceAcknowledgementsConfig;
use crate::http::KeepaliveConfig;
use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use vector_lib::codecs::decoding::JsonDeserializerConfig;
#[cfg(feature = "codecs-syslog")]
use vector_lib::codecs::decoding::SyslogDeserializerConfig;
use vector_lib::codecs::decoding::framing::OversizedAction;

use bytes::Bytes;
use chrono::{TimeZone, Utc};
use futures::{Stream, StreamExt};
use http::HeaderMap;
use indoc::indoc;
use prost::Message;
use quickcheck::{Arbitrary, Gen, QuickCheck, TestResult};
use similar_asserts::assert_eq;
use tokio::time::timeout;
use vector_lib::{
    codecs::{
        BytesDecoder, BytesDeserializer, CharacterDelimitedDecoderConfig,
        decoding::{
            BytesDeserializerConfig, CharacterDelimitedDecoderOptions, Deserializer,
            DeserializerConfig, Framer,
        },
    },
    config::{DataType, LogNamespace},
    event::{MetricTags, metric::TagValue},
    lookup::{OwnedTargetPath, owned_value_path, path},
    metric_tags,
};
use vrl::{compiler::value::Collection, value, value::Kind};

use crate::{
    SourceSender,
    common::datadog::{DatadogMetricType, DatadogPoint, DatadogSeriesMetric},
    components::validation::prelude::*,
    config::{SourceConfig, SourceContext},
    event::{
        Event, EventStatus, Metric, TraceLayout, Value, into_event_stream,
        metric::{MetricKind, MetricSketch, MetricValue},
    },
    metrics::Controller,
    schema,
    schema::Definition,
    serde::{default_decoding, default_framing_message_based},
    sources::datadog_agent::{
        APM_STATS, DatadogAgentConfig, DatadogAgentSource, LLMOBS, LOGS, LogMsg, METRICS, TRACES,
        TracesLayout, ddmetric_proto, ddmetric_v3_proto, ddtrace_proto,
        default_max_trace_expansion_bytes, logs::decode_log_body, metrics::DatadogSeriesRequest,
    },
    test_util::{
        addr::{PortGuard, next_addr},
        components::{
            COMPONENT_ERROR_TAGS, HTTP_PUSH_SOURCE_TAGS, assert_source_compliance,
            assert_source_error,
        },
        spawn_collect_n, trace_init, wait_for_tcp,
    },
};

#[cfg(all(feature = "sinks-vector", feature = "sources-vector"))]
use crate::{
    config::Config,
    sinks::vector::VectorConfig as VectorSinkConfig,
    sources::vector::VectorConfig as VectorSourceConfig,
    test_util::{mock::basic_sink, start_topology},
};

use crate::sources::datadog_agent::{apm_stats::build_apm_stats_event, llmobs::decode_llmobs_body};

const DD_API_KEY: &str = "12345678abcdefgh12345678abcdefgh";
const DD_API_LOGS_V1_PATH: &str = "/v1/input/";
const DD_API_LOGS_V2_PATH: &str = "/api/v2/logs";
const DD_API_SERIES_V1_PATH: &str = "/api/v1/series";
const DD_API_SERIES_V2_PATH: &str = "/api/v2/series";
const DD_API_SERIES_V3_PATH: &str = "/api/intake/metrics/v3/series";
const DD_API_SKETCHES_PATH: &str = "/api/beta/sketches";
const DD_API_TRACES_PATH: &str = "/api/v0.2/traces";
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

fn make_llmobs_source() -> DatadogAgentSource {
    let decoder = vector_lib::codecs::Decoder::new(
        Framer::Bytes(BytesDecoder::new()),
        Deserializer::Bytes(BytesDeserializer),
    );
    DatadogAgentSource::new(
        true,
        decoder,
        "http",
        None,
        LogNamespace::Legacy,
        false,
        true,
    )
}

fn test_logs_schema_definition() -> schema::Definition {
    schema::Definition::empty_legacy_namespace().with_event_field(
        &owned_value_path!("a log field"),
        Kind::integer().or_bytes(),
        Some("log field"),
    )
}

impl Arbitrary for LogMsg {
    fn arbitrary(g: &mut Gen) -> Self {
        LogMsg {
            message: Bytes::from(String::arbitrary(g)),
            status: Bytes::from(String::arbitrary(g)),
            timestamp: Utc
                .timestamp_millis_opt(i64::from(u32::arbitrary(g)))
                .single()
                .expect("invalid timestamp"),
            hostname: Bytes::from(String::arbitrary(g)),
            service: Bytes::from(String::arbitrary(g)),
            ddsource: Bytes::from(String::arbitrary(g)),
            ddtags: Bytes::from(String::arbitrary(g)),
        }
    }
}

// We want to know that for any json payload that is a `Vec<LogMsg>` we can
// correctly decode it into a `Vec<LogEvent>`. For convenience we assume
// that order is preserved in the decoding step though this is not
// necessarily part of the contract of that function.
#[test]
fn test_decode_log_body() {
    fn inner(msgs: Vec<LogMsg>) -> TestResult {
        let body = Bytes::from(serde_json::to_string(&msgs).unwrap());
        let api_key = None;
        let decoder = vector_lib::codecs::Decoder::new(
            Framer::Bytes(BytesDecoder::new()),
            Deserializer::Bytes(BytesDeserializer),
        );

        let source = DatadogAgentSource::new(
            true,
            decoder,
            "http",
            Some(test_logs_schema_definition()),
            LogNamespace::Legacy,
            false,
            true,
        );

        let events = decode_log_body(body, api_key, &source).unwrap();
        assert_eq!(events.len(), msgs.len());
        for (msg, event) in msgs.into_iter().zip(events) {
            let log = event.as_log();
            assert_eq!(log["message"], msg.message.into());
            assert_eq!(log["status"], msg.status.into());
            assert_eq!(log["timestamp"], msg.timestamp.into());
            assert_eq!(log["hostname"], msg.hostname.into());
            assert_eq!(log["service"], msg.service.into());
            assert_eq!(log["ddsource"], msg.ddsource.into());
            assert_eq!(log["ddtags"], msg.ddtags.into());

            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }

        TestResult::passed()
    }

    QuickCheck::new().quickcheck(inner as fn(Vec<LogMsg>) -> TestResult);
}

#[test]
fn test_decode_log_body_parse_ddtags() {
    let log_msgs = [LogMsg {
        message: Bytes::from(String::from("message")),
        status: Bytes::from(String::from("status")),
        timestamp: Utc
            .timestamp_millis_opt(1234)
            .single()
            .expect("invalid timestamp"),
        hostname: Bytes::from(String::from("host")),
        service: Bytes::from(String::from("service")),
        ddsource: Bytes::from(String::from("ddsource")),
        ddtags: Bytes::from(String::from("wizard:the_grey,env:staging")),
    }];

    let body = Bytes::from(serde_json::to_string(&log_msgs).unwrap());
    let api_key = None;
    let decoder = vector_lib::codecs::Decoder::new(
        Framer::Bytes(BytesDecoder::new()),
        Deserializer::Bytes(BytesDeserializer),
    );

    let source = DatadogAgentSource::new(
        true,
        decoder,
        "http",
        Some(test_logs_schema_definition()),
        LogNamespace::Legacy,
        true,
        true,
    );

    let events = decode_log_body(body, api_key, &source).unwrap();

    assert_eq!(events.len(), 1);

    let event = events.first().unwrap();
    let log = event.as_log();
    let log_msg = log_msgs[0].clone();

    assert_eq!(log["message"], log_msg.message.into());
    assert_eq!(log["status"], log_msg.status.into());
    assert_eq!(log["timestamp"], log_msg.timestamp.into());
    assert_eq!(log["hostname"], log_msg.hostname.into());
    assert_eq!(log["service"], log_msg.service.into());
    assert_eq!(log["ddsource"], log_msg.ddsource.into());

    assert_eq!(log["ddtags"], value!(["wizard:the_grey", "env:staging"]));
}

#[test]
fn test_decode_log_body_empty_object() {
    let body = Bytes::from("{}");
    let api_key = None;
    let decoder = vector_lib::codecs::Decoder::new(
        Framer::Bytes(BytesDecoder::new()),
        Deserializer::Bytes(BytesDeserializer),
    );

    let source = DatadogAgentSource::new(
        true,
        decoder,
        "http",
        Some(test_logs_schema_definition()),
        LogNamespace::Legacy,
        false,
        true,
    );

    let events = decode_log_body(body, api_key, &source).unwrap();
    assert_eq!(events.len(), 0);
}

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<DatadogAgentConfig>();
}

#[allow(
    clippy::fn_params_excessive_bools,
    reason = "Restructuring these fixture options is deferred to preserve the existing API. https://github.com/vectordotdev/vector/issues/23659"
)]
async fn source(
    status: EventStatus,
    acknowledgements: bool,
    store_api_key: bool,
    multiple_outputs: bool,
    split_metric_namespace: bool,
) -> (
    impl Stream<Item = Event> + Unpin,
    Option<impl Stream<Item = Event>>,
    Option<impl Stream<Item = Event>>,
    SocketAddr,
    PortGuard,
) {
    let (sender, recv) = SourceSender::new_test_finalize(status);
    let (logs_output, metrics_output, address, guard) = source_with_sender(
        sender,
        status,
        acknowledgements,
        store_api_key,
        multiple_outputs,
        split_metric_namespace,
        "legacy",
    )
    .await;
    (recv, logs_output, metrics_output, address, guard)
}

#[allow(
    clippy::fn_params_excessive_bools,
    reason = "Restructuring these fixture options is deferred to preserve the existing API. https://github.com/vectordotdev/vector/issues/23659"
)]
async fn source_with_timeout(
    status: EventStatus,
    acknowledgements: bool,
    store_api_key: bool,
    multiple_outputs: bool,
    split_metric_namespace: bool,
    send_timeout: Duration,
) -> (
    impl Stream<Item = Event> + Unpin,
    Option<impl Stream<Item = Event>>,
    Option<impl Stream<Item = Event>>,
    SocketAddr,
    PortGuard,
) {
    let (sender, recv) = SourceSender::new_test_sender_with_options(1, Some(send_timeout));
    let (logs_output, metrics_output, address, guard) = source_with_sender(
        sender,
        status,
        acknowledgements,
        store_api_key,
        multiple_outputs,
        split_metric_namespace,
        "legacy",
    )
    .await;
    let recv = recv.into_stream().flat_map(into_event_stream);
    (recv, logs_output, metrics_output, address, guard)
}

#[allow(
    clippy::fn_params_excessive_bools,
    reason = "Restructuring these fixture options is deferred to preserve the existing API. https://github.com/vectordotdev/vector/issues/23659"
)]
async fn source_with_sender(
    mut sender: SourceSender,
    status: EventStatus,
    acknowledgements: bool,
    store_api_key: bool,
    multiple_outputs: bool,
    split_metric_namespace: bool,
    traces_layout: &str,
) -> (
    Option<impl Stream<Item = Event>>,
    Option<impl Stream<Item = Event>>,
    SocketAddr,
    PortGuard,
) {
    let mut logs_output = None;
    let mut metrics_output = None;
    if multiple_outputs {
        logs_output = Some(
            sender
                .add_outputs(status, "logs".to_string())
                .flat_map(into_event_stream),
        );
        metrics_output = Some(
            sender
                .add_outputs(status, "metrics".to_string())
                .flat_map(into_event_stream),
        );
    }
    let (guard, address) = next_addr();
    let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
        indoc! { r#"
            address: "{}"
            compression: none
            store_api_key: {}
            acknowledgements: {}
            multiple_outputs: {}
            split_metric_namespace: {}
            trace_proto: v1v2
            traces_layout: {}
        "#},
        address,
        store_api_key,
        acknowledgements,
        multiple_outputs,
        split_metric_namespace,
        traces_layout
    ))
    .unwrap();
    let schema_definitions =
        HashMap::from([(Some(LOGS.to_owned()), test_logs_schema_definition())]);
    let context = SourceContext::new_test(sender, Some(schema_definitions));
    tokio::spawn(async move {
        config.build(context).await.unwrap().await.unwrap();
    });
    wait_for_tcp(address).await;
    (logs_output, metrics_output, address, guard)
}

async fn send_with_path(
    address: SocketAddr,
    body: impl Into<reqwest::Body> + Send + 'static,
    headers: HeaderMap,
    path: &str,
) -> u16 {
    timeout(
        HTTP_REQUEST_TIMEOUT,
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .headers(headers)
            .body(body)
            .send(),
    )
    .await
    .expect("send_with_path request timed out")
    .unwrap()
    .status()
    .as_u16()
}

async fn send_and_collect(
    address: SocketAddr,
    body: impl Into<reqwest::Body> + Send + 'static,
    headers: HeaderMap,
    path: &'static str,
    rx: impl Stream<Item = Event> + Unpin,
    expected_count: usize,
) -> Vec<Event> {
    spawn_collect_n(
        async move {
            assert_eq!(200, send_with_path(address, body, headers, path).await);
        },
        rx,
        expected_count,
    )
    .await
}

async fn send_bytes_and_collect(
    address: SocketAddr,
    body: Vec<u8>,
    headers: HeaderMap,
    path: &'static str,
    rx: impl Stream<Item = Event> + Unpin,
    expected_count: usize,
) -> Vec<Event> {
    spawn_collect_n(
        async move {
            let response = timeout(
                HTTP_REQUEST_TIMEOUT,
                reqwest::Client::new()
                    .post(format!("http://{address}{path}"))
                    .headers(headers)
                    .body(body)
                    .send(),
            )
            .await
            .expect("send_bytes_and_collect request timed out")
            .unwrap();
            assert_eq!(200, response.status().as_u16());
        },
        rx,
        expected_count,
    )
    .await
}

/// Smallest v2 payload the `datadog_agent` traces decoder accepts.
#[cfg(all(feature = "sinks-vector", feature = "sources-vector"))]
fn minimal_v2_trace_body() -> Vec<u8> {
    let mut buf = Vec::new();
    ddtrace_proto::AgentPayload {
        tracer_payloads: vec![ddtrace_proto::TracerPayload {
            chunks: vec![ddtrace_proto::TraceChunk {
                spans: vec![ddtrace_proto::Span::default()],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
    .encode(&mut buf)
    .unwrap();
    buf
}

fn dd_api_key_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("dd-api-key", DD_API_KEY.parse().unwrap());
    headers
}

#[tokio::test]
async fn full_payload_v1() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("foo"),
                timestamp: Utc
                    .timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            DD_API_LOGS_V1_PATH,
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "foo".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert!(event.metadata().datadog_api_key().is_none());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn full_payload_v2() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("foo"),
                timestamp: Utc
                    .timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            DD_API_LOGS_V2_PATH,
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "foo".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert!(event.metadata().datadog_api_key().is_none());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn no_api_key() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("foo"),
                timestamp: Utc
                    .timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            DD_API_LOGS_V1_PATH,
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "foo".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert!(event.metadata().datadog_api_key().is_none());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn api_key_in_url() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("bar"),
                timestamp: Utc
                    .timestamp_opt(456, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            "/v1/input/12345678abcdefgh12345678abcdefgh",
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "bar".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(456, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn api_key_in_query_params() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("bar"),
                timestamp: Utc
                    .timestamp_opt(456, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            "/api/v2/logs?dd-api-key=12345678abcdefgh12345678abcdefgh",
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "bar".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(456, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn api_key_in_header() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("baz"),
                timestamp: Utc
                    .timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            dd_api_key_headers(),
            DD_API_LOGS_V1_PATH,
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "baz".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn delivery_failure() {
    trace_init();
    let (rx, _, _, addr, _guard) = source(EventStatus::Rejected, true, true, false, true).await;

    spawn_collect_n(
        async move {
            assert_eq!(
                400,
                send_with_path(
                    addr,
                    serde_json::to_string(&[LogMsg {
                        message: Bytes::from("foo"),
                        timestamp: Utc
                            .timestamp_opt(123, 0)
                            .single()
                            .expect("invalid timestamp"),
                        hostname: Bytes::from("festeburg"),
                        status: Bytes::from("notice"),
                        service: Bytes::from("vector"),
                        ddsource: Bytes::from("curl"),
                        ddtags: Bytes::from("one,two,three"),
                    }])
                    .unwrap(),
                    HeaderMap::new(),
                    DD_API_LOGS_V1_PATH
                )
                .await
            );
        },
        rx,
        1,
    )
    .await;
}

#[tokio::test]
async fn send_timeout_returns_service_unavailable() {
    trace_init();
    let (rx, _, _, addr, _guard) = source_with_timeout(
        EventStatus::Delivered,
        false,
        true,
        false,
        true,
        Duration::from_millis(50),
    )
    .await;

    let body = serde_json::to_string(&[LogMsg {
        message: Bytes::from("foo"),
        timestamp: Utc
            .timestamp_opt(123, 0)
            .single()
            .expect("invalid timestamp"),
        hostname: Bytes::from("festeburg"),
        status: Bytes::from("notice"),
        service: Bytes::from("vector"),
        ddsource: Bytes::from("curl"),
        ddtags: Bytes::from("one,two,three"),
    }])
    .unwrap();

    assert_eq!(
        200,
        send_with_path(addr, body.clone(), HeaderMap::new(), DD_API_LOGS_V1_PATH).await
    );

    assert_eq!(
        503,
        send_with_path(addr, body.clone(), HeaderMap::new(), DD_API_LOGS_V1_PATH).await
    );
    drop(rx);
}

#[test]
fn parse_config_with_send_timeout_secs() {
    let config = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
            send_timeout_secs: 1.5
        "#})
    .unwrap();

    assert_eq!(config.send_timeout_secs, Some(1.5));
    assert_eq!(config.send_timeout(), Some(Duration::from_secs_f64(1.5)));
}

#[test]
fn parse_config_without_send_timeout_secs() {
    let config = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
        "#})
    .unwrap();

    assert_eq!(config.send_timeout_secs, None);
    assert_eq!(config.send_timeout(), None);
}

#[tokio::test]
async fn ignores_disabled_acknowledgements() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Rejected, false, true, false, true).await;

        let events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("foo"),
                timestamp: Utc
                    .timestamp_opt(123, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            HeaderMap::new(),
            DD_API_LOGS_V1_PATH,
            rx,
            1,
        )
        .await;

        assert_eq!(events.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn ignores_api_key() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, false, false, true).await;

        let mut events = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("baz"),
                timestamp: Utc
                    .timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            dd_api_key_headers(),
            "/v1/input/12345678abcdefgh12345678abcdefgh",
            rx,
            1,
        )
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "baz".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert!(event.metadata().datadog_api_key().is_none());
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[tokio::test]
async fn decode_series_endpoint_v1() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let dd_metric_request = DatadogSeriesRequest {
            series: vec![
                DatadogSeriesMetric {
                    metric: "dd_gauge".to_string(),
                    r#type: DatadogMetricType::Gauge,
                    interval: None,
                    points: vec![
                        DatadogPoint(1_542_182_950, 3.14),
                        DatadogPoint(1_542_182_951, 3.1415),
                    ],
                    tags: Some(vec!["foo:bar".to_string()]),
                    host: Some("random_host".to_string()),
                    source_type_name: None,
                    device: None,
                    unit: None,
                    metadata: None,
                },
                DatadogSeriesMetric {
                    metric: "dd_rate".to_string(),
                    r#type: DatadogMetricType::Rate,
                    interval: Some(10),
                    points: vec![DatadogPoint(1_542_182_950, 3.14)],
                    tags: Some(vec!["foo:bar:baz".to_string()]),
                    host: Some("another_random_host".to_string()),
                    source_type_name: None,
                    device: None,
                    unit: None,
                    metadata: None,
                },
                DatadogSeriesMetric {
                    metric: "dd_count".to_string(),
                    r#type: DatadogMetricType::Count,
                    interval: None,
                    points: vec![DatadogPoint(1_542_182_955, 16_777_216_f64)],
                    tags: Some(vec!["foobar".to_string()]),
                    host: Some("a_host".to_string()),
                    source_type_name: None,
                    device: None,
                    unit: None,
                    metadata: None,
                },
                DatadogSeriesMetric {
                    metric: "system.disk.free".to_string(),
                    r#type: DatadogMetricType::Count,
                    interval: None,
                    points: vec![DatadogPoint(1_542_182_955, 16_777_216_f64)],
                    tags: None,
                    host: None,
                    source_type_name: None,
                    device: None,
                    unit: None,
                    metadata: None,
                },
                DatadogSeriesMetric {
                    metric: "system.disk".to_string(),
                    r#type: DatadogMetricType::Count,
                    interval: None,
                    points: vec![DatadogPoint(1_542_182_955, 16_777_216_f64)],
                    tags: None,
                    host: None,
                    source_type_name: None,
                    device: None,
                    unit: None,
                    metadata: None,
                },
            ],
        };
        let events = send_and_collect(
            addr,
            serde_json::to_string(&dd_metric_request).unwrap(),
            dd_api_key_headers(),
            DD_API_SERIES_V1_PATH,
            rx,
            6,
        )
        .await;

        {
            let mut metric = events[0].as_metric();
            assert_eq!(metric.name(), "dd_gauge");
            assert_eq!(metric.namespace(), None);
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Absolute);
            assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.14 });
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "random_host",
                    "foo" => "bar",
                ),
            );

            assert_eq!(
                events[0].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[1].as_metric();
            assert_eq!(metric.name(), "dd_gauge");
            assert_eq!(metric.namespace(), None);
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 11)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Absolute);
            assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.1415 });
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "random_host",
                    "foo" => "bar",
                ),
            );

            assert_eq!(
                events[1].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[2].as_metric();
            assert_eq!(metric.name(), "dd_rate");
            assert_eq!(metric.namespace(), None);
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Incremental);
            assert_eq!(
                *metric.value(),
                MetricValue::Counter {
                    value: 3.14 * (10_f64)
                }
            );
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "another_random_host",
                    "foo" => "bar:baz",
                ),
            );

            assert_eq!(
                events[2].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[3].as_metric();
            assert_eq!(metric.name(), "dd_count");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 15)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Incremental);
            assert_eq!(
                *metric.value(),
                MetricValue::Counter {
                    value: 16_777_216_f64
                }
            );
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "a_host",
                    "foobar" => TagValue::Bare,
                ),
            );

            metric = events[4].as_metric();
            assert_eq!(metric.name(), "disk.free");
            assert_eq!(metric.namespace(), Some("system"));

            metric = events[5].as_metric();
            assert_eq!(metric.name(), "disk");
            assert_eq!(metric.namespace(), Some("system"));

            assert_eq!(
                events[3].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
        }
    })
    .await;
}

#[tokio::test]
async fn decode_sketches() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut buf = Vec::new();
        let sketch = ddmetric_proto::sketch_payload::Sketch {
            metric: "dd_sketch".to_string(),
            tags: vec![
                "foo:bar".to_string(),
                "foo:baz".to_string(),
                "foobar".to_string(),
            ],
            host: "a_host".to_string(),
            distributions: Vec::new(),
            dogsketches: vec![ddmetric_proto::sketch_payload::sketch::Dogsketch {
                ts: 1_542_182_950,
                cnt: 2,
                min: 16.0,
                max: 31.0,
                avg: 23.5,
                sum: 74.0,
                k: vec![1517, 1559],
                n: vec![1, 1],
            }],
            metadata: Some(ddmetric_proto::Metadata {
                origin: Some(ddmetric_proto::Origin {
                    metric_type: 0,
                    origin_product: 10,
                    origin_category: 11,
                    origin_service: 9,
                }),
            }),
        };

        let sketch_payload = ddmetric_proto::SketchPayload {
            metadata: None,
            sketches: vec![sketch],
        };

        sketch_payload.encode(&mut buf).unwrap();
        let events =
            send_and_collect(addr, buf, dd_api_key_headers(), DD_API_SKETCHES_PATH, rx, 1).await;

        {
            let metric = events[0].as_metric();
            assert_eq!(metric.name(), "dd_sketch");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Incremental);
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "a_host",
                    "foo" => "bar",
                    "foo" => "baz",
                    "foobar" => TagValue::Bare,
                ),
            );
            let s = metric.value();
            assert!(matches!(s, MetricValue::Sketch { .. }));
            if let MetricValue::Sketch {
                sketch: MetricSketch::AgentDDSketch(ddsketch),
            } = s
            {
                assert_eq!(ddsketch.bins().len(), 2);
                assert_eq!(ddsketch.count(), 2);
                assert_eq!(ddsketch.min(), Some(16.0));
                assert_eq!(ddsketch.max(), Some(31.0));
                assert_eq!(ddsketch.sum(), Some(74.0));
                assert_eq!(ddsketch.avg(), Some(23.5));
            }

            assert_eq!(
                events[0].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            let event_origin = &events[0].metadata().datadog_origin_metadata().unwrap();
            assert_eq!(event_origin.product().unwrap(), 10);
            assert_eq!(event_origin.category().unwrap(), 11);
            assert_eq!(event_origin.service().unwrap(), 9);
        }
    })
    .await;
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[tokio::test]
async fn decode_traces() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let headers = dd_api_key_headers();

        let span = ddtrace_proto::Span {
            service: "a_service".to_string(),
            name: "a_name".to_string(),
            resource: "a_resource".to_string(),
            trace_id: 123u64,
            span_id: 456u64,
            parent_id: 789u64,
            start: 1_431_648_000_000_001i64,
            duration: 1_000_000_000i64,
            error: 404i32,
            meta: [("foo".to_string(), "bar".to_string())]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            metrics: [("a_metrics".to_string(), 0.577f64)]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            r#type: "a_type".to_string(),
            ..Default::default()
        };

        let mut buf = Vec::new();

        let chunk = ddtrace_proto::TraceChunk {
            priority: 42i32,
            origin: "an_origin".to_string(),
            dropped_trace: false,
            spans: vec![span],
            tags: [("a".to_string(), "tag".to_string())]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
        };

        let tracer_payload = ddtrace_proto::TracerPayload {
            container_id: "an_id".to_string(),
            language_name: "plop".to_string(),
            language_version: "v33".to_string(),
            tracer_version: "v577".to_string(),
            runtime_id: "123abc".to_string(),
            chunks: vec![chunk],
            env: "env".to_string(),
            tags: [("another".to_string(), "tag".to_string())]
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            hostname: "hostname".to_string(),
            app_version: "v314".to_string(),
            ..Default::default()
        };

        let payload = ddtrace_proto::AgentPayload {
            host_name: "a_hostname".to_string(),
            env: "env".to_string(),
            tracer_payloads: vec![tracer_payload],
            tags: BTreeMap::new(),
            agent_version: "v1.23456".to_string(),
            target_tps: 10f64,
            error_tps: 10f64,
            ..Default::default()
        };

        payload.encode(&mut buf).unwrap();

        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(addr, buf.clone(), headers, DD_API_TRACES_PATH).await
                );
            },
            rx,
            1,
        )
        .await;

        {
            let trace = events[0].as_trace();
            assert_eq!(
                events[0].metadata().trace_layout(),
                Some(TraceLayout::Datadog)
            );
            assert_eq!(
                events[0].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
            let start = Value::from(Utc.timestamp_nanos(1_431_648_000_000_001i64));
            assert_eq!(
                Value::Object(trace.as_map().clone()),
                value!({
                    "host": "a_hostname",
                    "env": "env",
                    "source_type": "datadog_agent",
                    "payload_version": "v2",
                    "agent_version": "v1.23456",
                    "target_tps": 10.0,
                    "error_tps": 10.0,
                    "priority": 42,
                    "origin": "an_origin",
                    "dropped": false,
                    "tags": {
                        "a": "tag",
                        "another": "tag"
                    },
                    "container_id": "an_id",
                    "language_name": "plop",
                    "language_version": "v33",
                    "tracer_version": "v577",
                    "runtime_id": "123abc",
                    "app_version": "v314",
                    "spans": [{
                        "service": "a_service",
                        "name": "a_name",
                        "resource": "a_resource",
                        "trace_id": 123,
                        "span_id": 456,
                        "parent_id": 789,
                        "start": start,
                        "duration": 1_000_000_000,
                        "error": 404,
                        "meta": { "foo": "bar" },
                        "metrics": { "a_metrics": 0.577 },
                        "type": "a_type",
                        "meta_struct": {},
                        "span_links": [],
                        "span_events": []
                    }]
                })
            );
        }
    })
    .await;
}

#[cfg(all(feature = "sinks-vector", feature = "sources-vector"))]
#[tokio::test]
async fn trace_layout_survives_vector_hop_unlike_source_type() {
    trace_init();

    let (_dd_guard, dd_addr) = next_addr();
    let (_relay_guard, relay_addr) = next_addr();
    let (out_rx, out_sink) = basic_sink(10);

    let mut config = Config::builder();
    config.add_source(
        "dd",
        serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            r#"
                address: "{dd_addr}"
                enabled_data_types: ["traces"]
                multiple_outputs: true
            "#
        ))
        .unwrap(),
    );
    config.add_source(
        "relay",
        serde_yaml::from_str::<VectorSourceConfig>(&format!("address: \"{relay_addr}\"")).unwrap(),
    );
    config.add_sink(
        "to_relay",
        &["dd.traces"],
        serde_yaml::from_str::<VectorSinkConfig>(&format!(
            r#"
                address: "http://{relay_addr}"
                batch:
                  max_events: 1
            "#
        ))
        .unwrap(),
    );
    config.add_sink("out", &["relay"], out_sink);

    let (topology, _crash) = start_topology(config.build().unwrap(), false).await;
    wait_for_tcp(dd_addr).await;
    wait_for_tcp(relay_addr).await;

    let body = minimal_v2_trace_body();
    assert_eq!(
        200,
        send_with_path(dd_addr, body, HeaderMap::new(), DD_API_TRACES_PATH).await
    );

    let event = timeout(
        Duration::from_secs(10),
        out_rx.flat_map(into_event_stream).next(),
    )
    .await
    .expect("timed out waiting for relayed trace")
    .expect("relay produced no event");

    assert_eq!(event.metadata().trace_layout(), Some(TraceLayout::Datadog));
    assert_eq!(event.metadata().source_type(), Some("vector"));

    topology.stop().await;
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[tokio::test]
async fn decode_traces_span_links_and_events() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let headers = dd_api_key_headers();
        let mut buf = Vec::new();

        let span = ddtrace_proto::Span {
            service: "a_service".to_string(),
            name: "a_name".to_string(),
            resource: "a_resource".to_string(),
            trace_id: 123u64,
            span_id: 456u64,
            span_links: vec![ddtrace_proto::SpanLink {
                trace_id: u64::MAX,
                trace_id_high: 1u64 << 63,
                span_id: 0xdead_beef_cafe_babe,
                attributes: BTreeMap::from([("link".to_string(), "yes".to_string())]),
                tracestate: "vendor=1".to_string(),
                flags: 1,
            }],
            span_events: vec![ddtrace_proto::SpanEvent {
                time_unix_nano: 1_431_648_000_000_001,
                name: "exception".to_string(),
                attributes: BTreeMap::from([(
                    "exception.message".to_string(),
                    ddtrace_proto::AttributeAnyValue {
                        r#type:
                            ddtrace_proto::attribute_any_value::AttributeAnyValueType::StringValue
                                as i32,
                        string_value: "boom".to_string(),
                        ..Default::default()
                    },
                )]),
            }],
            ..Default::default()
        };

        ddtrace_proto::AgentPayload {
            tracer_payloads: vec![ddtrace_proto::TracerPayload {
                chunks: vec![ddtrace_proto::TraceChunk {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode(&mut buf)
        .unwrap();

        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(addr, buf.clone(), headers, DD_API_TRACES_PATH).await
                );
            },
            rx,
            1,
        )
        .await;

        let event_time = Value::from(Utc.timestamp_nanos(1_431_648_000_000_001i64));
        let start = Value::from(Utc.timestamp_nanos(0));
        assert_eq!(
            Value::Object(events[0].as_trace().as_map().clone()),
            value!({
                "host": "",
                "env": "",
                "source_type": "datadog_agent",
                "payload_version": "v2",
                "agent_version": "",
                "target_tps": 0.0,
                "error_tps": 0.0,
                "priority": 0,
                "origin": "",
                "dropped": false,
                "tags": {},
                "container_id": "",
                "language_name": "",
                "language_version": "",
                "tracer_version": "",
                "runtime_id": "",
                "app_version": "",
                "spans": [{
                    "service": "a_service",
                    "name": "a_name",
                    "resource": "a_resource",
                    "trace_id": 123,
                    "span_id": 456,
                    "parent_id": 0,
                    "start": start,
                    "duration": 0,
                    "error": 0,
                    "meta": {},
                    "metrics": {},
                    "type": "",
                    "meta_struct": {},
                    "span_links": [{
                        "trace_id": "ffffffffffffffff",
                        "trace_id_high": "8000000000000000",
                        "span_id": "deadbeefcafebabe",
                        "attributes": { "link": "yes" },
                        "tracestate": "vendor=1",
                        "flags": 1
                    }],
                    "span_events": [{
                        "time_unix_nano": event_time,
                        "name": "exception",
                        "attributes": { "exception.message": "boom" }
                    }]
                }]
            })
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_empty_tracer_payloads_emits_error() {
    crate::test_util::components::init_test();
    assert_source_error(&COMPONENT_ERROR_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut buf = Vec::new();
        ddtrace_proto::AgentPayload::default()
            .encode(&mut buf)
            .unwrap();

        assert_eq!(
            200,
            send_with_path(addr, buf.clone(), dd_api_key_headers(), DD_API_TRACES_PATH).await
        );

        let events = crate::test_util::collect_ready(rx);
        assert_eq!(events, [] as [vector_lib::event::Event; 0]);

        let metrics = Controller::get().unwrap().capture_metrics();
        let errors = metrics
            .iter()
            .find(|m| m.name() == "component_errors_total")
            .expect("component_errors_total should be present");
        match errors.value() {
            crate::event::metric::MetricValue::Counter { value } => {
                assert!(*value >= 1.0, "expected at least one component error");
            }
            other => panic!("unexpected metric value {other:?}"),
        }
    })
    .await;
}

fn idx_strings(values: &[&str]) -> Vec<String> {
    std::iter::once(String::new())
        .chain(values.iter().map(|value| (*value).to_owned()))
        .collect()
}

fn idx_ref(values: &[&str], value: &str) -> u32 {
    u32::try_from(
        values
            .iter()
            .position(|candidate| *candidate == value)
            .unwrap()
            + 1,
    )
    .unwrap()
}

fn idx_only_agent_payload() -> ddtrace_proto::AgentPayload {
    let names = [
        "an_id",
        "plop",
        "a_service",
        "a_name",
        "a_resource",
        "a_type",
    ];
    ddtrace_proto::AgentPayload {
        host_name: "a_hostname".to_owned(),
        env: "env".to_owned(),
        agent_version: "v1.23456".to_owned(),
        target_tps: 10.0,
        error_tps: 10.0,
        idx_tracer_payloads: vec![ddtrace_proto::idx::TracerPayload {
            strings: idx_strings(&names),
            container_id_ref: idx_ref(&names, "an_id"),
            language_name_ref: idx_ref(&names, "plop"),
            chunks: vec![ddtrace_proto::idx::TraceChunk {
                priority: 42,
                trace_id: ddtrace_proto::idx::join_trace_id(0, 123).to_vec(),
                spans: vec![ddtrace_proto::idx::Span {
                    service_ref: idx_ref(&names, "a_service"),
                    name_ref: idx_ref(&names, "a_name"),
                    resource_ref: idx_ref(&names, "a_resource"),
                    type_ref: idx_ref(&names, "a_type"),
                    span_id: 456,
                    parent_id: 789,
                    start: 1_431_648_000_000_001,
                    duration: 1_000_000_000,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Sends [`idx_only_agent_payload`] to a source configured with the given
/// `traces_layout` and returns the single event it produces.
async fn collect_idx_only_event(traces_layout: &str) -> Event {
    let (sender, recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
    let (_, _, addr, _guard) = source_with_sender(
        sender,
        EventStatus::Delivered,
        true,
        true,
        false,
        true,
        traces_layout,
    )
    .await;

    let mut buf = Vec::new();
    idx_only_agent_payload().encode(&mut buf).unwrap();
    let events = spawn_collect_n(
        async move {
            assert_eq!(
                200,
                send_with_path(addr, buf.clone(), dd_api_key_headers(), DD_API_TRACES_PATH).await
            );
        },
        recv,
        1,
    )
    .await;
    events.into_iter().next().unwrap()
}

#[tokio::test]
async fn decode_traces_idx_native_layout() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let event = collect_idx_only_event("native").await;

        let event = event.as_trace();
        assert_eq!(
            event.metadata().trace_layout(),
            Some(TraceLayout::DatadogIdx)
        );
        let trace = event.as_map();
        assert_eq!(trace.get("payload_version").unwrap(), &Value::from("idx"));
        assert_eq!(trace.get("host").unwrap(), &Value::from("a_hostname"));
        assert_eq!(trace.get("env").unwrap(), &Value::from("env"));
        let span = trace.get("spans").unwrap().as_array().unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(
            span.get("span_id").unwrap(),
            &Value::from("00000000000001c8")
        );
        assert_eq!(span.get("error").unwrap(), &Value::from(false));
    })
    .await;
}

fn legacy_native_agent_payload() -> ddtrace_proto::AgentPayload {
    ddtrace_proto::AgentPayload {
        host_name: "agent-host".to_string(),
        env: "agent-env".to_string(),
        agent_version: "v1.23456".to_string(),
        target_tps: 10.0,
        error_tps: 10.0,
        tags: BTreeMap::from([
            ("agent-only".to_string(), "from-agent".to_string()),
            ("shared".to_string(), "agent-val".to_string()),
        ]),
        tracer_payloads: vec![ddtrace_proto::TracerPayload {
            container_id: "an_id".to_string(),
            language_name: "plop".to_string(),
            language_version: "v33".to_string(),
            tracer_version: "v577".to_string(),
            runtime_id: "123abc".to_string(),
            env: "tracer-env".to_string(),
            hostname: "tracer-host".to_string(),
            app_version: "v314".to_string(),
            tags: BTreeMap::from([
                ("payload-only".to_string(), "from-payload".to_string()),
                ("shared".to_string(), "payload-val".to_string()),
            ]),
            chunks: vec![ddtrace_proto::TraceChunk {
                priority: 2,
                origin: "an_origin".to_string(),
                dropped_trace: false,
                tags: BTreeMap::from([
                    ("chunk-only".to_string(), "from-chunk".to_string()),
                    ("shared".to_string(), "chunk-val".to_string()),
                    ("_dd.p.dm".to_string(), "-4".to_string()),
                ]),
                spans: vec![ddtrace_proto::Span {
                    service: "a_service".to_string(),
                    name: "a_name".to_string(),
                    resource: "a_resource".to_string(),
                    trace_id: 0x2222,
                    span_id: 0x1c8,
                    parent_id: 0,
                    start: 1_431_648_000_000_001,
                    duration: 1_000_000_000,
                    error: 1,
                    r#type: "web".to_string(),
                    meta: BTreeMap::from([
                        ("env".to_string(), "span-env".to_string()),
                        ("version".to_string(), "1.0".to_string()),
                        ("component".to_string(), "http".to_string()),
                        ("span.kind".to_string(), "server".to_string()),
                        ("_dd.p.tid".to_string(), "0000000000001111".to_string()),
                        ("foo".to_string(), "bar".to_string()),
                    ]),
                    metrics: BTreeMap::from([("a_metric".to_string(), 0.5)]),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn decode_legacy_traces_native_layout() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (sender, recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_, _, addr, _guard) = source_with_sender(
            sender,
            EventStatus::Delivered,
            true,
            true,
            false,
            true,
            "native",
        )
        .await;

        let mut buf = Vec::new();
        legacy_native_agent_payload().encode(&mut buf).unwrap();
        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(addr, buf.clone(), dd_api_key_headers(), DD_API_TRACES_PATH)
                        .await
                );
            },
            recv,
            1,
        )
        .await;

        let event = events[0].as_trace();
        assert_eq!(
            event.metadata().trace_layout(),
            Some(TraceLayout::DatadogIdx)
        );
        let trace = event.as_map();
        assert_eq!(trace.get("payload_version").unwrap(), &Value::from("idx"));
        assert_eq!(trace.get("host").unwrap(), &Value::from("agent-host"));
        assert_eq!(trace.get("env").unwrap(), &Value::from("agent-env"));
        assert_eq!(
            trace.get("payload_env").unwrap(),
            &Value::from("tracer-env")
        );
        assert_eq!(
            trace.get("payload_hostname").unwrap(),
            &Value::from("tracer-host")
        );
        assert_eq!(
            trace.get("attributes").unwrap(),
            &value!({ "chunk-only": "from-chunk", shared: "chunk-val" })
        );
        assert_eq!(
            trace.get("payload_attributes").unwrap(),
            &value!({ "payload-only": "from-payload", shared: "payload-val" })
        );
        assert_eq!(
            trace.get("tags").unwrap(),
            &value!({ "agent-only": "from-agent", shared: "agent-val" })
        );
        assert_eq!(trace.get("sampling_mechanism").unwrap(), &Value::from(4));
        assert_eq!(
            trace.get("trace_id").unwrap(),
            &Value::from("00000000000011110000000000002222")
        );
        let span = trace.get("spans").unwrap().as_array().unwrap()[0]
            .as_object()
            .unwrap();
        assert_eq!(
            span.get("span_id").unwrap(),
            &Value::from("00000000000001c8")
        );
        assert_eq!(span.get("error").unwrap(), &Value::from(true));
        assert_eq!(span.get("env").unwrap(), &Value::from("span-env"));
        assert_eq!(span.get("version").unwrap(), &Value::from("1.0"));
        assert_eq!(span.get("component").unwrap(), &Value::from("http"));
        assert_eq!(span.get("kind").unwrap(), &Value::from("server"));
        assert_eq!(
            span.get("attributes").unwrap(),
            &value!({ foo: "bar", a_metric: 0.5 })
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_idx_only_payload() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let event = collect_idx_only_event("legacy").await;

        let start = Value::from(Utc.timestamp_nanos(1_431_648_000_000_001));
        assert_eq!(event.metadata().trace_layout(), Some(TraceLayout::Datadog));
        assert_eq!(
            event.metadata().datadog_api_key().as_deref().unwrap(),
            DD_API_KEY
        );
        assert_eq!(
            Value::Object(event.as_trace().as_map().clone()),
            value!({
                "host": "a_hostname",
                "env": "env",
                "source_type": "datadog_agent",
                "payload_version": "v2",
                "agent_version": "v1.23456",
                "target_tps": 10.0,
                "error_tps": 10.0,
                "priority": 42,
                "origin": "",
                "dropped": false,
                "tags": {},
                "container_id": "an_id",
                "language_name": "plop",
                "language_version": "",
                "tracer_version": "",
                "runtime_id": "",
                "app_version": "",
                "spans": [{
                    "service": "a_service",
                    "name": "a_name",
                    "resource": "a_resource",
                    "trace_id": 123,
                    "span_id": 456,
                    "parent_id": 789,
                    "start": start,
                    "duration": 1_000_000_000,
                    "error": 0,
                    "meta": {},
                    "metrics": {},
                    "type": "a_type",
                    "meta_struct": {},
                    "span_links": [],
                    "span_events": []
                }]
            })
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_legacy_and_idx_payloads() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let names = ["idx-service"];
        let mut buf = Vec::new();
        ddtrace_proto::AgentPayload {
            tracer_payloads: vec![ddtrace_proto::TracerPayload {
                chunks: vec![ddtrace_proto::TraceChunk {
                    spans: vec![ddtrace_proto::Span {
                        service: "legacy-service".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            idx_tracer_payloads: vec![ddtrace_proto::idx::TracerPayload {
                strings: idx_strings(&names),
                chunks: vec![ddtrace_proto::idx::TraceChunk {
                    spans: vec![ddtrace_proto::idx::Span {
                        service_ref: idx_ref(&names, "idx-service"),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode(&mut buf)
        .unwrap();

        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(addr, buf.clone(), dd_api_key_headers(), DD_API_TRACES_PATH)
                        .await
                );
            },
            rx,
            2,
        )
        .await;

        let service = |event: &crate::event::Event| {
            event.as_trace().as_map()["spans"].as_array().unwrap()[0]
                .as_object()
                .unwrap()
                .get("service")
                .unwrap()
                .clone()
        };
        assert_eq!(service(&events[0]), Value::from("legacy-service"));
        assert_eq!(service(&events[1]), Value::from("idx-service"));
        assert_eq!(
            events[0]
                .as_trace()
                .as_map()
                .get("payload_version")
                .unwrap(),
            &Value::from("v2")
        );
        assert_eq!(
            events[1]
                .as_trace()
                .as_map()
                .get("payload_version")
                .unwrap(),
            &Value::from("v2")
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_idx_bad_string_ref_is_rejected() {
    crate::test_util::components::init_test();
    assert_source_error(&COMPONENT_ERROR_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let mut buf = Vec::new();
        ddtrace_proto::AgentPayload {
            idx_tracer_payloads: vec![ddtrace_proto::idx::TracerPayload {
                strings: vec![String::new()],
                chunks: vec![ddtrace_proto::idx::TraceChunk {
                    spans: vec![ddtrace_proto::idx::Span {
                        service_ref: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
        .encode(&mut buf)
        .unwrap();

        assert_eq!(
            422,
            send_with_path(addr, buf.clone(), dd_api_key_headers(), DD_API_TRACES_PATH).await
        );

        let events = crate::test_util::collect_ready(rx);
        assert_eq!(events, [] as [vector_lib::event::Event; 0]);

        let metrics = Controller::get().unwrap().capture_metrics();
        assert!(
            metrics.iter().any(|metric| {
                metric.name() == "component_errors_total"
                    && metric.tag_matches("error_code", "idx_invalid_string_ref")
            }),
            "expected component_errors_total with error_code=idx_invalid_string_ref"
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_idx_expansion_over_limit_is_rejected() {
    crate::test_util::components::init_test();
    assert_source_error(&COMPONENT_ERROR_TAGS, async {
        let (sender, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "{}"
                max_trace_expansion_bytes: 65536
            "#},
            address
        ))
        .unwrap();
        let context = SourceContext::new_test(sender, None);
        tokio::spawn(async move {
            config.build(context).await.unwrap().await.unwrap();
        });
        wait_for_tcp(address).await;

        let resource = "r".repeat(1024);
        let names = [resource.as_str()];
        let span = ddtrace_proto::idx::Span {
            resource_ref: idx_ref(&names, &resource),
            ..Default::default()
        };
        let chunk = ddtrace_proto::idx::TraceChunk {
            spans: vec![span; 32],
            ..Default::default()
        };
        let mut buf = Vec::new();
        ddtrace_proto::AgentPayload {
            idx_tracer_payloads: vec![
                ddtrace_proto::idx::TracerPayload {
                    strings: idx_strings(&names),
                    chunks: vec![chunk],
                    ..Default::default()
                };
                2
            ],
            ..Default::default()
        }
        .encode(&mut buf)
        .unwrap();
        assert!(buf.len() < 65536 / 4);

        assert_eq!(
            422,
            send_with_path(address, buf, dd_api_key_headers(), DD_API_TRACES_PATH).await
        );

        let events = crate::test_util::collect_ready(rx);
        assert_eq!(events, [] as [vector_lib::event::Event; 0]);

        let metrics = Controller::get().unwrap().capture_metrics();
        assert!(
            metrics.iter().any(|metric| {
                metric.name() == "component_errors_total"
                    && metric.tag_matches("error_code", "idx_expansion_limit_exceeded")
            }),
            "expected component_errors_total with error_code=idx_expansion_limit_exceeded"
        );
    })
    .await;
}

fn repeated_chunk_payload(env: String, legacy_chunks: u64, idx_chunks: u64) -> Vec<u8> {
    let mut payload = ddtrace_proto::AgentPayload {
        env,
        ..Default::default()
    };
    if idx_chunks > 0 {
        let names = ["svc"];
        payload.idx_tracer_payloads = vec![ddtrace_proto::idx::TracerPayload {
            strings: idx_strings(&names),
            chunks: (0..idx_chunks)
                .map(|_| ddtrace_proto::idx::TraceChunk {
                    spans: vec![ddtrace_proto::idx::Span {
                        service_ref: idx_ref(&names, "svc"),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }];
    }
    if legacy_chunks > 0 {
        payload.tracer_payloads = vec![ddtrace_proto::TracerPayload {
            chunks: (0..legacy_chunks)
                .map(|_| ddtrace_proto::TraceChunk {
                    spans: vec![ddtrace_proto::Span {
                        service: "svc".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }];
    }
    let mut buf = Vec::new();
    payload.encode(&mut buf).unwrap();
    buf
}

#[tokio::test]
async fn decode_traces_idx_agent_metadata_copies_count_against_the_budget() {
    crate::test_util::components::init_test();
    assert_source_error(&COMPONENT_ERROR_TAGS, async {
        let (sender, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "{}"
                max_trace_expansion_bytes: 262144
            "#},
            address
        ))
        .unwrap();
        let context = SourceContext::new_test(sender, None);
        tokio::spawn(async move {
            config.build(context).await.unwrap().await.unwrap();
        });
        wait_for_tcp(address).await;

        let env = "e".repeat(64 * 1024);
        let idx_body = repeated_chunk_payload(env.clone(), 0, 8);
        assert!(idx_body.len() < 262_144);

        assert_eq!(
            422,
            send_with_path(address, idx_body, dd_api_key_headers(), DD_API_TRACES_PATH).await
        );
        assert_eq!(
            crate::test_util::collect_ready(rx),
            [] as [vector_lib::event::Event; 0]
        );

        let metrics = Controller::get().unwrap().capture_metrics();
        assert!(
            metrics.iter().any(|metric| {
                metric.name() == "component_errors_total"
                    && metric.tag_matches("error_code", "idx_expansion_limit_exceeded")
            }),
            "expected component_errors_total with error_code=idx_expansion_limit_exceeded"
        );
    })
    .await;
}

#[tokio::test]
async fn decode_traces_legacy_agent_metadata_copies_are_not_budgeted() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (sender, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "{}"
                max_trace_expansion_bytes: 262144
            "#},
            address
        ))
        .unwrap();
        let context = SourceContext::new_test(sender, None);
        tokio::spawn(async move {
            config.build(context).await.unwrap().await.unwrap();
        });
        wait_for_tcp(address).await;

        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(
                        address,
                        repeated_chunk_payload("e".repeat(64 * 1024), 8, 0),
                        dd_api_key_headers(),
                        DD_API_TRACES_PATH,
                    )
                    .await
                );
            },
            rx,
            8,
        )
        .await;
        assert_eq!(events.len(), 8);
    })
    .await;
}

#[tokio::test]
async fn decode_traces_mixed_request_budgets_only_idx_agent_metadata_copies() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (sender, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "{}"
                max_trace_expansion_bytes: 262144
            "#},
            address
        ))
        .unwrap();
        let context = SourceContext::new_test(sender, None);
        tokio::spawn(async move {
            config.build(context).await.unwrap().await.unwrap();
        });
        wait_for_tcp(address).await;

        let events = spawn_collect_n(
            async move {
                assert_eq!(
                    200,
                    send_with_path(
                        address,
                        repeated_chunk_payload("e".repeat(64 * 1024), 8, 1),
                        dd_api_key_headers(),
                        DD_API_TRACES_PATH,
                    )
                    .await
                );
            },
            rx,
            9,
        )
        .await;
        assert_eq!(events.len(), 9);
    })
    .await;
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[tokio::test]
async fn split_outputs() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (_, rx_logs, rx_metrics, addr, _guard) =
            source(EventStatus::Delivered, true, true, true, true).await;

        let mut log_event = send_and_collect(
            addr,
            serde_json::to_string(&[LogMsg {
                message: Bytes::from("baz"),
                timestamp: Utc
                    .timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp"),
                hostname: Bytes::from("festeburg"),
                status: Bytes::from("notice"),
                service: Bytes::from("vector"),
                ddsource: Bytes::from("curl"),
                ddtags: Bytes::from("one,two,three"),
            }])
            .unwrap(),
            dd_api_key_headers(),
            DD_API_LOGS_V1_PATH,
            rx_logs.unwrap(),
            1,
        )
        .await;

        let mut headers_for_metric = HeaderMap::new();
        headers_for_metric.insert(
            "dd-api-key",
            "abcdefgh12345678abcdefgh12345678".parse().unwrap(),
        );
        let dd_metric_request = DatadogSeriesRequest {
            series: vec![DatadogSeriesMetric {
                metric: "dd_gauge".to_string(),
                r#type: DatadogMetricType::Gauge,
                interval: None,
                points: vec![
                    DatadogPoint(1_542_182_950, 3.14),
                    DatadogPoint(1_542_182_951, 3.1415),
                ],
                tags: Some(vec!["foo:bar".to_string()]),
                host: Some("random_host".to_string()),
                source_type_name: None,
                device: None,
                unit: None,
                metadata: None,
            }],
        };
        let mut metric_event = send_and_collect(
            addr,
            serde_json::to_string(&dd_metric_request).unwrap(),
            headers_for_metric,
            DD_API_SERIES_V1_PATH,
            rx_metrics.unwrap(),
            1,
        )
        .await;

        {
            let event = metric_event.remove(0);
            let metric = event.as_metric();
            assert_eq!(metric.name(), "dd_gauge");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Absolute);
            assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.14 });
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "random_host",
                    "foo" => "bar",
                ),
            );
            assert_eq!(
                event.metadata().datadog_api_key().as_deref().unwrap(),
                "abcdefgh12345678abcdefgh12345678"
            );
        }

        {
            let event = log_event.remove(0);
            let log = event.as_log();
            assert_eq!(log["message"], "baz".into());
            assert_eq!(
                log["timestamp"],
                Utc.timestamp_opt(789, 0)
                    .single()
                    .expect("invalid timestamp")
                    .into()
            );
            assert_eq!(log["hostname"], "festeburg".into());
            assert_eq!(log["status"], "notice".into());
            assert_eq!(log["service"], "vector".into());
            assert_eq!(log["ddsource"], "curl".into());
            assert_eq!(log["ddtags"], "one,two,three".into());
            assert_eq!(*log.get_source_type().unwrap(), "datadog_agent".into());
            assert_eq!(
                event.metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );
            assert_eq!(
                event.metadata().schema_definition().as_ref(),
                &test_logs_schema_definition()
            );
        }
    })
    .await;
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[test]
fn test_config_outputs_with_disabled_data_types() {
    #[allow(
        clippy::struct_excessive_bools,
        reason = "Restructuring these fixture options is deferred to preserve the existing API. https://github.com/vectordotdev/vector/issues/23659"
    )]
    struct TestCase {
        multiple_outputs: bool,
        disable_logs: bool,
        disable_metrics: bool,
        disable_traces: bool,
        disable_llmobs: bool,
    }

    for TestCase {
        multiple_outputs,
        disable_logs,
        disable_metrics,
        disable_traces,
        disable_llmobs,
    } in [
        TestCase {
            multiple_outputs: true,
            disable_logs: true,
            disable_metrics: true,
            disable_traces: true,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: true,
            disable_logs: true,
            disable_metrics: false,
            disable_traces: false,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: true,
            disable_logs: false,
            disable_metrics: true,
            disable_traces: false,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: true,
            disable_logs: false,
            disable_metrics: false,
            disable_traces: true,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: true,
            disable_logs: true,
            disable_metrics: true,
            disable_traces: false,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: true,
            disable_logs: false,
            disable_metrics: false,
            disable_traces: false,
            disable_llmobs: false,
        },
        TestCase {
            multiple_outputs: false,
            disable_logs: true,
            disable_metrics: true,
            disable_traces: true,
            disable_llmobs: false,
        },
    ] {
        let config = DatadogAgentConfig {
            address: "0.0.0.0:8080".parse().unwrap(),
            tls: None,
            store_api_key: true,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            acknowledgements: SourceAcknowledgementsConfig::default(),
            multiple_outputs,
            enabled_data_types: None,
            disable_logs: Some(disable_logs),
            disable_metrics: Some(disable_metrics),
            disable_traces: Some(disable_traces),
            disable_llmobs: Some(disable_llmobs),
            parse_ddtags: false,
            split_metric_namespace: true,
            log_namespace: Some(false),
            keepalive: KeepaliveConfig::default(),
            send_timeout_secs: None,
            max_trace_expansion_bytes: default_max_trace_expansion_bytes(),
            traces_layout: TracesLayout::Legacy,
        };

        let outputs: Vec<DataType> = config
            .outputs(LogNamespace::Legacy)
            .into_iter()
            .map(|output| output.ty)
            .collect();
        if multiple_outputs {
            assert_eq!(
                outputs.contains(&DataType::Log),
                !disable_logs || !disable_llmobs
            );
            assert_eq!(outputs.contains(&DataType::Trace), !disable_traces);
            assert_eq!(outputs.contains(&DataType::Metric), !disable_metrics);
        } else {
            assert!(outputs.contains(&DataType::all_bits()));
            assert_eq!(outputs.len(), 1);
        }
    }
}

#[test]
fn test_config_outputs_with_enabled_data_types() {
    for (multiple_outputs, enabled_data_types, want) in [
        (true, "[logs]", vec![Some(LOGS)]),
        (true, "[metrics, traces]", vec![Some(METRICS), Some(TRACES)]),
        (true, "[llmobs]", vec![Some(LLMOBS)]),
        (
            true,
            "[traces, apm_stats]",
            vec![Some(TRACES), Some(APM_STATS)],
        ),
        (true, "[apm_stats]", vec![Some(APM_STATS)]),
        (
            true,
            "null",
            vec![Some(LOGS), Some(METRICS), Some(TRACES), Some(LLMOBS)],
        ),
        (false, "[traces]", vec![None]),
        (false, "[apm_stats]", vec![None]),
    ] {
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "0.0.0.0:8080"
                multiple_outputs: {}
                enabled_data_types: {}
            "#},
            multiple_outputs, enabled_data_types,
        ))
        .unwrap();

        let outputs = config.outputs(LogNamespace::Legacy);
        let ports: Vec<_> = outputs
            .iter()
            .map(|output| output.port.as_deref())
            .collect();
        assert_eq!(ports, want, "{enabled_data_types}");
    }
}

#[test]
fn test_config_outputs_with_enabled_and_disabled_data_types() {
    for (disable_option, want) in [
        ("disable_traces: true", vec![Some(LOGS)]),
        ("disable_traces: false", vec![Some(LOGS), Some(TRACES)]),
        ("disable_metrics: true", vec![Some(LOGS), Some(TRACES)]),
    ] {
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "0.0.0.0:8080"
                multiple_outputs: true
                enabled_data_types: [logs, traces]
                {}
            "#},
            disable_option,
        ))
        .unwrap();

        let outputs = config.outputs(LogNamespace::Legacy);
        let ports: Vec<_> = outputs
            .iter()
            .map(|output| output.port.as_deref())
            .collect();
        assert_eq!(ports, want, "{disable_option}");
    }
}

#[tokio::test]
async fn enabled_data_types_rejects_requests_for_other_data_types() {
    let (sender, _recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
    let (_guard, address) = next_addr();
    let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
        indoc! { r#"
            address: "{}"
            enabled_data_types: ["traces"]
        "#},
        address,
    ))
    .unwrap();
    let source = config
        .build(SourceContext::new_test(sender, None))
        .await
        .unwrap();
    tokio::spawn(source);
    wait_for_tcp(address).await;

    assert_eq!(
        404,
        send_with_path(address, "[]", HeaderMap::new(), DD_API_LOGS_V2_PATH).await
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn test_config_outputs() {
    struct TestCase {
        decoding: DeserializerConfig,
        multiple_outputs: bool,
        want: HashMap<Option<&'static str>, Option<schema::Definition>>,
    }

    for (
        title,
        TestCase {
            decoding,
            multiple_outputs,
            want,
        },
    ) in [
        (
            "default decoding",
            TestCase {
                decoding: default_decoding(),
                multiple_outputs: false,
                want: HashMap::from([(
                    None,
                    Some(
                        schema::Definition::empty_legacy_namespace()
                            .with_event_field(
                                &owned_value_path!("message"),
                                Kind::bytes(),
                                Some("message"),
                            )
                            .with_event_field(
                                &owned_value_path!("status"),
                                Kind::bytes(),
                                Some("severity"),
                            )
                            .with_event_field(
                                &owned_value_path!("timestamp"),
                                Kind::timestamp(),
                                Some("timestamp"),
                            )
                            .with_event_field(
                                &owned_value_path!("hostname"),
                                Kind::bytes(),
                                Some("host"),
                            )
                            .with_event_field(
                                &owned_value_path!("service"),
                                Kind::bytes(),
                                Some("service"),
                            )
                            .with_event_field(
                                &owned_value_path!("ddsource"),
                                Kind::bytes(),
                                Some("source"),
                            )
                            .with_event_field(
                                &owned_value_path!("ddtags"),
                                Kind::bytes(),
                                Some("tags"),
                            )
                            .with_event_field(
                                &owned_value_path!("source_type"),
                                Kind::bytes(),
                                None,
                            ),
                    ),
                )]),
            },
        ),
        (
            "bytes / single output",
            TestCase {
                decoding: DeserializerConfig::Bytes,
                multiple_outputs: false,
                want: HashMap::from([(
                    None,
                    Some(
                        schema::Definition::empty_legacy_namespace()
                            .with_event_field(
                                &owned_value_path!("message"),
                                Kind::bytes(),
                                Some("message"),
                            )
                            .with_event_field(
                                &owned_value_path!("status"),
                                Kind::bytes(),
                                Some("severity"),
                            )
                            .with_event_field(
                                &owned_value_path!("timestamp"),
                                Kind::timestamp(),
                                Some("timestamp"),
                            )
                            .with_event_field(
                                &owned_value_path!("hostname"),
                                Kind::bytes(),
                                Some("host"),
                            )
                            .with_event_field(
                                &owned_value_path!("service"),
                                Kind::bytes(),
                                Some("service"),
                            )
                            .with_event_field(
                                &owned_value_path!("ddsource"),
                                Kind::bytes(),
                                Some("source"),
                            )
                            .with_event_field(
                                &owned_value_path!("ddtags"),
                                Kind::bytes(),
                                Some("tags"),
                            )
                            .with_event_field(
                                &owned_value_path!("source_type"),
                                Kind::bytes(),
                                None,
                            ),
                    ),
                )]),
            },
        ),
        (
            "bytes / multiple output",
            TestCase {
                decoding: DeserializerConfig::Bytes,
                multiple_outputs: true,
                want: HashMap::from([
                    (
                        Some(LOGS),
                        Some(
                            schema::Definition::empty_legacy_namespace()
                                .with_event_field(
                                    &owned_value_path!("message"),
                                    Kind::bytes(),
                                    Some("message"),
                                )
                                .with_event_field(
                                    &owned_value_path!("status"),
                                    Kind::bytes(),
                                    Some("severity"),
                                )
                                .with_event_field(
                                    &owned_value_path!("timestamp"),
                                    Kind::timestamp(),
                                    Some("timestamp"),
                                )
                                .with_event_field(
                                    &owned_value_path!("hostname"),
                                    Kind::bytes(),
                                    Some("host"),
                                )
                                .with_event_field(
                                    &owned_value_path!("service"),
                                    Kind::bytes(),
                                    Some("service"),
                                )
                                .with_event_field(
                                    &owned_value_path!("ddsource"),
                                    Kind::bytes(),
                                    Some("source"),
                                )
                                .with_event_field(
                                    &owned_value_path!("ddtags"),
                                    Kind::bytes(),
                                    Some("tags"),
                                )
                                .with_event_field(
                                    &owned_value_path!("source_type"),
                                    Kind::bytes(),
                                    None,
                                ),
                        ),
                    ),
                    (Some(METRICS), None),
                    (Some(TRACES), None),
                ]),
            },
        ),
        (
            "json / single output",
            TestCase {
                decoding: DeserializerConfig::Json(JsonDeserializerConfig::default()),
                multiple_outputs: false,
                want: HashMap::from([(
                    None,
                    Some(
                        schema::Definition::empty_legacy_namespace()
                            .with_event_field(
                                &owned_value_path!("timestamp"),
                                Kind::json().or_timestamp(),
                                None,
                            )
                            .with_event_field(&owned_value_path!("source_type"), Kind::json(), None)
                            .with_event_field(&owned_value_path!("ddsource"), Kind::json(), None)
                            .with_event_field(&owned_value_path!("ddtags"), Kind::json(), None)
                            .with_event_field(&owned_value_path!("hostname"), Kind::json(), None)
                            .with_event_field(&owned_value_path!("service"), Kind::json(), None)
                            .with_event_field(&owned_value_path!("status"), Kind::json(), None)
                            .unknown_fields(Kind::json()),
                    ),
                )]),
            },
        ),
        (
            "json / multiple output",
            TestCase {
                decoding: DeserializerConfig::Json(JsonDeserializerConfig::default()),
                multiple_outputs: true,
                want: HashMap::from([
                    (
                        Some(LOGS),
                        Some(
                            schema::Definition::empty_legacy_namespace()
                                .with_event_field(
                                    &owned_value_path!("timestamp"),
                                    Kind::json().or_timestamp(),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("source_type"),
                                    Kind::json(),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("ddsource"),
                                    Kind::json(),
                                    None,
                                )
                                .with_event_field(&owned_value_path!("ddtags"), Kind::json(), None)
                                .with_event_field(
                                    &owned_value_path!("hostname"),
                                    Kind::json(),
                                    None,
                                )
                                .with_event_field(&owned_value_path!("service"), Kind::json(), None)
                                .with_event_field(&owned_value_path!("status"), Kind::json(), None)
                                .unknown_fields(Kind::json()),
                        ),
                    ),
                    (Some(METRICS), None),
                    (Some(TRACES), None),
                ]),
            },
        ),
        #[cfg(feature = "codecs-syslog")]
        (
            "syslog / single output",
            TestCase {
                decoding: DeserializerConfig::Syslog(SyslogDeserializerConfig::default()),
                multiple_outputs: false,
                want: HashMap::from([(
                    None,
                    Some(
                        schema::Definition::empty_legacy_namespace()
                            .with_event_field(
                                &owned_value_path!("message"),
                                Kind::bytes(),
                                Some("message"),
                            )
                            .with_event_field(
                                &owned_value_path!("timestamp"),
                                Kind::timestamp(),
                                Some("timestamp"),
                            )
                            .with_event_field(
                                &owned_value_path!("hostname"),
                                Kind::bytes(),
                                Some("host"),
                            )
                            .optional_field(
                                &owned_value_path!("severity"),
                                Kind::bytes(),
                                Some("severity"),
                            )
                            .optional_field(&owned_value_path!("facility"), Kind::bytes(), None)
                            .optional_field(&owned_value_path!("version"), Kind::integer(), None)
                            .optional_field(
                                &owned_value_path!("appname"),
                                Kind::bytes(),
                                Some("service"),
                            )
                            .optional_field(&owned_value_path!("msgid"), Kind::bytes(), None)
                            .optional_field(
                                &owned_value_path!("procid"),
                                Kind::integer().or_bytes(),
                                None,
                            )
                            .with_event_field(
                                &owned_value_path!("source_type"),
                                Kind::bytes().or_object(Collection::from_unknown(Kind::bytes())),
                                None,
                            )
                            .with_event_field(
                                &owned_value_path!("ddsource"),
                                Kind::bytes().or_object(Collection::from_unknown(Kind::bytes())),
                                None,
                            )
                            .with_event_field(
                                &owned_value_path!("ddtags"),
                                Kind::bytes().or_object(Collection::from_unknown(Kind::bytes())),
                                None,
                            )
                            .with_event_field(
                                &owned_value_path!("service"),
                                Kind::bytes().or_object(Collection::from_unknown(Kind::bytes())),
                                None,
                            )
                            .with_event_field(
                                &owned_value_path!("status"),
                                Kind::bytes().or_object(Collection::from_unknown(Kind::bytes())),
                                None,
                            )
                            .unknown_fields(Kind::object(
                                vrl::value::kind::Collection::from_unknown(Kind::bytes()),
                            )),
                    ),
                )]),
            },
        ),
        #[cfg(feature = "codecs-syslog")]
        (
            "syslog / multiple output",
            TestCase {
                decoding: DeserializerConfig::Syslog(SyslogDeserializerConfig::default()),
                multiple_outputs: true,
                want: HashMap::from([
                    (
                        Some(LOGS),
                        Some(
                            schema::Definition::empty_legacy_namespace()
                                .with_event_field(
                                    &owned_value_path!("message"),
                                    Kind::bytes(),
                                    Some("message"),
                                )
                                .with_event_field(
                                    &owned_value_path!("timestamp"),
                                    Kind::timestamp(),
                                    Some("timestamp"),
                                )
                                .with_event_field(
                                    &owned_value_path!("hostname"),
                                    Kind::bytes(),
                                    Some("host"),
                                )
                                .optional_field(
                                    &owned_value_path!("severity"),
                                    Kind::bytes(),
                                    Some("severity"),
                                )
                                .optional_field(&owned_value_path!("facility"), Kind::bytes(), None)
                                .optional_field(
                                    &owned_value_path!("version"),
                                    Kind::integer(),
                                    None,
                                )
                                .optional_field(
                                    &owned_value_path!("appname"),
                                    Kind::bytes(),
                                    Some("service"),
                                )
                                .optional_field(&owned_value_path!("msgid"), Kind::bytes(), None)
                                .optional_field(
                                    &owned_value_path!("procid"),
                                    Kind::integer().or_bytes(),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("source_type"),
                                    Kind::bytes()
                                        .or_object(Collection::from_unknown(Kind::bytes())),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("ddsource"),
                                    Kind::bytes()
                                        .or_object(Collection::from_unknown(Kind::bytes())),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("ddtags"),
                                    Kind::bytes()
                                        .or_object(Collection::from_unknown(Kind::bytes())),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("service"),
                                    Kind::bytes()
                                        .or_object(Collection::from_unknown(Kind::bytes())),
                                    None,
                                )
                                .with_event_field(
                                    &owned_value_path!("status"),
                                    Kind::bytes()
                                        .or_object(Collection::from_unknown(Kind::bytes())),
                                    None,
                                )
                                .unknown_fields(Kind::object(
                                    vrl::value::kind::Collection::from_unknown(Kind::bytes()),
                                )),
                        ),
                    ),
                    (Some(METRICS), None),
                    (Some(TRACES), None),
                ]),
            },
        ),
    ] {
        let config = DatadogAgentConfig {
            address: "0.0.0.0:8080".parse().unwrap(),
            tls: None,
            store_api_key: true,
            framing: default_framing_message_based(),
            decoding,
            acknowledgements: SourceAcknowledgementsConfig::default(),
            multiple_outputs,
            enabled_data_types: None,
            disable_logs: None,
            disable_metrics: None,
            disable_traces: None,
            disable_llmobs: None,
            parse_ddtags: false,
            split_metric_namespace: true,
            log_namespace: Some(false),
            keepalive: KeepaliveConfig::default(),
            send_timeout_secs: None,
            max_trace_expansion_bytes: default_max_trace_expansion_bytes(),
            traces_layout: TracesLayout::Legacy,
        };

        let mut outputs = config
            .outputs(LogNamespace::Legacy)
            .into_iter()
            .map(|output| (output.port.clone(), output.schema_definition(true)))
            .collect::<HashMap<_, _>>();

        for (name, want) in want {
            let got = outputs
                .remove(&name.map(ToOwned::to_owned))
                .expect("output exists");

            assert_eq!(got, want, "{title}");
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[tokio::test]
async fn decode_series_endpoint_v2() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let series = vec![
            ddmetric_proto::metric_payload::MetricSeries {
                resources: vec![ddmetric_proto::metric_payload::Resource {
                    r#type: "host".to_string(),
                    name: "random_host".to_string(),
                }],
                metric: "namespace.dd_gauge".to_string(),
                tags: vec!["foo:bar".to_string()],
                points: vec![
                    ddmetric_proto::metric_payload::MetricPoint {
                        value: 3.14,
                        timestamp: 1_542_182_950,
                    },
                    ddmetric_proto::metric_payload::MetricPoint {
                        value: 3.1415,
                        timestamp: 1_542_182_951,
                    },
                ],
                r#type: ddmetric_proto::metric_payload::MetricType::Gauge as i32,
                unit: String::new(),
                source_type_name: "a_random_source_type_name".to_string(),
                interval: 10, // Dogstatsd sets Gauge interval to 10 by default
                metadata: None,
            },
            ddmetric_proto::metric_payload::MetricSeries {
                resources: vec![ddmetric_proto::metric_payload::Resource {
                    r#type: "host".to_string(),
                    name: "another_random_host".to_string(),
                }],
                metric: "another_namespace.dd_rate".to_string(),
                tags: vec!["foo:bar:baz".to_string(), "foo:bizbaz".to_string()],
                points: vec![ddmetric_proto::metric_payload::MetricPoint {
                    value: 3.14,
                    timestamp: 1_542_182_950,
                }],
                r#type: ddmetric_proto::metric_payload::MetricType::Rate as i32,
                unit: String::new(),
                source_type_name: "another_random_source_type_name".to_string(),
                interval: 10,
                metadata: None,
            },
            ddmetric_proto::metric_payload::MetricSeries {
                resources: vec![ddmetric_proto::metric_payload::Resource {
                    r#type: "host".to_string(),
                    name: "a_host".to_string(),
                }],
                metric: "dd_count".to_string(),
                tags: vec!["foobar".to_string()],
                points: vec![ddmetric_proto::metric_payload::MetricPoint {
                    value: 16_777_216_f64,
                    timestamp: 1_542_182_955,
                }],
                r#type: ddmetric_proto::metric_payload::MetricType::Count as i32,
                unit: String::new(),
                source_type_name: "a_very_random_source_type_name".to_string(),
                interval: 0,
                metadata: Some(ddmetric_proto::Metadata {
                    origin: Some(ddmetric_proto::Origin {
                        metric_type: 9,
                        origin_product: 10,
                        origin_category: 10,
                        origin_service: 42,
                    }),
                }),
            },
        ];

        let series_payload = ddmetric_proto::MetricPayload { series };

        let mut buf = Vec::new();
        series_payload.encode(&mut buf).unwrap();
        let events = send_and_collect(
            addr,
            buf,
            dd_api_key_headers(),
            DD_API_SERIES_V2_PATH,
            rx,
            4,
        )
        .await;

        {
            let mut metric = events[0].as_metric();
            assert_eq!(metric.name(), "dd_gauge");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Absolute);
            assert_eq!(
                metric
                    .interval_ms()
                    .expect("should have set interval")
                    .get(),
                10000
            );
            assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.14 });
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "random_host",
                    "foo" => "bar",
                    "source_type_name" => "a_random_source_type_name",
                ),
            );
            assert_eq!(metric.namespace(), Some("namespace"));

            assert_eq!(
                events[0].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[1].as_metric();
            assert_eq!(metric.name(), "dd_gauge");
            assert_eq!(
                metric.timestamp(),
                Some(Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 11).unwrap())
            );
            assert_eq!(metric.kind(), MetricKind::Absolute);
            assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.1415 });
            assert_eq!(
                metric
                    .interval_ms()
                    .expect("should have set interval")
                    .get(),
                10000
            );
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "random_host",
                    "foo" => "bar",
                    "source_type_name" => "a_random_source_type_name",
                ),
            );
            assert_eq!(metric.namespace(), Some("namespace"));

            assert_eq!(
                events[1].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[2].as_metric();
            assert_eq!(metric.name(), "dd_rate");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 10)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Incremental);
            assert_eq!(
                *metric.value(),
                MetricValue::Counter {
                    value: 3.14 * (10_f64)
                }
            );
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "another_random_host",
                    "foo" => "bar:baz",
                    "foo" => "bizbaz",
                    "source_type_name" => "another_random_source_type_name",
                ),
            );
            assert_eq!(metric.namespace(), Some("another_namespace"));

            assert_eq!(
                events[2].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            metric = events[3].as_metric();
            assert_eq!(metric.name(), "dd_count");
            assert_eq!(
                metric.timestamp(),
                Some(
                    Utc.with_ymd_and_hms(2018, 11, 14, 8, 9, 15)
                        .single()
                        .expect("invalid timestamp")
                )
            );
            assert_eq!(metric.kind(), MetricKind::Incremental);
            assert_eq!(
                *metric.value(),
                MetricValue::Counter {
                    value: 16_777_216_f64
                }
            );
            assert_tags(
                metric,
                metric_tags!(
                    "host" => "a_host",
                    "foobar" => TagValue::Bare,
                    "source_type_name" => "a_very_random_source_type_name",
                ),
            );
            assert_eq!(metric.namespace(), None);

            assert_eq!(
                events[3].metadata().datadog_api_key().as_deref().unwrap(),
                DD_API_KEY
            );

            assert_eq!(
                events[3]
                    .metadata()
                    .datadog_origin_metadata()
                    .unwrap()
                    .product()
                    .unwrap(),
                10
            );
            assert_eq!(
                events[3]
                    .metadata()
                    .datadog_origin_metadata()
                    .unwrap()
                    .category()
                    .unwrap(),
                10
            );
            assert_eq!(
                events[3]
                    .metadata()
                    .datadog_origin_metadata()
                    .unwrap()
                    .service()
                    .unwrap(),
                42
            );
            assert_eq!(
                events[3]
                    .metadata()
                    .datadog_origin_metadata()
                    .unwrap()
                    .metric_type(),
                Some(9)
            );
        }
    })
    .await;
}

#[test]
fn decode_series_v2_rejects_excessive_unit_event_expansion() {
    let point = ddmetric_proto::metric_payload::MetricPoint {
        value: 1.0,
        timestamp: 1_542_182_950,
    };
    let payload = ddmetric_proto::MetricPayload {
        series: vec![ddmetric_proto::metric_payload::MetricSeries {
            metric: "unit.expansion".to_string(),
            points: vec![point; 16_385],
            r#type: ddmetric_proto::metric_payload::MetricType::Gauge as i32,
            unit: "u".repeat(1024),
            ..Default::default()
        }],
    };
    let mut body = Vec::new();
    payload.encode(&mut body).unwrap();

    assert!(super::metrics::decode_ddseries_v2(Bytes::from(body), &None, false).is_err());
}

#[tokio::test]
async fn decode_series_v1_rejects_excessive_unit_event_expansion() {
    let (rx, _, _, addr, _guard) = source(EventStatus::Delivered, true, true, false, true).await;
    let request = DatadogSeriesRequest {
        series: vec![DatadogSeriesMetric {
            metric: "unit.expansion".to_string(),
            r#type: DatadogMetricType::Gauge,
            interval: None,
            points: vec![DatadogPoint(1_542_182_950, 1.0); 16_385],
            tags: None,
            host: None,
            source_type_name: None,
            device: None,
            unit: Some("u".repeat(1024)),
            metadata: None,
        }],
    };

    assert_eq!(
        422,
        send_with_path(
            addr,
            serde_json::to_vec(&request).unwrap(),
            dd_api_key_headers(),
            DD_API_SERIES_V1_PATH,
        )
        .await
    );
    assert_eq!(
        crate::test_util::collect_ready(rx),
        [] as [vector_lib::event::Event; 0]
    );
}

#[tokio::test]
async fn decode_series_v1_skips_unit_materialization_for_zero_point_series() {
    let (rx, _, _, addr, _guard) = source(EventStatus::Delivered, true, true, false, true).await;
    let request = DatadogSeriesRequest {
        series: vec![DatadogSeriesMetric {
            metric: "empty".to_string(),
            r#type: DatadogMetricType::Gauge,
            interval: None,
            points: Vec::new(),
            tags: None,
            host: None,
            source_type_name: None,
            device: None,
            unit: Some("u".repeat(1024 * 1024)),
            metadata: None,
        }],
    };

    assert_eq!(
        200,
        send_with_path(
            addr,
            serde_json::to_vec(&request).unwrap(),
            dd_api_key_headers(),
            DD_API_SERIES_V1_PATH,
        )
        .await
    );
    assert_eq!(
        crate::test_util::collect_ready(rx),
        [] as [vector_lib::event::Event; 0]
    );
}

fn v3_string_dictionary(values: &[&str]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| {
            let mut encoded = Vec::new();
            encode_v3_varint(value.len() as u64, &mut encoded);
            encoded.extend_from_slice(value.as_bytes());
            encoded
        })
        .collect()
}

fn encode_v3_varint(mut value: u64, encoded: &mut Vec<u8>) {
    while value >= 0x80 {
        encoded.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
        value >>= 7;
    }
    encoded.push(u8::try_from(value).unwrap());
}

fn encode_v3_length_delimited(field: u8, value: &[u8], encoded: &mut Vec<u8>) {
    encode_v3_varint((u64::from(field) << 3) | 2, encoded);
    encode_v3_varint(value.len() as u64, encoded);
    encoded.extend_from_slice(value);
}

fn minimal_v3_metric_data() -> ddmetric_v3_proto::MetricData {
    ddmetric_v3_proto::MetricData {
        dict_name_str: v3_string_dictionary(&["metric"]),
        dict_tag_str: Vec::new(),
        dict_tagsets: Vec::new(),
        dict_resource_str: Vec::new(),
        dict_resource_len: Vec::new(),
        dict_resource_type: Vec::new(),
        dict_resource_name: Vec::new(),
        dict_source_type_name: Vec::new(),
        dict_origin_info: Vec::new(),
        dict_unit_str: Vec::new(),
        types: vec![3 | 0x30],
        name_refs: vec![1],
        tagset_refs: vec![0],
        resources_refs: vec![0],
        intervals: vec![0],
        num_points: vec![1],
        source_type_name_refs: vec![0],
        origin_info_refs: vec![0],
        unit_refs: Vec::new(),
        timestamps: vec![1],
        vals_sint64: Vec::new(),
        vals_float32: Vec::new(),
        vals_float64: vec![1.0],
        sketch_num_bins: Vec::new(),
        sketch_bin_keys: Vec::new(),
        sketch_bin_cnts: Vec::new(),
    }
}

#[test]
fn decode_v3_rejects_point_count_larger_than_columns() {
    let mut data = minimal_v3_metric_data();
    data.num_points[0] = u64::MAX;

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_negative_origin_values() {
    let mut data = minimal_v3_metric_data();
    data.dict_origin_info = vec![-1, 0, 0];
    data.origin_info_refs[0] = 1;

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_timestamp_outside_chrono_range() {
    let mut data = minimal_v3_metric_data();
    data.timestamps[0] = i64::MAX;

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_interval_millisecond_overflow() {
    let mut data = minimal_v3_metric_data();
    data.intervals[0] = u64::from(u32::MAX / 1000 + 1);

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_tagset_expansion() {
    let mut data = minimal_v3_metric_data();
    data.dict_tag_str = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.dict_tagsets = vec![1, 1];
    for previous_tagset in 1..=5 {
        data.dict_tagsets
            .extend([2, -i64::from(previous_tagset), 0]);
    }
    data.tagset_refs[0] = 6;

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_series_tag_cloning() {
    let mut data = minimal_v3_metric_data();
    data.dict_tag_str = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.dict_tagsets = vec![1, 1];
    data.types = vec![3 | 0x30; 17];
    data.name_refs = std::iter::once(1)
        .chain(std::iter::repeat_n(0, 16))
        .collect();
    data.tagset_refs = std::iter::once(1)
        .chain(std::iter::repeat_n(0, 16))
        .collect();
    data.resources_refs = vec![0; 17];
    data.intervals = vec![0; 17];
    data.num_points = vec![0; 17];
    data.source_type_name_refs = vec![0; 17];
    data.origin_info_refs = vec![0; 17];
    data.timestamps.clear();
    data.vals_float64.clear();

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_point_tag_cloning() {
    let mut data = minimal_v3_metric_data();
    data.dict_tag_str = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.dict_tagsets = vec![1, 1];
    data.tagset_refs[0] = 1;
    data.num_points[0] = 17;
    data.timestamps = vec![1; 17];
    data.vals_float64 = vec![1.0; 17];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_accounts_for_metric_tag_entry_storage() {
    let data = minimal_v3_metric_data();
    let metadata = ddmetric_v3_proto::Metadata {
        tags: (0..200_000).map(|index| format!("t{index}")).collect(),
        resources: Vec::new(),
    };

    assert!(super::metrics::decode_v3_metric_data(&data, Some(&metadata)).is_err());
}

#[test]
fn decode_v3_rejects_excessive_event_expansion() {
    let mut data = minimal_v3_metric_data();
    data.num_points[0] = 1_000_000;
    data.timestamps = vec![0; 1_000_000];
    data.vals_float64 = vec![0.0; 1_000_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_source_type_event_expansion() {
    let mut data = minimal_v3_metric_data();
    data.dict_source_type_name = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.source_type_name_refs[0] = 1;
    data.num_points[0] = 17;
    data.timestamps = vec![1; 17];
    data.vals_float64 = vec![1.0; 17];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_unit_clone_before_allocation() {
    let mut data = minimal_v3_metric_data();
    data.dict_unit_str = v3_string_dictionary(&[&"x".repeat(7 * 1024 * 1024)]);
    data.types[0] |= 0x200;
    data.unit_refs = vec![1];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_dictionary_string_cloning() {
    let mut data = minimal_v3_metric_data();
    data.dict_name_str = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.types = vec![3 | 0x30; 17];
    data.name_refs = std::iter::once(1)
        .chain(std::iter::repeat_n(0, 16))
        .collect();
    data.tagset_refs = vec![0; 17];
    data.resources_refs = vec![0; 17];
    data.intervals = vec![0; 17];
    data.num_points = vec![0; 17];
    data.source_type_name_refs = vec![0; 17];
    data.origin_info_refs = vec![0; 17];
    data.timestamps.clear();
    data.vals_float64.clear();

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_empty_string_entries() {
    let mut data = minimal_v3_metric_data();
    data.dict_name_str = vec![0; 700_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_accumulates_string_dictionary_expansion_across_fields() {
    let mut data = minimal_v3_metric_data();
    data.dict_name_str = vec![0; 300_000];
    data.dict_tag_str = vec![0; 300_000];
    data.dict_unit_str = vec![0; 300_000];
    data.dict_resource_str = vec![0; 300_000];
    data.dict_source_type_name = vec![0; 300_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_empty_tagsets() {
    let mut data = minimal_v3_metric_data();
    data.dict_tagsets = vec![0; 700_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_tagset_bookkeeping_before_allocation() {
    let mut data = minimal_v3_metric_data();
    data.dict_tagsets = vec![0; 450_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_resource_bookkeeping_before_allocation() {
    let mut data = minimal_v3_metric_data();
    data.dict_resource_len = vec![0; 450_000];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_excessive_resource_expansion() {
    let mut data = minimal_v3_metric_data();
    data.dict_resource_str = v3_string_dictionary(&[&"x".repeat(1024 * 1024)]);
    data.dict_resource_len = vec![1; 17];
    data.dict_resource_type = vec![1; 17];
    data.dict_resource_name = vec![0; 17];

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_deduplicates_metadata_tags() {
    let data = minimal_v3_metric_data();
    let metadata = ddmetric_v3_proto::Metadata {
        tags: vec!["team:core".to_string(); 10_000],
        resources: Vec::new(),
    };

    let series = super::metrics::decode_v3_metric_data(&data, Some(&metadata)).unwrap();
    assert_eq!(series[0].tags, ["team:core"]);
}

#[test]
fn decode_v3_accepts_many_distinct_metadata_tags() {
    let data = minimal_v3_metric_data();
    let metadata = ddmetric_v3_proto::Metadata {
        tags: (0..10_000).map(|index| format!("tag:{index}")).collect(),
        resources: Vec::new(),
    };

    let series = super::metrics::decode_v3_metric_data(&data, Some(&metadata)).unwrap();
    assert_eq!(series[0].tags.len(), 10_000);
}

#[test]
fn decode_v3_accounts_for_metadata_tag_deduplication() {
    let mut data = minimal_v3_metric_data();
    data.num_points[0] = 0;
    data.timestamps.clear();
    data.vals_float64.clear();
    let metadata = ddmetric_v3_proto::Metadata {
        tags: (0..250_000).map(|index| format!("tag:{index}")).collect(),
        resources: Vec::new(),
    };

    assert!(super::metrics::decode_v3_metric_data(&data, Some(&metadata)).is_err());
}

#[test]
fn decode_v3_shares_budget_across_expansion_categories() {
    let mut data = minimal_v3_metric_data();
    data.num_points[0] = 0;
    data.timestamps.clear();
    data.vals_float64.clear();
    data.dict_tagsets = vec![0; 200_000];
    data.dict_resource_len = vec![0; 200_000];
    let metadata = ddmetric_v3_proto::Metadata {
        tags: vec![String::new(); 200_000],
        resources: Vec::new(),
    };

    assert!(super::metrics::decode_v3_metric_data(&data, Some(&metadata)).is_err());
}

#[test]
fn decode_v3_skips_tag_expansion_for_zero_point_series() {
    let mut data = minimal_v3_metric_data();
    data.num_points[0] = 0;
    data.timestamps.clear();
    data.vals_float64.clear();
    let payload = ddmetric_v3_proto::Payload {
        metadata: Some(ddmetric_v3_proto::Metadata {
            tags: (0..100_000).map(|index| format!("tag:{index}")).collect(),
            resources: Vec::new(),
        }),
        metric_data: Some(data),
    };
    let mut body = Vec::new();
    payload.encode(&mut body).unwrap();

    let events = super::metrics::decode_ddseries_v3(Bytes::from(body), &None, false).unwrap();

    assert_eq!(events, [] as [vector_lib::event::Event; 0]);
}

#[test]
fn decode_v3_rejects_excessive_metadata_string_entries_before_decode() {
    let metadata_entry_count = 16 * 1024 * 1024 / std::mem::size_of::<String>() + 1;
    let mut metadata = Vec::with_capacity(metadata_entry_count * 2);
    for _ in 0..metadata_entry_count {
        metadata.extend([0x0a, 0x00]);
    }
    let mut payload = Vec::new();
    encode_v3_length_delimited(2, &metadata, &mut payload);

    assert!(super::metrics::decode_ddseries_v3(Bytes::from(payload), &None, false).is_err());
}

#[test]
fn decode_v3_accumulates_metadata_allocations_across_fields() {
    let metadata_entry_count = 16 * 1024 * 1024 / std::mem::size_of::<String>() / 2 + 1;
    let mut metadata = Vec::with_capacity(metadata_entry_count * 2);
    for _ in 0..metadata_entry_count {
        metadata.extend([0x0a, 0x00]);
    }
    let mut payload = Vec::new();
    encode_v3_length_delimited(2, &metadata, &mut payload);
    encode_v3_length_delimited(2, &metadata, &mut payload);

    assert!(super::metrics::decode_ddseries_v3(Bytes::from(payload), &None, false).is_err());
}

#[test]
fn decode_v3_rejects_excessive_numeric_columns_before_decode() {
    let entry_count = 16 * 1024 * 1024 / std::mem::size_of::<i64>() + 1;
    let packed_timestamps = vec![0; entry_count];
    let mut metric_data = Vec::new();
    encode_v3_length_delimited(16, &packed_timestamps, &mut metric_data);
    let mut payload = Vec::new();
    encode_v3_length_delimited(3, &metric_data, &mut payload);

    assert!(super::metrics::decode_ddseries_v3(Bytes::from(payload), &None, false).is_err());
}

#[test]
fn decode_v3_rejects_lossy_tag_expansion_before_allocation() {
    let mut data = minimal_v3_metric_data();
    let invalid_utf8 = vec![0xff; 6 * 1024 * 1024];
    encode_v3_varint(invalid_utf8.len() as u64, &mut data.dict_tag_str);
    data.dict_tag_str.extend(invalid_utf8);

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_valid_string_expansion_before_allocation() {
    let mut data = minimal_v3_metric_data();
    let valid_utf8 = vec![b'x'; 16 * 1024 * 1024];
    encode_v3_varint(valid_utf8.len() as u64, &mut data.dict_tag_str);
    data.dict_tag_str.extend(valid_utf8);

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_rejects_reference_accumulator_overflow() {
    let mut data = minimal_v3_metric_data();
    data.types = vec![3 | 0x30; 2];
    data.name_refs = vec![1, i64::MAX];
    data.tagset_refs = vec![0; 2];
    data.resources_refs = vec![0; 2];
    data.intervals = vec![0; 2];
    data.num_points = vec![0; 2];
    data.source_type_name_refs = vec![0; 2];
    data.origin_info_refs = vec![0; 2];
    data.timestamps.clear();
    data.vals_float64.clear();

    assert!(super::metrics::decode_v3_metric_data(&data, None).is_err());
}

#[test]
fn decode_v3_does_not_expand_unused_global_resources() {
    let mut data = minimal_v3_metric_data();
    data.dict_resource_len = vec![0; 100_000];
    let metadata = ddmetric_v3_proto::Metadata {
        tags: Vec::new(),
        resources: vec!["container".to_string(), "x".repeat(1024)],
    };

    let series = super::metrics::decode_v3_metric_data(&data, Some(&metadata)).unwrap();
    assert_eq!(series[0].resources.len(), 1);
}

#[tokio::test]
async fn decode_series_endpoint_v3() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, true).await;

        let payload = ddmetric_v3_proto::Payload {
            metadata: Some(ddmetric_v3_proto::Metadata {
                tags: vec!["team:core".to_string()],
                resources: Vec::new(),
            }),
            metric_data: Some(ddmetric_v3_proto::MetricData {
                dict_name_str: v3_string_dictionary(&["namespace.dd_gauge"]),
                dict_tag_str: v3_string_dictionary(&["foo:bar"]),
                dict_tagsets: vec![1, 1],
                dict_resource_str: v3_string_dictionary(&[
                    "host",
                    "random_host",
                    "container",
                    "container_id",
                ]),
                dict_resource_len: vec![2, 1],
                dict_resource_type: vec![1, 2, 3],
                dict_resource_name: vec![2, 2, 4],
                dict_source_type_name: v3_string_dictionary(&["system"]),
                dict_origin_info: vec![10, 10, 42],
                dict_unit_str: v3_string_dictionary(&["byte"]),
                types: vec![3 | 0x30 | 0x100 | 0x200, 3 | 0x30],
                name_refs: vec![1, 0],
                tagset_refs: vec![1, 0],
                resources_refs: vec![1, 1],
                intervals: vec![10, 10],
                num_points: vec![1, 1],
                source_type_name_refs: vec![1, 0],
                origin_info_refs: vec![1, 0],
                unit_refs: vec![1],
                timestamps: vec![1_542_182_950, 1],
                vals_sint64: Vec::new(),
                vals_float32: Vec::new(),
                vals_float64: vec![3.14, 3.1415],
                sketch_num_bins: Vec::new(),
                sketch_bin_keys: Vec::new(),
                sketch_bin_cnts: Vec::new(),
            }),
        };
        let mut body = Vec::new();
        payload.encode(&mut body).unwrap();
        let events = send_bytes_and_collect(
            addr,
            body,
            dd_api_key_headers(),
            DD_API_SERIES_V3_PATH,
            rx,
            2,
        )
        .await;

        let metric = events[0].as_metric();
        assert_eq!(metric.name(), "dd_gauge");
        assert_eq!(metric.namespace(), Some("namespace"));
        assert_eq!(metric.kind(), MetricKind::Absolute);
        assert_eq!(*metric.value(), MetricValue::Gauge { value: 3.14 });
        assert_tags(
            metric,
            metric_tags!(
                "foo" => "bar",
                "team" => "core",
                "host" => "random_host",
                "resource.container" => "container_id",
                "source_type_name" => "system"
            ),
        );
        let origin = metric.metadata().datadog_origin_metadata().unwrap();
        assert_eq!(origin.product(), Some(10));
        assert_eq!(origin.category(), Some(10));
        assert_eq!(origin.service(), Some(42));
        assert_eq!(origin.metric_type(), Some(9));
        assert_eq!(metric.metadata().datadog_metric_unit(), Some("byte"));
    })
    .await;
}

#[test]
fn test_output_schema_definition_json_vector_namespace() {
    let definition = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
            decoding:
              codec: json
        "#})
    .unwrap()
    .outputs(LogNamespace::Vector)
    .remove(0)
    .schema_definition(true);

    assert_eq!(
        definition,
        Some(
            Definition::new_with_default_metadata(Kind::json(), [LogNamespace::Vector])
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "ddsource"),
                    Kind::bytes(),
                    Some("source")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "ddtags"),
                    Kind::bytes(),
                    Some("tags")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "hostname"),
                    Kind::bytes(),
                    Some("host")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "service"),
                    Kind::bytes(),
                    Some("service")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "status"),
                    Kind::bytes(),
                    Some("severity")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "timestamp"),
                    Kind::timestamp(),
                    Some("timestamp")
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None
                )
        )
    );
}

#[test]
fn test_output_schema_definition_bytes_vector_namespace() {
    let definition = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
            decoding:
              codec: bytes
        "#})
    .unwrap()
    .outputs(LogNamespace::Vector)
    .remove(0)
    .schema_definition(true);

    assert_eq!(
        definition,
        Some(
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "ddsource"),
                    Kind::bytes(),
                    Some("source")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "ddtags"),
                    Kind::bytes(),
                    Some("tags")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "hostname"),
                    Kind::bytes(),
                    Some("host")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "service"),
                    Kind::bytes(),
                    Some("service")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "status"),
                    Kind::bytes(),
                    Some("severity")
                )
                .with_metadata_field(
                    &owned_value_path!("datadog_agent", "timestamp"),
                    Kind::timestamp(),
                    Some("timestamp")
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None
                )
                .with_meaning(OwnedTargetPath::event_root(), "message")
        )
    );
}

#[test]
fn test_output_schema_definition_json_legacy_namespace() {
    let definition = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
            decoding:
              codec: json
        "#})
    .unwrap()
    .outputs(LogNamespace::Legacy)
    .remove(0)
    .schema_definition(true);

    assert_eq!(
        definition,
        Some(
            Definition::new_with_default_metadata(Kind::json(), [LogNamespace::Legacy])
                .with_event_field(
                    &owned_value_path!("timestamp"),
                    Kind::json().or_timestamp(),
                    None
                )
                .with_event_field(&owned_value_path!("ddsource"), Kind::json(), None)
                .with_event_field(&owned_value_path!("ddtags"), Kind::json(), None)
                .with_event_field(&owned_value_path!("hostname"), Kind::json(), None)
                .with_event_field(&owned_value_path!("service"), Kind::json(), None)
                .with_event_field(&owned_value_path!("source_type"), Kind::json(), None)
                .with_event_field(&owned_value_path!("status"), Kind::json(), None)
        )
    );
}

#[test]
fn test_output_schema_definition_bytes_legacy_namespace() {
    let definition = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
            address: "0.0.0.0:8012"
            decoding:
              codec: bytes
        "#})
    .unwrap()
    .outputs(LogNamespace::Legacy)
    .remove(0)
    .schema_definition(true);

    assert_eq!(
        definition,
        Some(
            Definition::new_with_default_metadata(
                Kind::object(Collection::empty()),
                [LogNamespace::Legacy]
            )
            .with_event_field(
                &owned_value_path!("ddsource"),
                Kind::bytes(),
                Some("source")
            )
            .with_event_field(&owned_value_path!("ddtags"), Kind::bytes(), Some("tags"))
            .with_event_field(&owned_value_path!("hostname"), Kind::bytes(), Some("host"))
            .with_event_field(
                &owned_value_path!("message"),
                Kind::bytes(),
                Some("message")
            )
            .with_event_field(
                &owned_value_path!("service"),
                Kind::bytes(),
                Some("service")
            )
            .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
            .with_event_field(
                &owned_value_path!("status"),
                Kind::bytes(),
                Some("severity")
            )
            .with_event_field(
                &owned_value_path!("timestamp"),
                Kind::timestamp(),
                Some("timestamp")
            )
        )
    );
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Expected tags are constructed as owned fixtures at the assertion call sites."
)]
fn assert_tags(metric: &Metric, tags: MetricTags) {
    assert_eq!(metric.tags().expect("Missing tags"), &tags);
}

async fn test_series_v1_split_metric_namespace_impl(
    split: bool,
    expected_name: &str,
    expected_namespace: Option<&str>,
) {
    let (rx, _, _, addr, _guard) = source(EventStatus::Delivered, true, true, false, split).await;

    let dd_metric_request = DatadogSeriesRequest {
        series: vec![DatadogSeriesMetric {
            metric: "system.disk.free".to_string(),
            r#type: DatadogMetricType::Gauge,
            interval: None,
            points: vec![DatadogPoint(1_542_182_950, 42.0)],
            tags: Some(vec!["foo:bar".to_string()]),
            host: Some("test_host".to_string()),
            source_type_name: None,
            device: None,
            unit: None,
            metadata: None,
        }],
    };

    let events = send_and_collect(
        addr,
        serde_json::to_string(&dd_metric_request).unwrap(),
        dd_api_key_headers(),
        DD_API_SERIES_V1_PATH,
        rx,
        1,
    )
    .await;

    let metric = events[0].as_metric();
    assert_eq!(metric.name(), expected_name);
    assert_eq!(metric.namespace(), expected_namespace);
}

#[tokio::test]
async fn series_v1_split_metric_namespace_true() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_series_v1_split_metric_namespace_impl(true, "disk.free", Some("system")).await;
    })
    .await;
}

#[tokio::test]
async fn series_v1_split_metric_namespace_false() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_series_v1_split_metric_namespace_impl(false, "system.disk.free", None).await;
    })
    .await;
}

async fn test_series_v2_split_metric_namespace_impl(
    split: bool,
    expected_name: &str,
    expected_namespace: Option<&str>,
) {
    let (rx, _, _, addr, _guard) = source(EventStatus::Delivered, true, true, false, split).await;

    let series = vec![ddmetric_proto::metric_payload::MetricSeries {
        resources: vec![ddmetric_proto::metric_payload::Resource {
            r#type: "host".to_string(),
            name: "test_host".to_string(),
        }],
        metric: "system.disk.free".to_string(),
        tags: vec!["foo:bar".to_string()],
        points: vec![ddmetric_proto::metric_payload::MetricPoint {
            value: 42.0,
            timestamp: 1_542_182_950,
        }],
        r#type: ddmetric_proto::metric_payload::MetricType::Gauge as i32,
        unit: String::new(),
        source_type_name: String::new(),
        interval: 10,
        metadata: None,
    }];

    let series_payload = ddmetric_proto::MetricPayload { series };

    let mut buf = Vec::new();
    series_payload.encode(&mut buf).unwrap();
    let events = send_and_collect(
        addr,
        buf,
        dd_api_key_headers(),
        DD_API_SERIES_V2_PATH,
        rx,
        1,
    )
    .await;

    let metric = events[0].as_metric();
    assert_eq!(metric.name(), expected_name);
    assert_eq!(metric.namespace(), expected_namespace);
}

#[tokio::test]
async fn series_v2_split_metric_namespace_true() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_series_v2_split_metric_namespace_impl(true, "disk.free", Some("system")).await;
    })
    .await;
}

#[tokio::test]
async fn series_v2_split_metric_namespace_false() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_series_v2_split_metric_namespace_impl(false, "system.disk.free", None).await;
    })
    .await;
}

#[tokio::test]
async fn series_v2_resources_preserved_as_tags() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (rx, _, _, addr, _guard) =
            source(EventStatus::Delivered, true, true, false, false).await;

        let series = vec![ddmetric_proto::metric_payload::MetricSeries {
            resources: vec![
                ddmetric_proto::metric_payload::Resource {
                    r#type: "host".to_string(),
                    name: "test_host".to_string(),
                },
                ddmetric_proto::metric_payload::Resource {
                    r#type: "device".to_string(),
                    name: "sda".to_string(),
                },
                ddmetric_proto::metric_payload::Resource {
                    r#type: "database_instance".to_string(),
                    name: "mongo-repro-01".to_string(),
                },
                ddmetric_proto::metric_payload::Resource {
                    r#type: "database_instance".to_string(),
                    name: "mongo-repro-02".to_string(),
                },
            ],
            metric: "system.disk.free".to_string(),
            tags: vec![
                "env:prod".to_string(),
                "resource.database_instance:custom".to_string(),
            ],
            points: vec![ddmetric_proto::metric_payload::MetricPoint {
                value: 100.0,
                timestamp: 1_542_182_950,
            }],
            r#type: ddmetric_proto::metric_payload::MetricType::Gauge as i32,
            unit: String::new(),
            source_type_name: String::new(),
            interval: 0,
            metadata: None,
        }];

        let series_payload = ddmetric_proto::MetricPayload { series };
        let mut buf = Vec::new();
        series_payload.encode(&mut buf).unwrap();

        let events = send_and_collect(
            addr,
            buf,
            dd_api_key_headers(),
            DD_API_SERIES_V2_PATH,
            rx,
            1,
        )
        .await;

        let metric = events[0].as_metric();
        let tags = metric.tags().unwrap();

        // The `device` resource type must be preserved as a plain `device` tag,
        // NOT as `resource.device`. This matches v1 series behavior.
        assert_eq!(tags.get("device"), Some("sda"));
        assert!(
            tags.get("resource.device").is_none(),
            "device should not be prefixed with 'resource.'"
        );
        let database_instances: Vec<_> = tags
            .iter_all()
            .filter_map(|(name, value)| (name == "resource.database_instance").then_some(value))
            .collect();
        assert_eq!(
            database_instances,
            vec![
                Some("custom"),
                Some("mongo-repro-01"),
                Some("mongo-repro-02")
            ]
        );
        assert_eq!(tags.get("env"), Some("prod"));
    })
    .await;
}

async fn test_sketches_split_metric_namespace_impl(
    split: bool,
    expected_name: &str,
    expected_namespace: Option<&str>,
) {
    let (rx, _, _, addr, _guard) = source(EventStatus::Delivered, true, true, false, split).await;

    let mut buf = Vec::new();
    let sketch = ddmetric_proto::sketch_payload::Sketch {
        metric: "system.disk.free".to_string(),
        tags: vec!["foo:bar".to_string()],
        host: "test_host".to_string(),
        distributions: Vec::new(),
        dogsketches: vec![ddmetric_proto::sketch_payload::sketch::Dogsketch {
            ts: 1_542_182_950,
            cnt: 2,
            min: 16.0,
            max: 31.0,
            avg: 23.5,
            sum: 74.0,
            k: vec![1517, 1559],
            n: vec![1, 1],
        }],
        metadata: None,
    };

    let sketch_payload = ddmetric_proto::SketchPayload {
        metadata: None,
        sketches: vec![sketch],
    };

    sketch_payload.encode(&mut buf).unwrap();
    let events =
        send_and_collect(addr, buf, dd_api_key_headers(), DD_API_SKETCHES_PATH, rx, 1).await;

    let metric = events[0].as_metric();
    assert_eq!(metric.name(), expected_name);
    assert_eq!(metric.namespace(), expected_namespace);
}

#[tokio::test]
async fn sketches_split_metric_namespace_true() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_sketches_split_metric_namespace_impl(true, "disk.free", Some("system")).await;
    })
    .await;
}

#[tokio::test]
async fn sketches_split_metric_namespace_false() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        test_sketches_split_metric_namespace_impl(false, "system.disk.free", None).await;
    })
    .await;
}

impl ValidatableComponent for DatadogAgentConfig {
    fn validation_configuration() -> ValidationConfiguration {
        use vector_lib::codecs::DecodingConfig;

        let config = DatadogAgentConfig {
            address: "0.0.0.0:9007".parse().unwrap(),
            tls: None,
            store_api_key: false,
            framing: CharacterDelimitedDecoderConfig {
                character_delimited: CharacterDelimitedDecoderOptions {
                    delimiter: vector_lib::serde::AsciiChar::new(','),
                    max_length: Some(usize::MAX),
                    oversized_action: OversizedAction::default(),
                },
            }
            .into(),
            decoding: BytesDeserializerConfig::new().into(),
            acknowledgements: SourceAcknowledgementsConfig::default(),
            multiple_outputs: false,
            enabled_data_types: None,
            disable_logs: None,
            disable_metrics: None,
            disable_traces: None,
            disable_llmobs: None,
            parse_ddtags: false,
            split_metric_namespace: true,
            log_namespace: Some(false),
            keepalive: KeepaliveConfig::default(),
            send_timeout_secs: None,
            max_trace_expansion_bytes: default_max_trace_expansion_bytes(),
            traces_layout: TracesLayout::Legacy,
        };

        let log_namespace: LogNamespace = config.log_namespace.unwrap_or_default().into();

        // TODO set up separate test cases for metrics and traces endpoints

        let logs_addr = format!("http://{}/api/v2/logs", config.address);
        let uri = http::Uri::try_from(&logs_addr).expect("should not fail to parse URI");

        let decoder = DecodingConfig::new(
            config.framing.clone(),
            DeserializerConfig::Json(JsonDeserializerConfig::default()),
            false.into(),
        );

        let external_resource = ExternalResource::new(
            ResourceDirection::Push,
            HttpResourceConfig::from_parts(uri, None),
            decoder,
        );

        ValidationConfiguration::from_source(
            Self::NAME,
            log_namespace,
            vec![ComponentTestCaseConfig::from_source(
                config,
                None,
                Some(external_resource),
            )],
        )
    }
}

register_validatable_component!(DatadogAgentConfig);

#[test]
fn test_decode_llmobs_body() {
    let body = Bytes::from(
        r#"[
        {
            "event_type": "span",
            "_dd.tracer_version": "2.17.0",
            "spans": [{
                "span_id": "abc123",
                "trace_id": "xyz789",
                "name": "my.workflow",
                "start_ns": 1707763310981223236,
                "duration": 12345678900,
                "status": "ok",
                "meta": { "span": { "kind": "llm" }, "model_name": "gpt-4" },
                "metrics": { "input_tokens": 64, "output_tokens": 128 },
                "tags": ["env:prod", "service:myapp"],
                "_dd": { "ml_app": "my-llm-app" }
            }]
        }
    ]"#,
    );

    let source = make_llmobs_source();
    let events = decode_llmobs_body(body, None, &source).unwrap();
    assert_eq!(events.len(), 1);

    let log = events[0].as_log();
    assert_eq!(log["span_id"], "abc123".into());
    assert_eq!(log["trace_id"], "xyz789".into());
    assert_eq!(log["name"], "my.workflow".into());
    assert_eq!(log["status"], "ok".into());
    assert_eq!(log["ml_app"], "my-llm-app".into());
    assert_eq!(
        log["_dd"].as_object().unwrap()["tracer_version"],
        "2.17.0".into()
    );
}

#[test]
fn test_decode_llmobs_body_single_envelope() {
    // Real SDK clients (e.g. dd-trace-py's `LLMObsSpanEncoder`) POST a single JSON object,
    // not a JSON array of objects.
    let body = Bytes::from(
        r#"{
            "_dd.stage": "raw",
            "event_type": "span",
            "_dd.tracer_version": "2.17.0",
            "spans": [{
                "span_id": "abc123",
                "trace_id": "xyz789",
                "name": "my.workflow",
                "start_ns": 1707763310981223236,
                "duration": 12345678900,
                "status": "ok",
                "meta": { "span": { "kind": "llm" }, "model_name": "gpt-4" },
                "metrics": { "input_tokens": 64, "output_tokens": 128 },
                "tags": ["env:prod", "service:myapp"],
                "_dd": { "ml_app": "my-llm-app" }
            }]
        }"#,
    );

    let source = make_llmobs_source();
    let events = decode_llmobs_body(body, None, &source).unwrap();
    assert_eq!(events.len(), 1);

    let log = events[0].as_log();
    assert_eq!(log["span_id"], "abc123".into());
    assert_eq!(log["trace_id"], "xyz789".into());
    assert_eq!(log["name"], "my.workflow".into());
    assert_eq!(log["status"], "ok".into());
    assert_eq!(log["ml_app"], "my-llm-app".into());
    assert_eq!(
        log["_dd"].as_object().unwrap()["tracer_version"],
        "2.17.0".into()
    );
}

#[test]
fn test_decode_llmobs_body_empty_spans() {
    let body = Bytes::from(r#"[{"event_type": "span", "spans": []}]"#);
    let source = make_llmobs_source();
    let events = decode_llmobs_body(body, None, &source).unwrap();
    assert_eq!(events.len(), 0);
}

#[test]
fn test_decode_llmobs_body_invalid_json() {
    let body = Bytes::from("not json");
    let source = make_llmobs_source();
    assert!(decode_llmobs_body(body, None, &source).is_err());
}

#[test]
fn test_decode_llmobs_body_api_key() {
    let body = Bytes::from(r#"[{"event_type":"span","spans":[{"span_id":"a","trace_id":"b"}]}]"#);
    let api_key: Option<Arc<str>> = Some(Arc::from("test1234test1234test1234test1234"));
    let source = make_llmobs_source();

    let events = decode_llmobs_body(body, api_key, &source).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]
            .metadata()
            .datadog_api_key()
            .map(|k| k.as_ref().to_owned()),
        Some("test1234test1234test1234test1234".to_owned())
    );
}

const DD_API_STATS_PATH: &str = "/api/v0.2/stats";

/// Arbitrary bytes that are neither valid UTF-8 nor a valid gzip stream.
fn apm_stats_body() -> Bytes {
    Bytes::from_static(&[0x1f, 0x8b, 0xff, 0x00, 0xfe, 0x80, 0x81, 0x42])
}

fn apm_stats_event(api_key: Option<Arc<str>>, source: &DatadogAgentSource) -> Vec<Event> {
    build_apm_stats_event(
        apm_stats_body(),
        api_key,
        Some("gzip".to_owned()),
        Some("application/msgpack".to_owned()),
        DD_API_STATS_PATH,
        source,
    )
}

#[test]
fn test_build_apm_stats_event() {
    let events = apm_stats_event(Some(Arc::from(DD_API_KEY)), &make_llmobs_source());
    assert_eq!(events.len(), 1);

    let log = events[0].as_log();
    assert_eq!(log.get_message().unwrap(), &Value::Bytes(apm_stats_body()));
    assert_eq!(
        log.get_source_type().unwrap(),
        &Value::from("datadog_agent")
    );
    assert_eq!(log["content_encoding"], "gzip".into());
    assert_eq!(log["content_type"], "application/msgpack".into());
    assert_eq!(
        log.metadata().datadog_api_key().as_deref(),
        Some(DD_API_KEY)
    );
}

#[test]
fn test_build_apm_stats_event_vector_namespace() {
    let mut source = make_llmobs_source();
    source.log_namespace = LogNamespace::Vector;
    let events = apm_stats_event(None, &source);

    let log = events[0].as_log();
    assert_eq!(log.value(), &Value::Bytes(apm_stats_body()));
    let metadata = log.metadata().value();
    assert_eq!(
        metadata.get(path!("datadog_agent", "content_encoding")),
        Some(&Value::from("gzip"))
    );
    assert_eq!(
        metadata.get(path!("datadog_agent", "content_type")),
        Some(&Value::from("application/msgpack"))
    );
}

#[test]
fn test_build_apm_stats_event_without_api_key() {
    let events = apm_stats_event(None, &make_llmobs_source());
    assert!(events[0].metadata().datadog_api_key().is_none());
}

#[test]
fn test_build_apm_stats_event_empty_body() {
    let events = build_apm_stats_event(
        Bytes::new(),
        None,
        None,
        None,
        DD_API_STATS_PATH,
        &make_llmobs_source(),
    );
    assert_eq!(events, [] as [vector_lib::event::Event; 0]);
}

#[test]
fn test_config_outputs_apm_stats_ignores_disable_traces() {
    let config = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
        address: "0.0.0.0:8080"
        multiple_outputs: true
        enabled_data_types: [traces, apm_stats]
        disable_traces: true
    "#})
    .unwrap();

    let outputs = config.outputs(LogNamespace::Legacy);
    let ports: Vec<_> = outputs
        .iter()
        .map(|output| output.port.as_deref())
        .collect();
    assert_eq!(ports, vec![Some(APM_STATS)]);
}

#[tokio::test]
async fn apm_stats_routing() {
    let mut agent_payload = Vec::new();
    ddtrace_proto::AgentPayload::default()
        .encode(&mut agent_payload)
        .unwrap();

    for (enabled_data_types, path, want) in [
        ("null", DD_API_STATS_PATH, 200),
        ("[traces]", DD_API_STATS_PATH, 200),
        ("[logs]", DD_API_STATS_PATH, 404),
        ("[traces, apm_stats]", DD_API_TRACES_PATH, 200),
        ("[apm_stats]", DD_API_TRACES_PATH, 404),
    ] {
        let status = EventStatus::Delivered;
        let (mut sender, _recv) = SourceSender::new_test_finalize(status);
        let _traces = sender.add_outputs(status, TRACES.to_string());
        let _apm_stats = sender.add_outputs(status, APM_STATS.to_string());
        let (_guard, address) = next_addr();
        let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
            indoc! { r#"
                address: "{}"
                multiple_outputs: true
                enabled_data_types: {}
            "#},
            address, enabled_data_types,
        ))
        .unwrap();
        let source = config
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap();
        tokio::spawn(source);
        wait_for_tcp(address).await;

        let body = if path == DD_API_STATS_PATH {
            apm_stats_body().to_vec()
        } else {
            agent_payload.clone()
        };
        assert_eq!(
            want,
            send_with_path(address, body, dd_api_key_headers(), path).await,
            "{enabled_data_types} {path}"
        );
    }
}

#[tokio::test]
async fn apm_stats_are_emitted_byte_for_byte_when_enabled() {
    assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
        let (apm_stats, addr, _guard) = apm_stats_source("[traces, apm_stats]").await;
        let mut headers = dd_api_key_headers();
        headers.insert("content-type", "application/msgpack".parse().unwrap());
        headers.insert("content-encoding", "gzip".parse().unwrap());

        let events = send_and_collect(
            addr,
            apm_stats_body().to_vec(),
            headers,
            DD_API_STATS_PATH,
            apm_stats,
            1,
        )
        .await;

        assert_eq!(events.len(), 1);
        let log = events[0].as_log();
        assert_eq!(log.get_message().unwrap(), &Value::Bytes(apm_stats_body()));
        assert_eq!(log["content_encoding"], "gzip".into());
        assert_eq!(
            log.metadata().datadog_api_key().as_deref(),
            Some(DD_API_KEY)
        );
    })
    .await;
}

#[tokio::test]
async fn apm_stats_are_accepted_without_traces() {
    let (apm_stats, addr, _guard) = apm_stats_source("[apm_stats]").await;

    let events = send_and_collect(
        addr,
        apm_stats_body().to_vec(),
        dd_api_key_headers(),
        DD_API_STATS_PATH,
        apm_stats,
        1,
    )
    .await;
    assert_eq!(events.len(), 1);
}

/// Starts a source with the given `enabled_data_types` and returns its `apm_stats` output.
async fn apm_stats_source(
    enabled_data_types: &str,
) -> (impl Stream<Item = Event> + Unpin, SocketAddr, PortGuard) {
    let status = EventStatus::Delivered;
    let (mut sender, _recv) = SourceSender::new_test_finalize(status);
    let output = sender
        .add_outputs(status, APM_STATS.to_string())
        .flat_map(into_event_stream);
    let (guard, address) = next_addr();
    let config = serde_yaml::from_str::<DatadogAgentConfig>(&format!(
        indoc! { r#"
            address: "{}"
            multiple_outputs: true
            enabled_data_types: {}
        "#},
        address, enabled_data_types
    ))
    .unwrap();
    let context = SourceContext::new_test(sender, None);
    tokio::spawn(async move {
        config.build(context).await.unwrap().await.unwrap();
    });
    wait_for_tcp(address).await;
    (Box::pin(output), address, guard)
}

#[tokio::test]
async fn apm_stats_require_multiple_outputs() {
    let (sender, _recv) = SourceSender::new_test();
    let config = serde_yaml::from_str::<DatadogAgentConfig>(indoc! { r#"
        address: "0.0.0.0:8080"
        enabled_data_types: [apm_stats]
        multiple_outputs: false
    "#})
    .unwrap();
    let error = config
        .build(SourceContext::new_test(sender, None))
        .await
        .err()
        .expect("build should fail");
    assert_eq!(
        error.to_string(),
        "`apm_stats` requires `multiple_outputs` to be enabled."
    );
}
