use std::{collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use chrono::{TimeZone, Utc};
use futures::{StreamExt, channel::mpsc::Receiver, stream};
use hyper::StatusCode;
use indoc::indoc;
use ordered_float::NotNan;
use prost::Message;
use similar_asserts::assert_eq;
use vector_lib::event::{BatchNotifier, BatchStatus, Event, LogEvent, TraceLayout};
use vrl::{event_path, path, value};

use super::{DatadogTracesConfig, apm_stats::StatsPayload, dd_proto};
use crate::{
    config::SinkConfig,
    event::{ObjectMap, TraceEvent, Value},
    sinks::util::test::{build_test_server_status, load_sink},
    test_util::{
        addr::next_addr,
        components::{SINK_TAGS, assert_sink_compliance},
        map_event_batch_stream,
    },
};

async fn start_test(events: Vec<Event>) -> Receiver<(http::request::Parts, Bytes)> {
    assert_sink_compliance(&SINK_TAGS, async {
        let (_guard, addr) = next_addr();
        let config = format!(
            indoc! {r#"
            default_api_key = "atoken"
            compression = "none"
            endpoint = "http://{}"
        "#},
            addr
        );
        let (config, cx) = load_sink::<DatadogTracesConfig>(&config).unwrap();
        let (sink, _) = config.build(cx).await.unwrap();
        let (rx, _trigger, server) = build_test_server_status(addr, StatusCode::OK);
        tokio::spawn(server);
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let stream = map_event_batch_stream(stream::iter(events), Some(batch));
        sink.run(stream).await.unwrap();
        assert_eq!(receiver.await, BatchStatus::Delivered);
        rx
    })
    .await
}

fn span(service: &str, parent: i64, span_id: i64, error: i64, rate: Option<f64>) -> ObjectMap {
    let mut metrics =
        ObjectMap::from([("_top_level".into(), Value::Float(NotNan::new(1.0).unwrap()))]);
    if let Some(rate) = rate {
        metrics.insert(
            "_sample_rate".into(),
            Value::Float(NotNan::new(rate).unwrap()),
        );
    }
    ObjectMap::from([
        ("service".into(), Value::from(service)),
        ("name".into(), Value::from("a_name")),
        ("resource".into(), Value::from("a_resource")),
        ("type".into(), Value::from("web")),
        ("trace_id".into(), Value::Integer(42)),
        ("span_id".into(), Value::Integer(span_id)),
        ("parent_id".into(), Value::Integer(parent)),
        (
            "start".into(),
            Value::from(Utc.timestamp_nanos(1_431_648_000_000_001i64)),
        ),
        ("duration".into(), Value::Integer(1_000)),
        ("error".into(), Value::Integer(error)),
        ("meta".into(), Value::Object(ObjectMap::new())),
        ("metrics".into(), Value::Object(metrics)),
    ])
}

fn event(spans: Vec<ObjectMap>) -> Event {
    let mut trace = TraceEvent::default();
    trace.insert(event_path!("host"), "a_host");
    trace.insert(event_path!("env"), "an_env");
    trace.insert(event_path!("agent_version"), "1.23456");
    trace.insert(
        event_path!("spans"),
        Value::Array(spans.into_iter().map(Value::from).collect()),
    );
    trace.metadata_mut().set_datadog_api_key(Arc::from("a_key"));
    Event::Trace(trace)
}

#[tokio::test]
async fn numeric_error_normalizes_to_wire_one() {
    let rx = start_test(vec![event(vec![span("api", 0, 7, 404, None)])]).await;
    let mut output = rx.take(2).collect::<Vec<_>>().await;
    let _stats = output.pop().unwrap();
    let (_parts, body) = output.pop().unwrap();
    let payload = dd_proto::AgentPayload::decode(body).unwrap();
    let span = &payload.tracer_payloads[0].chunks[0].spans[0];
    assert_eq!(span.error, 1);
    assert_eq!(span.service, "api");
    assert_eq!(payload.host_name, "a_host");
}

#[tokio::test]
async fn re_coalesced_services_share_the_root_sample_weight() {
    let rx = start_test(vec![event(vec![
        span("api", 0, 1, 0, Some(0.5)),
        span("db", 1, 2, 0, None),
    ])])
    .await;
    let mut output = rx.take(2).collect::<Vec<_>>().await;
    let (_parts, stats_body) = output.pop().unwrap();
    let stats: StatsPayload = rmp_serde::from_slice(&stats_body).unwrap();
    assert_eq!(stats.stats[0].hostname, "a_host");
    let grouped = &stats.stats[0].stats[0].stats;
    assert_eq!(grouped.len(), 2);
    assert!(
        grouped
            .iter()
            .all(|stat| stat.hits == 2 && stat.top_level_hits == 2)
    );
}

fn otlp_kv(key: &str, val: &str) -> Value {
    value!({ "key": key, "value": { "stringValue": val } })
}

fn otlp_int_kv(key: &str, val: i64) -> Value {
    value!({ "key": key, "value": { "intValue": val } })
}

fn otlp_event(
    api_key: &str,
    service: &str,
    trace_id: u128,
    span_id: u64,
    parent_span_id: Option<u64>,
) -> Event {
    let trace_id_bytes = Bytes::copy_from_slice(&trace_id.to_be_bytes());
    let span_id_bytes = Bytes::copy_from_slice(&span_id.to_be_bytes());
    let span_attrs = vec![
        otlp_kv("http.request.method", "GET"),
        otlp_kv("http.route", "/items"),
        otlp_int_kv("_top_level", 1),
    ];
    let mut span = value!({
        "traceId": trace_id_bytes,
        "spanId": span_id_bytes,
        "name": "GET /items",
        "kind": 2, // SPAN_KIND_SERVER
        "startTimeUnixNano": 1_431_648_000_000_001_i64,
        "endTimeUnixNano": 1_431_648_000_001_001_i64,
        "attributes": span_attrs,
    });
    if let Some(parent) = parent_span_id {
        span.insert(
            path!("parentSpanId"),
            Bytes::copy_from_slice(&parent.to_be_bytes()),
        );
    }

    let resource_attrs = vec![
        otlp_kv("service.name", service),
        otlp_kv("deployment.environment.name", "staging"),
        otlp_kv("host.name", "otel-pod-1"),
        otlp_kv("custom.res", "from-otel-resource"),
    ];
    let spans = vec![span];
    let scope_spans = vec![value!({ "spans": spans })];
    let resource_spans = vec![value!({
        "resource": { "attributes": resource_attrs },
        "scopeSpans": scope_spans,
    })];

    let mut trace = TraceEvent::from(LogEvent::from(value!({ "resourceSpans": resource_spans })));
    trace
        .metadata_mut()
        .set_trace_layout(TraceLayout::OtlpResourceSpans);
    trace.metadata_mut().set_datadog_api_key(Arc::from(api_key));
    Event::Trace(trace)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mixed_datadog_and_otlp_batch_isolates_agent_envelopes() {
    let high: u64 = 0x0102_0304_0506_0708;
    let low: u64 = 42;
    let shared_trace_id = (u128::from(high) << 64) | u128::from(low);

    let mut dd_span = span("dd-svc", 0, 1, 0, None);
    dd_span.insert("meta".into(), value!({ "_dd.p.tid": "0102030405060708" }));
    let dd_spans = vec![Value::Object(dd_span)];
    let mut dd_trace = TraceEvent::from(LogEvent::from(value!({
        "host": "dd-agent-host",
        "env": "prod",
        "agent_version": "7.84.6",
        "priority": 2,
        "spans": dd_spans,
    })));
    dd_trace
        .metadata_mut()
        .set_trace_layout(TraceLayout::Datadog);
    dd_trace
        .metadata_mut()
        .set_datadog_api_key(Arc::from("shared_key"));

    let otlp = otlp_event("shared_key", "otel-svc", shared_trace_id, 2, Some(1));

    let rx = start_test(vec![Event::Trace(dd_trace), otlp]).await;
    let requests = rx.collect::<Vec<_>>().await;

    let mut trace_payloads = Vec::new();
    let mut stats_payloads = Vec::new();
    for (parts, body) in requests {
        match parts.uri.path() {
            "/api/v0.2/traces" => {
                trace_payloads.push(dd_proto::AgentPayload::decode(body).unwrap());
            }
            "/api/v0.2/stats" => {
                stats_payloads.push(rmp_serde::from_slice::<StatsPayload>(&body).unwrap());
            }
            other => panic!("unexpected endpoint path {other}"),
        }
    }

    // DD-sourced (explicit agent envelope) and OTLP-sourced (default agent envelope) must not
    // coalesce into one AgentPayload even when they share the same 128-bit trace_id.
    assert_eq!(trace_payloads.len(), 2);

    let dd_payload = trace_payloads
        .iter()
        .find(|p| p.host_name == "dd-agent-host")
        .expect("missing Datadog AgentPayload");
    let otlp_payload = trace_payloads
        .iter()
        .find(|p| p.host_name.is_empty())
        .expect("missing default OTLP AgentPayload");

    let expected_dd = dd_proto::AgentPayload {
        host_name: "dd-agent-host".into(),
        env: "prod".into(),
        agent_version: "7.84.6".into(),
        tracer_payloads: vec![dd_proto::TracerPayload {
            env: "prod".into(),
            chunks: vec![dd_proto::TraceChunk {
                priority: 2,
                spans: vec![dd_proto::Span {
                    service: "dd-svc".into(),
                    name: "a_name".into(),
                    resource: "a_resource".into(),
                    trace_id: low,
                    span_id: 1,
                    parent_id: 0,
                    start: 1_431_648_000_000_001,
                    duration: 1_000,
                    error: 0,
                    meta: BTreeMap::from([("_dd.p.tid".into(), "0102030405060708".into())]),
                    metrics: BTreeMap::from([("_top_level".into(), 1.0)]),
                    r#type: "web".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(dd_payload, &expected_dd);

    let expected_otlp = dd_proto::AgentPayload {
        tracer_payloads: vec![dd_proto::TracerPayload {
            env: "staging".into(),
            hostname: "otel-pod-1".into(),
            chunks: vec![dd_proto::TraceChunk {
                priority: 1,
                spans: vec![dd_proto::Span {
                    service: "otel-svc".into(),
                    name: "GET /items".into(),
                    resource: "GET /items".into(),
                    trace_id: low,
                    span_id: 2,
                    parent_id: 1,
                    start: 1_431_648_000_000_001,
                    duration: 1_000,
                    error: 0,
                    meta: BTreeMap::from([
                        ("_dd.p.tid".into(), "0102030405060708".into()),
                        ("custom.res".into(), "from-otel-resource".into()),
                        ("http.request.method".into(), "GET".into()),
                        ("http.route".into(), "/items".into()),
                        ("span.kind".into(), "server".into()),
                    ]),
                    metrics: BTreeMap::from([("_top_level".into(), 1.0)]),
                    r#type: "web".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(otlp_payload, &expected_otlp);

    // Verify APM stats isolate the DD agent envelope (`dd-agent-host` / `prod`) and OTLP
    // fallback resource host (`otel-pod-1` / `staging`) into separate ClientStatsPayloads.
    assert_eq!(stats_payloads.len(), 1);
    assert_eq!(stats_payloads[0].stats.len(), 2);

    let dd_stats = stats_payloads[0]
        .stats
        .iter()
        .find(|s| s.hostname == "dd-agent-host")
        .expect("missing Datadog ClientStatsPayload");
    assert_eq!(dd_stats.env, "prod");
    let dd_stat_services: Vec<&str> = dd_stats.stats[0]
        .stats
        .iter()
        .map(|s| s.service.as_str())
        .collect();
    assert_eq!(dd_stat_services, vec!["dd-svc"]);

    let otlp_stats = stats_payloads[0]
        .stats
        .iter()
        .find(|s| s.hostname == "otel-pod-1")
        .expect("missing OTLP ClientStatsPayload");
    assert_eq!(otlp_stats.env, "staging");
    let otlp_stat_services: Vec<&str> = otlp_stats.stats[0]
        .stats
        .iter()
        .map(|s| s.service.as_str())
        .collect();
    assert_eq!(otlp_stat_services, vec!["otel-svc"]);
}

#[tokio::test]
async fn mixed_batch_isolates_tenants_by_datadog_api_key() {
    let a = otlp_event("tenant-a", "svc-a", 0x100, 1, None);
    let b = otlp_event("tenant-b", "svc-b", 0x200, 2, None);

    let rx = start_test(vec![a, b]).await;
    let requests = rx.collect::<Vec<_>>().await;

    let mut by_key = std::collections::BTreeMap::new();
    for (parts, body) in requests {
        if parts.uri.path() != "/api/v0.2/traces" {
            continue;
        }
        let api_key = parts
            .headers
            .get("dd-api-key")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let payload = dd_proto::AgentPayload::decode(body).unwrap();
        let services: Vec<String> = payload
            .tracer_payloads
            .iter()
            .flat_map(|t| t.chunks.iter())
            .flat_map(|c| c.spans.iter())
            .map(|s| s.service.clone())
            .collect();
        by_key.insert(api_key, services);
    }

    assert_eq!(by_key.len(), 2);
    assert_eq!(by_key.get("tenant-a"), Some(&vec!["svc-a".to_owned()]));
    assert_eq!(by_key.get("tenant-b"), Some(&vec!["svc-b".to_owned()]));
}
