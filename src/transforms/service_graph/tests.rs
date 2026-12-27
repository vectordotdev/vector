use vector_lib::event::{
    Metric, MetricKind, MetricValue, TraceEvent as LegacyTrace, TraceLayout,
    typed_trace::{Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};
use vector_lib::opentelemetry::{
    metrics::metric_event_to_export_request,
    proto::metrics::v1::{AggregationTemporality, ExponentialHistogramDataPoint, metric::Data},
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
fn rejects_invalid_limits_and_duplicate_dimensions() {
    let mut config = ServiceGraphConfig::default();
    assert!(config.validate().is_ok());
    config.store.max_items = 0;
    assert!(config.validate().is_err());
    config.store.max_items = 1;
    config.dimensions = vec!["http.method".into(), "http.method".into()];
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
        ("client_http.method", "POST"),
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
fn consumer_and_producer_ttls_start_at_their_own_arrivals() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut consumer = event(1, SpanKind::Consumer, "worker");
    graph.record(&consumer, at(0));
    consumer.spans_mut()[0].span_id = SpanId::new(3).unwrap();
    graph.record(&consumer, at(1800));
    graph.expire(at(2000));
    graph.record(&event(1, SpanKind::Producer, "queue"), at(2100));
    consumer.spans_mut()[0].span_id = SpanId::new(4).unwrap();
    graph.record(&consumer, at(4000));
    graph.finish();
    counter(&graph, UNPAIRED, 1.0);
    counter(&graph, REQUESTS, 2.0);
}

fn linked_consumer(trace: u128) -> TraceEvent {
    use vector_lib::event::typed_trace::{
        Attributes, DroppedCount, OtlpSpanFlags, SpanLink, TraceState,
    };
    let mut consumer = event(trace, SpanKind::Consumer, "worker");
    consumer.spans_mut()[0].links.push(SpanLink {
        trace_id: TraceId::new(1).unwrap(),
        span_id: SpanId::new(1).unwrap(),
        trace_state: TraceState::default(),
        flags: OtlpSpanFlags::default(),
        attributes: Attributes::default(),
        dropped_attributes_count: DroppedCount::default(),
    });
    consumer
}

#[test]
fn same_span_id_in_distinct_consumer_traces_is_not_a_duplicate() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    graph.record(&linked_consumer(2), now);
    graph.record(&linked_consumer(3), now);
    graph.record(&event(1, SpanKind::Producer, "queue"), now);
    graph.finish();
    counter(&graph, REQUESTS, 2.0);
}

#[test]
fn repeated_links_to_one_producer_count_once() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut consumer = linked_consumer(2);
    let links = &mut consumer.spans_mut()[0].links;
    links.push(links[0].clone());
    graph.record(&event(1, SpanKind::Producer, "queue"), now);
    graph.record(&consumer, now);
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
}

#[tokio::test(start_paused = true)]
async fn idle_input_expires_and_flushes_without_waiting_for_shutdown() {
    let graph = Box::new(Graph::new(ServiceGraphConfig {
        store_expiration_loop_ms: 100,
        metrics_flush_interval_ms: 750,
        ..Default::default()
    }));
    let input = futures::stream::iter([flattened()])
        .chain(futures::stream::pending())
        .boxed();
    let mut output = graph.transform(input);
    let start = Instant::now();
    let first = tokio::time::timeout(Duration::from_secs(3), output.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.as_metric().name(), REQUESTS);
    assert_eq!(
        first.as_metric().tag_value("server").as_deref(),
        Some("unknown")
    );
    assert_eq!(start.elapsed(), Duration::from_millis(2250));
}

