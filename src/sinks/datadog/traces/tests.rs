use std::sync::Arc;

use bytes::Bytes;
use chrono::{TimeZone, Utc};
use futures::{StreamExt, channel::mpsc::Receiver, stream};
use http::StatusCode;
use indoc::indoc;
use ordered_float::NotNan;
use prost::Message;
use rmp_serde;
use vector_lib::{
    event::{BatchNotifier, BatchStatus, Event},
    extra_context::ExtraContext,
};
use vrl::event_path;

use super::{DatadogTracesConfig, apm_stats::StatsPayload, dd_proto, ddsketch_full};
use crate::{
    common::datadog,
    config::{SinkConfig, SinkContext},
    event::{ObjectMap, TraceEvent, Value},
    sinks::util::test::{build_test_server_status, load_sink, load_sink_with_context},
    test_util::{
        addr::next_addr,
        components::{SINK_TAGS, assert_sink_compliance, run_and_assert_sink_compliance},
        map_event_batch_stream,
    },
};

/// Submit traces to a dummy http server
async fn start_test(
    batch_status: BatchStatus,
    http_status_code: StatusCode,
    events: Vec<Event>,
) -> Receiver<(http::request::Parts, Bytes)> {
    start_test_with_config("", batch_status, http_status_code, events).await
}

