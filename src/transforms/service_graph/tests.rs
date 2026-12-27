use vector_lib::event::{
    Metric, MetricKind, MetricValue, TraceEvent as LegacyTrace, TraceLayout,
    typed_trace::{Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};
use vrl::value::Value;

use super::*;

const REQUESTS: &str = "traces_service_graph_request_total";
const FAILED: &str = "traces_service_graph_request_failed_total";
const CLIENT: &str = "traces_service_graph_request_client";
const SERVER: &str = "traces_service_graph_request_server";
const UNPAIRED: &str = "traces_service_graph_unpaired_spans_total";
const DROPPED: &str = "traces_service_graph_dropped_spans_total";

fn event(trace: u128, kind: SpanKind, service: &str) -> TraceEvent {
    let mut event = TraceEvent::new(TraceId::new(trace).unwrap());
    event.resource_mut().service = Some(service.to_owned());
    let outbound = matches!(kind, SpanKind::Client | SpanKind::Producer);
    let mut span = Span::new(SpanId::new(if outbound { 1 } else { 2 }).unwrap(), "op");
    span.kind = kind;
    if !outbound {
        span.parent_span_id = SpanId::new(1).ok();
    }
    span.duration = Duration::from_millis(if outbound { 50 } else { 5 });
    event.spans_mut().push(span);
    event
}

fn metric<'a>(graph: &'a Graph, name: &str) -> &'a Metric {
    graph
        .metrics
        .ready
        .iter()
        .find(|m| m.name() == name)
        .unwrap()
}

fn counter(graph: &Graph, name: &str, expected: f64) {
    let metric = metric(graph, name);
    assert_eq!(metric.kind(), MetricKind::Incremental);
    assert_eq!(metric.value(), &MetricValue::Counter { value: expected });
}

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<ServiceGraphConfig>();
}

#[test]
fn rejects_invalid_limits_and_ambiguous_dimensions() {
    let mut config = ServiceGraphConfig::default();
    assert!(config.validate().is_ok());
    config.store.max_items = 0;
    assert!(config.validate().is_err());
    config.store.max_items = 1;
    config.dimensions = vec!["http.method".into(), "http_method".into()];
    assert!(config.validate().is_err());
    config.dimensions.clear();
    for bounds in [
        vec![],
        vec![0.0],
        vec![1.0, 1.0],
        vec![0.2, 0.1],
        vec![f64::NAN],
    ] {
        config.latency_histogram_buckets = bounds;
        assert!(config.validate().is_err());
    }
}

#[test]
fn reversed_pairs_aggregate_with_dimensions_and_failure_on_either_side() {
    let mut graph = Graph::new(ServiceGraphConfig {
        dimensions: vec!["http.method".into(), "region".into()],
        ..Default::default()
    });
    let now = Instant::now();
    for trace in [1, 2] {
        let mut client = event(trace, SpanKind::Client, "shop");
        client.spans_mut()[0]
            .attributes
            .insert("http.method", "POST".into());
        let mut server = event(trace, SpanKind::Server, "cart");
        server
            .resource_mut()
            .attributes
            .insert("region", "us".into());
        if trace == 1 {
            server.spans_mut()[0].status = SpanStatus::Error("failed".into());
        } else {
            client.spans_mut()[0].status = SpanStatus::Error(String::new());
        }
        graph.record(&server, now);
        graph.record(&client, now);
    }
    graph.finish();
    assert_eq!(graph.metrics.ready.len(), 4);
    counter(&graph, REQUESTS, 2.0);
    counter(&graph, FAILED, 2.0);
    let tags = metric(&graph, REQUESTS).tags().unwrap();
    for (key, value) in [
        ("client", "shop"),
        ("server", "cart"),
        ("failed", "true"),
        ("connection_type", ""),
        ("client_http_method", "POST"),
        ("server_region", "us"),
    ] {
        assert_eq!(tags.get(key), Some(value));
    }
    for (name, index, expected) in [(CLIENT, 5, 0.1), (SERVER, 2, 0.01)] {
        let MetricValue::AggregatedHistogram {
            buckets,
            count,
            sum,
        } = metric(&graph, name).value()
        else {
            panic!("expected a histogram");
        };
        assert_eq!(*count, 2);
        assert_eq!(*sum, Some(expected));
        assert_eq!(buckets[index].count, 2);
        assert_eq!(buckets.iter().map(|b| b.count).sum::<u64>(), 2);
    }
}