#[tokio::test]
async fn both_inputs_wait_for_all_metrics_and_observe_delivery_errors() {
    use crate::event::{BatchNotifier, BatchStatus, EventStatus};

    let (client, mut client_rx) = BatchNotifier::new_with_receiver();
    let (server, mut server_rx) = BatchNotifier::new_with_receiver();
    let input = futures::stream::iter([
        flattened().with_batch_notifier(&client),
        preserved().with_batch_notifier(&server),
    ])
    .boxed();
    drop((client, server));
    let graph = Box::new(Graph::new(ServiceGraphConfig::default()));
    let mut output: Vec<_> = graph.transform(input).collect().await;
    assert_eq!(output.len(), 3);
    let last = output.pop().unwrap();
    for metric in output {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    assert!(client_rx.try_recv().is_err());
    assert!(server_rx.try_recv().is_err());
    last.metadata().update_status(EventStatus::Errored);
    drop(last);
    assert_eq!(client_rx.try_recv(), Ok(BatchStatus::Errored));
    assert_eq!(server_rx.try_recv(), Ok(BatchStatus::Errored));
}

#[test]
fn duplicate_does_not_extend_deadline_or_evict_another_request() {
    let start = Instant::now();
    let mut config = ServiceGraphConfig::default();
    config.store.max_items = 2;
    let mut graph = Graph::new(config);
    let first = event(1, SpanKind::Client, "shop");
    graph.record(&first, start);
    graph.record(
        &event(2, SpanKind::Client, "shop"),
        start + Duration::from_secs(1),
    );
    graph.record(&first, start + Duration::from_millis(1999));
    graph.expire(start + Duration::from_secs(2));
    graph.metrics.flush();
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(
        metric(&graph, REQUESTS)
            .tag_value("connection_type")
            .as_deref(),
        Some("virtual_node")
    );
    graph.metrics.ready.clear();
    graph.record(
        &event(2, SpanKind::Server, "api"),
        start + Duration::from_secs(2),
    );
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(graph.metrics.ready.len(), 3);
}

#[test]
fn fan_out_at_capacity_drops_only_excess_and_reclaims_slots() {
    let mut config = ServiceGraphConfig::default();
    config.store.max_items = 256;
    let mut graph = Graph::new(config);
    let start = Instant::now();
    for i in 2..=258 {
        graph.record(&linked_consumer(i), start);
    }
    graph.record(&event(1, SpanKind::Producer, "queue"), start);
    graph.record(&linked_consumer(259), start);
    graph.expire(start + Duration::from_secs(2));
    graph.finish();
    counter(&graph, REQUESTS, 257.0);
    counter(&graph, DROPPED, 1.0);
    assert_eq!(graph.metrics.ready.len(), 4);
}

#[test]
fn resource_attributes_win_and_distinct_dimension_names_are_preserved() {
    let config = ServiceGraphConfig {
        dimensions: vec!["http.method".into(), "http_method".into()],
        ..Default::default()
    };
    config.validate().unwrap();
    let mut graph = Graph::new(config);
    let mut client = event(1, SpanKind::Client, "api");
    client
        .resource_mut()
        .attributes
        .insert("db.name", "ledger".into());
    client
        .resource_mut()
        .attributes
        .insert("http.method", "GET".into());
    let attrs = &mut client.spans_mut()[0].attributes;
    attrs.insert("db.name", "ignored".into());
    attrs.insert("http.method", "POST".into());
    attrs.insert("http_method", "other".into());
    graph.record(&client, Instant::now());
    graph.finish();
    let tags = metric(&graph, REQUESTS).tags().unwrap();
    assert_eq!(tags.get("client_http.method"), Some("GET"));
    assert_eq!(tags.get("client_http_method"), Some("other"));
    assert_eq!(tags.get("server"), Some("ledger"));
}

#[test]
fn otlp_points_share_the_collection_time_of_their_flush() {
    for size in [0, 32] {
        let mut graph = Graph::new(ServiceGraphConfig {
            exponential_histogram_max_size: size,
            ..Default::default()
        });
        let now = Instant::now();
        graph.record(&event(1, SpanKind::Client, "shop"), now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
        graph.finish();

        assert_eq!(graph.metrics.ready.len(), 3);
        let timestamp = metric(&graph, REQUESTS).timestamp().unwrap();
        let expected = u64::try_from(timestamp.timestamp_nanos_opt().unwrap()).unwrap();
        assert_ne!(expected, 0);
        for metric in graph.metrics.ready {
            let request = metric_event_to_export_request(metric).unwrap();
            let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
            let actual = match exported.data.as_ref().unwrap() {
                Data::Sum(sum) => sum.data_points[0].time_unix_nano,
                Data::Histogram(h) => h.data_points[0].time_unix_nano,
                Data::ExponentialHistogram(h) => h.data_points[0].time_unix_nano,
                _ => panic!("unexpected service graph metric"),
            };
            assert_eq!(actual, expected);
        }
    }
}

fn exponential_point(metric: &Metric) -> ExponentialHistogramDataPoint {
    let request = metric_event_to_export_request(metric.clone()).unwrap();
    let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    assert_eq!(exported.unit, "s");
    let Some(Data::ExponentialHistogram(histogram)) = &exported.data else {
        panic!("expected native OTLP exponential histogram");
    };
    assert_eq!(
        histogram.aggregation_temporality,
        AggregationTemporality::Delta as i32
    );
    assert_eq!(histogram.data_points.len(), 1);
    histogram.data_points[0].clone()
}

#[test]
fn exponential_latency_matches_alloy_in_both_arrival_orders() {
    for reverse in [false, true] {
        let mut graph = Graph::new(ServiceGraphConfig {
            exponential_histogram_max_size: 32,
            ..Default::default()
        });
        let mut durations = [
            0, 1, 2, 3, 4, 5, 6, 8, 10, 50, 100, 200, 400, 800, 1000, 1400, 2000, 5000, 10_000,
            15_000, 15_001,
        ];
        if reverse {
            durations.reverse();
        }
        let now = Instant::now();
        for ms in durations {
            let mut client = event(1, SpanKind::Client, "load");
            client.spans_mut()[0].duration = Duration::from_millis(ms);
            let mut server = event(1, SpanKind::Server, "store");
            server.spans_mut()[0].duration = Duration::ZERO;
            graph.record(&client, now);
            graph.record(&server, now);
        }
        graph.finish();
        let client = exponential_point(metric(&graph, CLIENT));
        assert_eq!(client.count, 21);
        assert_eq!(client.zero_count, 1);
        assert_eq!(client.scale, 1);
        assert_eq!(client.min, Some(0.0));
        assert_eq!(client.max, Some(15.001));
        assert!((client.sum.unwrap() - 50.99).abs() < 1e-10);
        let positive = client.positive.unwrap();
        assert_eq!(positive.offset, -20);
        assert_eq!(
            positive.bucket_counts,
            [
                1, 0, 1, 1, 2, 1, 2, 0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 2, 1, 1, 0, 0, 1, 0, 1, 2
            ]
        );
        let server = exponential_point(metric(&graph, SERVER));
        assert_eq!(server.scale, 0);
        assert_eq!(server.zero_count, 21);
        assert_eq!(server.positive.unwrap().bucket_counts, Vec::<u64>::new());
    }
}

#[test]
fn exponential_histogram_limits_and_mode_selection() {
    let mut config = ServiceGraphConfig::default();
    for size in [0, 2, 32, 16_384] {
        config.exponential_histogram_max_size = size;
        assert!(config.validate().is_ok());
    }
    for size in [1, 16_385, usize::MAX] {
        config.exponential_histogram_max_size = size;
        assert!(config.validate().is_err());
    }
    config.exponential_histogram_max_size = 32;
    config.latency_histogram_buckets = vec![0.5];
    assert!(config.validate().is_err());
}

#[test]
fn exponential_histograms_are_bounded_and_reset_at_flush() {
    let mut graph = Graph::new(ServiceGraphConfig {
        exponential_histogram_max_size: 2,
        ..Default::default()
    });
    let now = Instant::now();
    for duration in [
        Duration::from_nanos(1),
        Duration::MAX,
        Duration::ZERO,
        Duration::from_secs(1),
    ] {
        let mut client = event(1, SpanKind::Client, "shop");
        client.spans_mut()[0].duration = duration;
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
    }
    graph.metrics.flush();
    let point = exponential_point(metric(&graph, CLIENT));
    assert_eq!(point.positive.unwrap().bucket_counts, [2, 1]);
    assert_eq!(point.zero_count, 1);
    graph.metrics.ready.clear();
    let mut client = event(2, SpanKind::Client, "shop");
    client.spans_mut()[0].duration = Duration::from_secs(1);
    graph.record(&client, now);
    graph.record(&event(2, SpanKind::Server, "store"), now);
    graph.finish();
    let point = exponential_point(metric(&graph, CLIENT));
    assert_eq!(point.count, 1);
    assert_eq!(point.scale, 20);
    assert_eq!(point.positive.unwrap().offset, -1);
}

#[test]
fn edited_histogram_uses_explicit_otlp_buckets() {
    let mut graph = Graph::new(ServiceGraphConfig {
        exponential_histogram_max_size: 32,
        ..Default::default()
    });
    let now = Instant::now();
    graph.record(&event(1, SpanKind::Client, "shop"), now);
    graph.record(&event(1, SpanKind::Server, "store"), now);
    graph.finish();
    let mut client = metric(&graph, CLIENT).clone();
    let MetricValue::AggregatedHistogram { buckets, .. } = client.value_mut() else {
        panic!("expected ordinary Vector buckets");
    };
    buckets[1].upper_limit = 0.1;
    let request = metric_event_to_export_request(client).unwrap();
    let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    let Some(Data::Histogram(histogram)) = &exported.data else {
        panic!("a new layout invalidates the exponential hint");
    };
    assert_eq!(histogram.data_points[0].explicit_bounds, [0.0, 0.1]);
}