/// Submit traces to a dummy http server, with `extra_config` appended to the sink configuration.
async fn start_test_with_config(
    extra_config: &str,
    batch_status: BatchStatus,
    http_status_code: StatusCode,
    events: Vec<Event>,
) -> Receiver<(http::request::Parts, Bytes)> {
    assert_sink_compliance(&SINK_TAGS, async {
        let (_guard, addr) = next_addr();
        let config = format!(
            indoc! {r#"
            default_api_key = "atoken"
            compression = "none"
            endpoint = "http://{}"
            {}
        "#},
            addr, extra_config
        );
        let (config, cx) = load_sink::<DatadogTracesConfig>(&config).unwrap();
        let (sink, _) = config.build(cx).await.unwrap();

        let (rx, _trigger, server) = build_test_server_status(addr, http_status_code);
        crate::spawn_in_current_span(server);

        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let stream = map_event_batch_stream(stream::iter(events), Some(batch));

        sink.run(stream).await.unwrap();
        assert_eq!(receiver.await, batch_status);

        rx
    })
    .await
}

fn simple_span(resource: String) -> ObjectMap {
    ObjectMap::from([
        ("service".into(), Value::from("a_service")),
        ("name".into(), Value::from("a_name")),
        ("resource".into(), Value::from(resource)),
        ("type".into(), Value::from("a_type")),
        ("trace_id".into(), Value::Integer(123)),
        ("span_id".into(), Value::Integer(456)),
        ("parent_id".into(), Value::Integer(789)),
        (
            "start".into(),
            Value::from(Utc.timestamp_nanos(1_431_648_000_000_001i64)),
        ),
        ("duration".into(), Value::Integer(1_000_000)),
        ("error".into(), Value::Integer(404)),
        (
            "meta".into(),
            Value::Object(ObjectMap::from([
                ("foo".into(), Value::from("bar")),
                ("bar".into(), Value::from("baz")),
            ])),
        ),
        (
            "metrics".into(),
            Value::Object(ObjectMap::from([
                ("a_metric".into(), Value::Float(NotNan::new(0.577).unwrap())),
                ("_top_level".into(), Value::Float(NotNan::new(1.0).unwrap())),
            ])),
        ),
    ])
}

pub(super) fn simple_trace_event(resource: String) -> TraceEvent {
    let mut t = TraceEvent::default();
    t.insert(event_path!("language"), "a_language");
    t.insert(event_path!("agent_version"), "1.23456");
    t.insert(event_path!("host"), "a_host");
    t.insert(event_path!("env"), "an_env");
    t.insert(event_path!("trace_id"), Value::Integer(123));
    t.insert(event_path!("target_tps"), Value::Integer(10));
    t.insert(event_path!("error_tps"), Value::Integer(5));
    t.insert(
        event_path!("spans"),
        Value::Array(vec![Value::from(simple_span(resource))]),
    );
    t
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::float_cmp, reason = "Assert exact serialized values.")]
fn validate_simple_span(span: &dd_proto::Span, resource: &str) {
    assert_eq!(span.service, "a_service");
    assert_eq!(span.name, "a_name");
    assert_eq!(span.resource, resource);
    assert_eq!(span.trace_id, 123);
    assert_eq!(span.span_id, 456);
    assert_eq!(span.parent_id, 789);
    assert_eq!(span.start, 1_431_648_000_000_001);
    assert_eq!(span.duration, 1_000_000);
    assert_eq!(span.error, 404);
    assert_eq!(span.r#type, "a_type");
    assert_eq!(span.meta["foo"], "bar");
    assert_eq!(span.meta["bar"], "baz");
    assert_eq!(span.metrics["a_metric"], 0.577);
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::float_cmp, reason = "Assert an empty sketch.")]
#[tokio::test]
async fn smoke() {
    let mut t = simple_trace_event("a_resource".to_string());
    t.metadata_mut().set_datadog_api_key(Arc::from("a_key"));
    let events = vec![Event::Trace(t)];
    let rx = start_test(BatchStatus::Delivered, StatusCode::OK, events).await;

    // We take 2 elements as the trace & the APM transaction shall be
    // encoded & emitted in the same payload but we also get an APM stats payload
    let mut output = rx.take(2).collect::<Vec<_>>().await;

    let stats = output.pop();
    let trace = output.pop();

    assert!(trace.is_some());
    assert!(stats.is_some());

    let (trace_parts, trace_body) = trace.unwrap();
    assert_eq!(
        trace_parts.headers.get("Content-Type").unwrap(),
        "application/x-protobuf"
    );
    assert_eq!(trace_parts.headers.get("DD-API-KEY").unwrap(), "a_key");

    let mut decoded_payload = dd_proto::AgentPayload::decode(trace_body).unwrap();
    assert_eq!(decoded_payload.tracer_payloads.len(), 1);
    assert_eq!(decoded_payload.host_name, "a_host");
    assert_eq!(decoded_payload.env, "an_env");
    let mut tracer_payload = decoded_payload.tracer_payloads.pop().unwrap();
    assert_eq!(tracer_payload.chunks.len(), 1);
    let mut chunk = tracer_payload.chunks.pop().unwrap();
    assert_eq!(chunk.spans.len(), 1);
    validate_simple_span(&chunk.spans.pop().unwrap(), "a_resource");

    let (stats_parts, stats_body) = stats.unwrap();
    assert_eq!(
        stats_parts.headers.get("Content-Type").unwrap(),
        "application/msgpack"
    );
    assert_eq!(stats_parts.headers.get("DD-API-KEY").unwrap(), "a_key");

    let mut sp: StatsPayload = rmp_serde::from_slice(&stats_body).unwrap();
    assert_eq!(sp.agent_hostname, "a_host");
    assert_eq!(sp.agent_env, "an_env");
    assert_eq!(sp.agent_version, "1.23456");
    assert_eq!(sp.stats.len(), 1);
    let mut csp = sp.stats.pop().unwrap();
    assert_eq!(csp.hostname, "a_host");
    assert_eq!(csp.env, "an_env");

    assert_eq!(csp.stats.len(), 1);
    let mut csb = csp.stats.pop().unwrap();

    let cgs = csb.stats.pop().unwrap();
    assert_eq!(cgs.hits, 1);
    assert_eq!(cgs.top_level_hits, 1);
    assert_eq!(cgs.errors, 1);
    assert_eq!(cgs.duration, 1_000_000);
    assert_eq!(cgs.name, "a_name");
    assert_eq!(cgs.resource, "a_resource");
    assert_eq!(cgs.service, "a_service");

    let ok_summary = ddsketch_full::DdSketch::decode(&cgs.ok_summary[..]).unwrap();
    let error_summary = ddsketch_full::DdSketch::decode(&cgs.error_summary[..]).unwrap();

    assert_eq!(ok_summary.mapping.unwrap().interpolation, 0);
    // No value there because the mocked span has an error field > 0
    assert_eq!(ok_summary.zero_count, 0.0);
    assert_eq!(
        ok_summary
            .positive_values
            .as_ref()
            .unwrap()
            .bin_counts
            .len(),
        0
    );
    assert_eq!(
        ok_summary
            .negative_values
            .as_ref()
            .unwrap()
            .bin_counts
            .len(),
        0
    );

    assert_eq!(error_summary.mapping.unwrap().interpolation, 0);
    // We should have a single positive value
    assert_eq!(error_summary.zero_count, 0.0);
    assert_eq!(
        error_summary
            .positive_values
            .as_ref()
            .unwrap()
            .bin_counts
            .len(),
        1
    );
    assert_eq!(
        error_summary
            .negative_values
            .as_ref()
            .unwrap()
            .bin_counts
            .len(),
        0
    );
}