#[test]
fn matching_is_trace_scoped_and_allowed_at_capacity() {
    let mut graph = Graph::new(ServiceGraphConfig {
        store: StoreConfig {
            max_items: 1,
            ttl_ms: 1000,
        },
        ..Default::default()
    });
    let now = Instant::now();
    graph.record(&event(1, SpanKind::Client, "frontend"), now);
    graph.record(&event(2, SpanKind::Server, "wrong"), now);
    graph.record(&event(1, SpanKind::Server, "right"), now);
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    counter(&graph, DROPPED, 1.0);
    assert_eq!(
        metric(&graph, REQUESTS).tag_value("server").as_deref(),
        Some("right")
    );
}

#[test]
fn producer_can_fan_out_in_both_arrival_orders() {
    for producer_first in [false, true] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let now = Instant::now();
        let producer = event(1, SpanKind::Producer, "queue");
        if producer_first {
            graph.record(&producer, now);
        }
        for id in [2, 3] {
            let mut consumer = event(1, SpanKind::Consumer, "worker");
            consumer.spans_mut()[0].span_id = SpanId::new(id).unwrap();
            graph.record(&consumer, now);
        }
        if !producer_first {
            graph.record(&producer, now);
        }
        graph.finish();
        assert_eq!(graph.metrics.ready.len(), 3);
        counter(&graph, REQUESTS, 2.0);
        assert_eq!(
            metric(&graph, REQUESTS)
                .tag_value("connection_type")
                .as_deref(),
            Some("messaging_system")
        );
    }
}

#[test]
fn database_is_immediate_and_uses_first_configured_name() {
    let mut graph = Graph::new(ServiceGraphConfig {
        database_name_attributes: vec!["db.namespace".into(), "db.name".into()],
        ..Default::default()
    });
    let mut span = event(1, SpanKind::Client, "orders");
    span.spans_mut()[0]
        .attributes
        .insert("db.name", "old".into());
    span.spans_mut()[0]
        .attributes
        .insert("db.namespace", "shop".into());
    graph.record(&span, Instant::now());
    graph.metrics.flush();
    let tags = metric(&graph, REQUESTS).tags().unwrap();
    assert_eq!(tags.get("server"), Some("shop"));
    assert_eq!(tags.get("connection_type"), Some("database"));
    assert_eq!(
        metric(&graph, CLIENT).value(),
        metric(&graph, SERVER).value()
    );
}

#[test]
fn ttl_prevents_late_matches_and_virtual_nodes_are_optional() {
    let now = Instant::now();
    let mut graph = Graph::new(ServiceGraphConfig {
        virtual_node_extra_label: true,
        ..Default::default()
    });
    let mut client = event(1, SpanKind::Client, "frontend");
    client.spans_mut()[0]
        .attributes
        .insert("peer.service", "remote".into());
    graph.record(&client, now);
    graph.record(
        &event(1, SpanKind::Server, "late"),
        now + Duration::from_secs(2),
    );
    graph.finish();
    counter(&graph, UNPAIRED, 1.0);
    let tags = metric(&graph, REQUESTS).tags().unwrap();
    assert_eq!(tags.get("virtual_node"), Some("server"));
    assert_eq!(tags.get("server"), Some("remote"));
    let mut graph = Graph::new(ServiceGraphConfig {
        virtual_node_peer_attributes: vec![],
        ..Default::default()
    });
    graph.record(&event(1, SpanKind::Client, "caller"), now);
    graph.finish();
    assert_eq!(graph.metrics.ready.len(), 1);
    counter(&graph, UNPAIRED, 1.0);
}

#[test]
fn root_server_creates_user_but_messaging_does_not_create_virtual_nodes() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut root = event(1, SpanKind::Server, "api");
    root.spans_mut()[0].parent_span_id = None;
    graph.record(&root, now);
    graph.record(&event(2, SpanKind::Producer, "sender"), now);
    graph.expire(now + Duration::from_secs(2));
    graph.metrics.flush();
    counter(&graph, UNPAIRED, 1.0);
    assert_eq!(
        metric(&graph, REQUESTS).tag_value("client").as_deref(),
        Some("user")
    );
}