#[tokio::test]
async fn multiple_traces() {
    let mut t1 = simple_trace_event("trace_1".to_string());
    t1.metadata_mut().set_datadog_api_key(Arc::from("a_key"));
    let mut t2 = simple_trace_event("trace_2".to_string());
    t2.metadata_mut().set_datadog_api_key(Arc::from("a_key"));

    let events = vec![Event::Trace(t1), Event::Trace(t2)];
    let rx = start_test(BatchStatus::Delivered, StatusCode::OK, events).await;

    let mut output = rx.take(2).collect::<Vec<_>>().await;

    let stats = output.pop();
    let trace = output.pop();

    assert!(trace.is_some());
    assert!(stats.is_some());

    let (trace_parts, trace_body) = trace.unwrap();
    assert_eq!(
        trace_parts.headers.get("Content-Type").unwrap(),
        "application/x-protobuf"
    );
    assert_eq!(trace_parts.headers.get("DD-API-KEY").unwrap(), "a_key");

    let mut decoded_payload = dd_proto::AgentPayload::decode(trace_body).unwrap();
    assert_eq!(decoded_payload.tracer_payloads.len(), 2);
    assert_eq!(decoded_payload.host_name, "a_host");
    assert_eq!(decoded_payload.env, "an_env");

    for t in ["trace_2", "trace_1"] {
        let mut tracer_payload = decoded_payload.tracer_payloads.pop().unwrap();
        assert_eq!(tracer_payload.chunks.len(), 1);
        let mut chunk = tracer_payload.chunks.pop().unwrap();
        assert_eq!(chunk.spans.len(), 1);
        validate_simple_span(&chunk.spans.pop().unwrap(), t);
    }

    let (stats_parts, stats_body) = stats.unwrap();
    assert_eq!(
        stats_parts.headers.get("Content-Type").unwrap(),
        "application/msgpack"
    );
    assert_eq!(stats_parts.headers.get("DD-API-KEY").unwrap(), "a_key");

    let mut sp: StatsPayload = rmp_serde::from_slice(&stats_body).unwrap();
    assert_eq!(sp.agent_hostname, "a_host");
    assert_eq!(sp.agent_env, "an_env");
    assert_eq!(sp.agent_version, "1.23456");
    assert_eq!(sp.stats.len(), 1);

    let mut csp = sp.stats.pop().unwrap();
    assert_eq!(csp.hostname, "a_host");
    assert_eq!(csp.env, "an_env");
    assert_eq!(csp.stats.len(), 1);

    let mut csb = csp.stats.pop().unwrap();
    // Ensure we got separate ClientStatsBucket for different traces
    assert_eq!(csb.stats.len(), 2);

    let cgs_trace_2 = csb.stats.pop().unwrap();
    assert_eq!(cgs_trace_2.hits, 1);
    assert_eq!(cgs_trace_2.top_level_hits, 1);
    assert_eq!(cgs_trace_2.errors, 1);
    assert_eq!(cgs_trace_2.duration, 1_000_000);
    assert_eq!(cgs_trace_2.name, "a_name");
    assert_eq!(cgs_trace_2.resource, "trace_2");
    assert_eq!(cgs_trace_2.service, "a_service");

    let cgs_trace_1 = csb.stats.pop().unwrap();
    assert_eq!(cgs_trace_1.hits, 1);
    assert_eq!(cgs_trace_1.top_level_hits, 1);
    assert_eq!(cgs_trace_1.errors, 1);
    assert_eq!(cgs_trace_1.duration, 1_000_000);
    assert_eq!(cgs_trace_1.name, "a_name");
    assert_eq!(cgs_trace_1.resource, "trace_1");
    assert_eq!(cgs_trace_1.service, "a_service");
}

#[tokio::test]
async fn global_options() {
    let config = indoc! {r#"
            compression = "none"
        "#};
    let cx = SinkContext {
        extra_context: ExtraContext::single_value(datadog::Options {
            api_key: Some("global-key".to_string().into()),
            ..Default::default()
        }),
        ..SinkContext::default()
    };
    let (mut config, cx) = load_sink_with_context::<DatadogTracesConfig>(config, cx).unwrap();

    let (_guard, addr) = next_addr();
    // Swap out the endpoint so we can force send it
    // to our local server
    let endpoint = format!("http://{addr}");
    config.local_dd_common.endpoint = Some(endpoint.clone());

    let (sink, _) = config.build(cx).await.unwrap();

    let (rx, _trigger, server) = build_test_server_status(addr, StatusCode::OK);
    crate::spawn_in_current_span(server);

    let t = simple_trace_event("a_resource".to_string());
    let events = stream::iter(vec![Event::Trace(t)]);

    run_and_assert_sink_compliance(sink, events, &SINK_TAGS).await;

    let keys = rx
        .take(1)
        .map(|r| r.0.headers.get("DD-API-KEY").unwrap().clone())
        .collect::<Vec<_>>()
        .await;

    assert!(
        keys.iter()
            .all(|value| value.to_str().unwrap() == "global-key")
    );
}

#[tokio::test]
async fn override_global_options() {
    let config = indoc! {r#"
            default_api_key = "local-key"
            compression = "none"
        "#};

    // Set a global key option, which should be overridden by the option in the component configuration.
    let cx = SinkContext {
        extra_context: ExtraContext::single_value(datadog::Options {
            api_key: Some("global-key".to_string().into()),
            ..Default::default()
        }),
        ..SinkContext::default()
    };
    let (mut config, cx) = load_sink_with_context::<DatadogTracesConfig>(config, cx).unwrap();

    let (_guard, addr) = next_addr();
    // Swap out the endpoint so we can force send it
    // to our local server
    let endpoint = format!("http://{addr}");
    config.local_dd_common.endpoint = Some(endpoint.clone());

    let (sink, _) = config.build(cx).await.unwrap();

    let (rx, _trigger, server) = build_test_server_status(addr, StatusCode::OK);
    crate::spawn_in_current_span(server);

    let t = simple_trace_event("a_resource".to_string());
    let events = stream::iter(vec![Event::Trace(t)]);

    run_and_assert_sink_compliance(sink, events, &SINK_TAGS).await;

    let keys = rx
        .take(1)
        .map(|r| r.0.headers.get("DD-API-KEY").unwrap().clone())
        .collect::<Vec<_>>()
        .await;

    assert!(
        keys.iter()
            .all(|value| value.to_str().unwrap() == "local-key")
    );
}

#[tokio::test]
async fn disable_apm_stats_sends_no_stats_payload() {
    let mut t = simple_trace_event("a_resource".to_string());
    t.metadata_mut().set_datadog_api_key(Arc::from("a_key"));
    let events = vec![Event::Trace(t)];
    let rx = start_test_with_config(
        "disable_apm_stats = true",
        BatchStatus::Delivered,
        StatusCode::OK,
        events,
    )
    .await;

    // The test server is shut down once the sink has run, so the stream ends after the
    // requests it received.
    let output = rx.collect::<Vec<_>>().await;
    assert_eq!(output.len(), 1);
    let (trace_parts, _) = &output[0];
    assert_eq!(trace_parts.uri.path(), "/api/v0.2/traces");
}