fn flattened() -> Event {
    use vector_lib::opentelemetry::proto::{
        common::v1::{AnyValue, KeyValue, any_value},
        resource::v1::Resource,
        trace::v1::{ResourceSpans, ScopeSpans, Span as WireSpan},
    };
    ResourceSpans {
        resource: Some(Resource {
            attributes: vec![KeyValue {
                key: "service.name".into(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue("caller".into())),
                }),
            }],
            ..Default::default()
        }),
        scope_spans: vec![ScopeSpans {
            spans: vec![WireSpan {
                name: "call".into(),
                trace_id: 1_u128.to_be_bytes().to_vec(),
                span_id: 1_u64.to_be_bytes().to_vec(),
                kind: 3,
                end_time_unix_nano: 20_000_000,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
    .into_event_iter()
    .next()
    .unwrap()
}

fn preserved() -> Event {
    use bytes::Bytes;
    let mut trace = LegacyTrace::default();
    trace
        .metadata_mut()
        .set_trace_layout(TraceLayout::OtlpResourceSpans);
    let wire = vrl::objectmap! {
        "traceId" => Value::Bytes(Bytes::copy_from_slice(&1_u128.to_be_bytes())),
        "spanId" => Value::Bytes(Bytes::copy_from_slice(&2_u64.to_be_bytes())),
        "parentSpanId" => Value::Bytes(Bytes::copy_from_slice(&1_u64.to_be_bytes())),
        "name" => "serve",
        "kind" => 2_i64,
    };
    let scope = vrl::objectmap! { "spans" => Value::Array(vec![Value::Object(wire)]) };
    let attribute = vrl::objectmap! {
        "key" => "service.name",
        "value" => Value::Object(vrl::objectmap! { "stringValue" => "api" }),
    };
    let resource = vrl::objectmap! { "attributes" => Value::Array(vec![Value::Object(attribute)]) };
    let group = vrl::objectmap! {
        "resource" => Value::Object(resource),
        "scopeSpans" => Value::Array(vec![Value::Object(scope)]),
    };
    trace.insert(
        vrl::event_path!("resourceSpans"),
        Value::Array(vec![Value::Object(group)]),
    );
    Event::Trace(trace)
}

#[tokio::test]
async fn transform_pairs_both_otlp_layouts_and_flushes_on_shutdown() {
    let graph = Box::new(Graph::new(ServiceGraphConfig::default()));
    let input = futures::stream::iter([flattened(), preserved()]).boxed();
    let metrics: Vec<_> = graph
        .transform(input)
        .map(Event::into_metric)
        .collect()
        .await;
    assert_eq!(metrics.len(), 3);
    let tags = metrics[0].tags().unwrap();
    assert_eq!(tags.get("client"), Some("caller"));
    assert_eq!(tags.get("server"), Some("api"));
    assert_eq!(tags.get("connection_type"), Some(""));
}

#[test]
fn expired_entries_free_capacity_before_the_next_timer_tick() {
    let mut config = ServiceGraphConfig::default();
    config.store.max_items = 1;
    config.virtual_node_peer_attributes.clear();
    let mut graph = Graph::new(config);
    let now = Instant::now();
    let later = now + Duration::from_secs(3);
    graph.record(&event(1, SpanKind::Client, "expired"), now);
    graph.record(&event(2, SpanKind::Server, "api"), later);
    graph.record(&event(2, SpanKind::Client, "caller"), later);
    graph.finish();
    counter(&graph, UNPAIRED, 1.0);
    counter(&graph, REQUESTS, 1.0);
    assert!(!graph.metrics.ready.iter().any(|m| m.name() == DROPPED));
}

#[test]
fn series_limit_flushes_without_losing_the_next_edge() {
    let mut graph = Graph::new(ServiceGraphConfig {
        max_series: 1,
        ..Default::default()
    });
    let now = Instant::now();
    for (id, service) in [(1, "api"), (2, "billing")] {
        graph.record(&event(id, SpanKind::Client, "frontend"), now);
        graph.record(&event(id, SpanKind::Server, service), now);
    }
    assert_eq!(graph.metrics.ready.len(), 3);
    graph.finish();
    assert_eq!(graph.metrics.ready.len(), 6);
}

#[test]
fn linked_consumer_correlates_across_traces() {
    use vector_lib::event::typed_trace::SpanLink;
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut consumer = event(2, SpanKind::Consumer, "worker");
    consumer.spans_mut()[0].links.push(SpanLink {
        trace_id: TraceId::new(1).unwrap(),
        span_id: SpanId::new(1).unwrap(),
        trace_state: Default::default(),
        flags: Default::default(),
        attributes: Default::default(),
        dropped_attributes_count: Default::default(),
    });
    graph.record(&consumer, now);
    graph.record(&event(1, SpanKind::Producer, "queue"), now);
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(graph.metrics.ready.len(), 3);
}
