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

impl Graph {
    fn record(&mut self, trace: &TraceEvent, now: Instant) {
        self.expire(now);
        self.begin_input();
        for span in trace.spans() {
            for pair in self.record_span(trace, span, now) {
                self.record_pair(pair);
            }
        }
        self.finish_input(trace.metadata().finalizers());
    }

    fn expire(&mut self, now: Instant) {
        while self.expire_one(Some(now)) {}
    }

    fn finish(&mut self) {
        while self.expire_one(None) {}
        self.metrics.flush();
    }
}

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

#[test]
fn a_root_server_and_its_child_expire_independently_in_either_order() {
    let now = Instant::now();
    let mut root = event(1, SpanKind::Server, "root");
    root.spans_mut()[0].span_id = SpanId::new(1).unwrap();
    root.spans_mut()[0].parent_span_id = None;
    let child = event(1, SpanKind::Server, "child");
    for (first, second) in [(&root, &child), (&child, &root)] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        graph.record(first, now);
        graph.record(second, now);
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        counter(&graph, UNPAIRED, 1.0);
        assert_eq!(
            metric(&graph, REQUESTS).tag_value("server").as_deref(),
            Some("root")
        );
        assert_eq!(
            metric(&graph, UNPAIRED).tag_value("server").as_deref(),
            Some("child")
        );
    }
}

#[tokio::test]
async fn a_replayed_root_with_a_parent_still_follows_the_virtual_edge() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut server = event(1, SpanKind::Server, "api");
    server.spans_mut()[0].parent_span_id = None;
    graph.record(&server, now);
    graph.record(&event(1, SpanKind::Client, "shop"), now);

    let (batch, rx) = BatchNotifier::new_with_receiver();
    *server.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
    server.spans_mut()[0].parent_span_id = SpanId::new(1).ok();
    graph.record(&server, now);
    drop((batch, server));
    let mut actual = event(1, SpanKind::Server, "real");
    actual.spans_mut()[0].span_id = SpanId::new(3).unwrap();
    graph.record(&actual, now);
    graph.finish();
    let mut edges = Vec::new();
    for metric in graph.metrics.ready.drain(..) {
        let client = metric.tag_value("client").unwrap();
        if metric.name() == REQUESTS {
            edges.push((client.clone(), metric.tag_value("server").unwrap()));
        }
        metric.metadata().update_status(if client == "user" {
            EventStatus::Errored
        } else {
            EventStatus::Delivered
        });
    }
    edges.sort();
    assert_eq!(
        edges,
        [
            ("shop".to_owned(), "real".to_owned()),
            ("user".to_owned(), "api".to_owned())
        ]
    );
    assert_eq!(rx.await, BatchStatus::Errored);
}

#[test]
fn a_replayed_client_cannot_turn_a_pending_request_into_a_database_call() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut client = event(1, SpanKind::Client, "shop");
    graph.record(&client, now);
    client.spans_mut()[0]
        .attributes
        .insert("db.name", "orders".into());
    graph.record(&client, now);
    graph.record(&event(1, SpanKind::Server, "api"), now);
    graph.finish();
    assert_eq!(graph.metrics.ready.len(), 3);
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(
        metric(&graph, REQUESTS).tag_value("server").as_deref(),
        Some("api")
    );
}

#[test]
fn sibling_servers_use_the_last_latency_and_report_any_failure_to_all_inputs() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    let now = Instant::now();
    for error_first in [true, false] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let mut failed = event(1, SpanKind::Server, "failed");
        failed.spans_mut()[0].status = SpanStatus::Error("failed".into());
        let mut ok = event(1, SpanKind::Server, "ok");
        ok.spans_mut()[0].span_id = SpanId::new(3).unwrap();
        ok.spans_mut()[0].duration = Duration::from_millis(20);
        let (first, last, label, latency) = if error_first {
            (failed, ok, "ok", 0.020)
        } else {
            (ok, failed, "failed", 0.005)
        };
        let mut receivers = Vec::new();
        for mut trace in [first, last, event(1, SpanKind::Client, "client")] {
            let (batch, rx) = BatchNotifier::new_with_receiver();
            *trace.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
            graph.record(&trace, now);
            receivers.push(rx);
        }
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        counter(&graph, FAILED, 1.0);
        assert_eq!(
            metric(&graph, REQUESTS).tag_value("server").as_deref(),
            Some(label)
        );
        let MetricValue::AggregatedHistogram { count, sum, .. } = metric(&graph, SERVER).value()
        else {
            panic!("expected a histogram");
        };
        assert_eq!((*count, *sum), (1, Some(latency)));
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Errored);
        }
        for mut rx in receivers {
            assert_eq!(rx.try_recv(), Ok(BatchStatus::Errored));
        }
    }
}

#[test]
fn duplicate_servers_share_a_deadline_but_siblings_keep_their_own() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let start = Instant::now();
    let first = event(1, SpanKind::Server, "first");
    let mut second = event(1, SpanKind::Server, "second");
    second.spans_mut()[0].span_id = SpanId::new(3).unwrap();
    graph.record(&first, start);
    graph.record(&second, start + Duration::from_secs(1));
    graph.record(&first, start + Duration::from_secs(1));
    graph.record(
        &event(1, SpanKind::Client, "shop"),
        start + Duration::from_secs(2),
    );
    graph.finish();
    counter(&graph, UNPAIRED, 1.0);
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(
        metric(&graph, UNPAIRED).tag_value("server").as_deref(),
        Some("first")
    );
    assert_eq!(
        metric(&graph, REQUESTS).tag_value("server").as_deref(),
        Some("second")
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
    preserved_batch(vec![Value::Object(server_span())])
}

fn server_span() -> vrl::value::ObjectMap {
    use bytes::Bytes;
    vrl::objectmap! {
        "traceId" => Value::Bytes(Bytes::copy_from_slice(&1_u128.to_be_bytes())),
        "spanId" => Value::Bytes(Bytes::copy_from_slice(&2_u64.to_be_bytes())),
        "parentSpanId" => Value::Bytes(Bytes::copy_from_slice(&1_u64.to_be_bytes())),
        "name" => "serve",
        "kind" => 2_i64,
    }
}

fn preserved_batch(spans: Vec<Value>) -> Event {
    let mut trace = LegacyTrace::default();
    trace
        .metadata_mut()
        .set_trace_layout(TraceLayout::OtlpResourceSpans);
    let scope = vrl::objectmap! { "spans" => Value::Array(spans) };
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
    consumer.spans_mut()[0].parent_span_id = None;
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
        dimensions: vec![
            "http.method".into(),
            "http_method".into(),
            "host.name".into(),
        ],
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
    client
        .resource_mut()
        .attributes
        .insert("host.name", 42_i64.into());
    let attrs = &mut client.spans_mut()[0].attributes;
    attrs.insert("host.name", "ignored".into());
    attrs.insert("db.name", "ignored".into());
    attrs.insert("http.method", "POST".into());
    attrs.insert("http_method", "other".into());
    graph.record(&client, Instant::now());
    graph.finish();
    let tags = metric(&graph, REQUESTS).tags().unwrap();
    assert_eq!(tags.get("client_http.method"), Some("GET"));
    assert_eq!(tags.get("client_http_method"), Some("other"));
    assert_eq!(tags.get("server"), Some("ledger"));
    assert_eq!(tags.get("client_host.name"), Some("42"));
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
    buckets[1].upper_limit = 0.003;
    let request = metric_event_to_export_request(client).unwrap();
    let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    let Some(Data::Histogram(histogram)) = &exported.data else {
        panic!("a new layout invalidates the exponential hint");
    };
    assert_eq!(histogram.data_points[0].explicit_bounds[1], 0.003);
    assert_eq!(exported.unit, "s");
}

#[test]
fn duplicate_consumers_and_database_attributes_do_not_change_messaging_edges() {
    for producer_first in [true, false] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let now = Instant::now();
        let mut producer = event(1, SpanKind::Producer, "queue");
        producer.spans_mut()[0]
            .attributes
            .insert("db.name", "ignored".into());
        let mut consumer = linked_consumer(1);
        consumer.spans_mut()[0].parent_span_id = SpanId::new(1).ok();
        // An unrelated link must not hide the actual producer parent or
        // increment the unpaired counter when that link expires.
        consumer.spans_mut()[0].links[0].trace_id = TraceId::new(2).unwrap();
        if producer_first {
            graph.record(&producer, now);
        }
        graph.record(&consumer, now);
        if !producer_first {
            graph.record(&producer, now);
        }
        graph.record(&consumer, now);
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        assert_eq!(
            metric(&graph, REQUESTS)
                .tag_value("connection_type")
                .as_deref(),
            Some("messaging_system")
        );
        assert_eq!(graph.metrics.ready.len(), 3);
    }
}

#[test]
fn completed_pair_deduplication_ends_with_the_producer() {
    let mut graph = Graph::new(ServiceGraphConfig::default());
    for now in [Instant::now(), Instant::now() + Duration::from_secs(3)] {
        graph.record(&event(1, SpanKind::Producer, "queue"), now);
        for _ in 0..3 {
            graph.record(&linked_consumer(2), now);
        }
    }
    graph.finish();
    counter(&graph, REQUESTS, 2.0);
    assert_eq!(graph.metrics.ready.len(), 3);
}

#[test]
fn missing_links_count_a_consumer_once_and_release_all_slots() {
    let mut config = ServiceGraphConfig::default();
    config.store.max_items = 3;
    let mut graph = Graph::new(config);
    let now = Instant::now();
    let mut consumer = linked_consumer(4);
    for trace in 2..=3 {
        let mut link = consumer.spans()[0].links[0].clone();
        link.trace_id = TraceId::new(trace).unwrap();
        consumer.spans_mut()[0].links.push(link);
    }
    graph.record(&consumer, now);
    graph.expire(now + Duration::from_secs(2));
    graph.record(
        &event(5, SpanKind::Client, "api"),
        now + Duration::from_secs(3),
    );
    graph.record(
        &event(5, SpanKind::Server, "store"),
        now + Duration::from_secs(3),
    );
    graph.finish();
    counter(&graph, UNPAIRED, 1.0);
    counter(&graph, REQUESTS, 1.0);
    assert_eq!(graph.metrics.ready.len(), 4);
}

#[test]
fn adaptive_increments_merge_across_flushes_and_survive_disk_buffer_encoding() {
    use vector_lib::{ByteSizeOf, buffers::encoding::Encodable, event::EventArray};
    let mut graph = Graph::new(ServiceGraphConfig {
        exponential_histogram_max_size: 32,
        ..Default::default()
    });
    let mut increments = Vec::new();
    for (seconds, offset) in [(1, -1), (2, 1_048_575)] {
        let mut client = event(1, SpanKind::Client, "shop");
        client.spans_mut()[0].duration = Duration::from_secs(seconds);
        let now = Instant::now();
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
        graph.metrics.flush();
        let increment = metric(&graph, CLIENT).clone();
        assert!(increment.metadata().allocated_bytes() >= size_of::<u64>());
        let mut buf = Vec::new();
        EventArray::Metrics(vec![increment])
            .encode(&mut buf)
            .unwrap();
        let EventArray::Metrics(metrics) =
            EventArray::decode(EventArray::get_metadata(), buf.as_slice()).unwrap()
        else {
            panic!("expected a metric array");
        };
        let point = exponential_point(&metrics[0]);
        assert_eq!(point.positive.unwrap().offset, offset);
        increments.push(metrics[0].clone());
        graph.metrics.ready.clear();
    }
    let mut first = increments.remove(0);
    assert!(first.add(&increments[0]));
    let MetricValue::AggregatedHistogram { count, sum, .. } = first.value() else {
        panic!("expected aggregate");
    };
    assert_eq!(*count, 2);
    assert_eq!(*sum, Some(3.0));
    let request = metric_event_to_export_request(first).unwrap();
    assert!(matches!(
        request.resource_metrics[0].scope_metrics[0].metrics[0].data,
        Some(Data::Histogram(_))
    ));
}

#[test]
fn redistributing_counts_invalidates_the_adaptive_snapshot() {
    let mut graph = Graph::new(ServiceGraphConfig {
        exponential_histogram_max_size: 2,
        ..Default::default()
    });
    let now = Instant::now();
    for seconds in [1, 2] {
        let mut client = event(1, SpanKind::Client, "shop");
        client.spans_mut()[0].duration = Duration::from_secs(seconds);
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
    }
    graph.finish();
    let mut client = metric(&graph, CLIENT).clone();
    let MetricValue::AggregatedHistogram { buckets, .. } = client.value_mut() else {
        panic!("expected a histogram");
    };
    buckets[10].count = 0;
    buckets[12].count = 2;
    let request = metric_event_to_export_request(client).unwrap();
    let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    assert!(matches!(exported.data, Some(Data::Histogram(_))));
    assert_eq!(exported.unit, "s");
}

#[test]
fn overflow_reaches_datadog_sketches_and_otlp_in_both_modes() {
    use vector_lib::{event::metric::MetricSketch, metrics::AgentDDSketch};
    for size in [0, 32] {
        let mut graph = Graph::new(ServiceGraphConfig {
            exponential_histogram_max_size: size,
            ..Default::default()
        });
        let now = Instant::now();
        let mut client = event(1, SpanKind::Client, "shop");
        client.spans_mut()[0].duration = Duration::from_secs(20);
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
        graph.finish();
        let client = metric(&graph, CLIENT);
        let sketch = AgentDDSketch::transform_to_sketch(client.clone()).unwrap();
        let MetricValue::Sketch {
            sketch: MetricSketch::AgentDDSketch(sketch),
        } = sketch.value()
        else {
            panic!("expected a sketch");
        };
        assert_eq!(sketch.count(), 1);
        assert_eq!(sketch.sum(), Some(20.0));
        let request = metric_event_to_export_request(client.clone()).unwrap();
        let exported = &request.resource_metrics[0].scope_metrics[0].metrics[0];
        assert_eq!(exported.unit, "s");
        match exported.data.as_ref().unwrap() {
            Data::Histogram(h) => {
                let point = &h.data_points[0];
                assert_eq!(point.bucket_counts.last(), Some(&1));
                assert_eq!(
                    point.explicit_bounds,
                    graph.config.latency_histogram_buckets
                );
            }
            Data::ExponentialHistogram(h) => assert_eq!(h.data_points[0].count, 1),
            _ => panic!("expected latency histogram"),
        }
        let request = metric_event_to_export_request(metric(&graph, REQUESTS).clone()).unwrap();
        assert_eq!(
            request.resource_metrics[0].scope_metrics[0].metrics[0].unit,
            ""
        );
    }
}

#[test]
fn a_hot_acknowledged_series_flushes_early_and_reports_failure_to_every_input() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    let mut receivers = Vec::new();
    for _ in 0..=metrics::MAX_FINALIZERS {
        let (batch, rx) = BatchNotifier::new_with_receiver();
        receivers.push(rx);
        let mut client = event(1, SpanKind::Client, "shop");
        *client.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
    }
    assert_eq!(graph.metrics.ready.len(), 3);
    let last = graph.metrics.ready.pop().unwrap();
    for metric in graph.metrics.ready.drain(..) {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    assert!(receivers.iter_mut().all(|rx| rx.try_recv().is_err()));
    last.metadata().update_status(EventStatus::Errored);
    drop(last);
    let mut next = receivers.pop().unwrap();
    assert!(
        receivers
            .iter_mut()
            .all(|rx| rx.try_recv() == Ok(BatchStatus::Errored))
    );
    assert!(next.try_recv().is_err());
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    drop(graph);
    assert_eq!(next.try_recv(), Ok(BatchStatus::Delivered));
}

#[tokio::test]
async fn trace_inputs_and_metric_outputs_work_in_a_vector_topology() {
    use crate::{
        test_util::components::assert_transform_compliance, transforms::test::create_topology,
    };
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    Box::pin(assert_transform_compliance(async {
        let config = ServiceGraphConfig {
            metrics_flush_interval_ms: 0,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel(2);
        let (topology, mut out) = create_topology(ReceiverStream::new(rx), config).await;
        tx.send(flattened()).await.unwrap();
        tx.send(preserved()).await.unwrap();
        let mut names = Vec::new();
        for _ in 0..3 {
            let event = tokio::time::timeout(Duration::from_secs(5), out.recv())
                .await
                .unwrap()
                .unwrap();
            let metric = event.into_metric();
            assert_eq!(metric.tag_value("client").as_deref(), Some("caller"));
            assert_eq!(metric.tag_value("server").as_deref(), Some("api"));
            names.push(metric.name().to_owned());
        }
        names.sort();
        assert_eq!(names, [CLIENT, SERVER, REQUESTS]);
        drop(tx);
        topology.stop().await;
        assert_eq!(out.recv().await, None);
    }))
    .await;
}

fn conversion_errors(code: &str) -> f64 {
    vector_lib::metrics::Controller::get()
        .unwrap()
        .capture_metrics()
        .into_iter()
        .filter(|m| {
            m.name() == "component_errors_total"
                && m.tag_value("error_code").as_deref() == Some(code)
        })
        .filter_map(|m| match m.value() {
            MetricValue::Counter { value } => Some(*value),
            _ => None,
        })
        .sum()
}

#[tokio::test]
async fn malformed_span_and_unsupported_layout_do_not_discard_valid_siblings() {
    vector_lib::metrics::init_test();
    let layouts = conversion_errors("invalid_trace_layout");
    let ids = conversion_errors("invalid_identifier");
    let mut unrelated = flattened();
    unrelated
        .metadata_mut()
        .set_trace_layout(TraceLayout::Datadog);
    let mut invalid = server_span();
    invalid.insert(
        "spanId".into(),
        Value::Bytes(bytes::Bytes::from_static(&[0; 8])),
    );
    let batch = preserved_batch(vec![Value::Object(invalid), Value::Object(server_span())]);
    let graph = Box::new(Graph::new(ServiceGraphConfig::default()));
    let input = futures::stream::iter([unrelated, flattened(), batch]).boxed();
    let metrics: Vec<_> = graph.transform(input).collect().await;
    assert_eq!(conversion_errors("invalid_trace_layout"), layouts + 1.0);
    assert_eq!(conversion_errors("invalid_identifier"), ids + 1.0);
    assert_eq!(metrics.len(), 3);
    assert!(
        metrics
            .iter()
            .all(|m| m.as_metric().tag_value("server").as_deref() == Some("api"))
    );
}

#[tokio::test]
async fn capacity_flushes_a_single_preserved_trace_before_the_next_input() {
    use futures::FutureExt;

    let graph = Box::new(Graph::new(ServiceGraphConfig {
        max_series: 1,
        ..Default::default()
    }));
    let spans = (1_u64..=64)
        .map(|id| {
            let mut span = server_span();
            span.insert(
                "spanId".into(),
                Value::Bytes(bytes::Bytes::copy_from_slice(&id.to_be_bytes())),
            );
            span.insert("kind".into(), Value::Integer(3));
            let db = vrl::objectmap! {
                "key" => "db.name",
                "value" => Value::Object(vrl::objectmap! { "stringValue" => format!("db-{id}") }),
            };
            span.insert("attributes".into(), Value::Array(vec![Value::Object(db)]));
            Value::Object(span)
        })
        .collect();
    vector_lib::metrics::init_test();
    let before = conversion_errors("missing_service_name");
    let mut batch = preserved_batch(spans);
    // A second resource group acts as a processing marker. Its error must
    // not appear until downstream resumes polling past the first group.
    let Value::Array(groups) = batch
        .as_mut_trace()
        .get_mut(vrl::event_path!("resourceSpans"))
        .unwrap()
    else {
        unreachable!()
    };
    let scope = vrl::objectmap! { "spans" => Value::Array(vec![Value::Object(server_span())]) };
    groups.push(Value::Object(vrl::objectmap! {
        "scopeSpans" => Value::Array(vec![Value::Object(scope)]),
    }));
    let input = futures::stream::iter([batch])
        .chain(futures::stream::pending())
        .boxed();
    let mut output = graph.transform(input);
    // The final series is still buffered when the first 63 have been emitted.
    for id in 1..=63 {
        let events = tokio::time::timeout(
            Duration::from_secs(2),
            output.by_ref().take(3).collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        assert_eq!(events.len(), 3);
        let db = format!("db-{id}");
        for event in events {
            assert_eq!(
                event.as_metric().tag_value("server").as_deref(),
                Some(db.as_str())
            );
        }
    }
    assert_eq!(conversion_errors("missing_service_name"), before);
    assert!(output.next().now_or_never().is_none());
    assert_eq!(conversion_errors("missing_service_name"), before + 1.0);
}

#[test]
fn matching_a_link_releases_the_unrelated_parent_slot() {
    for producer_first in [true, false] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 2;
        let mut graph = Graph::new(config);
        let now = Instant::now();
        let producer = event(1, SpanKind::Producer, "queue");
        let mut consumer = linked_consumer(2);
        consumer.spans_mut()[0].parent_span_id = SpanId::new(1).ok();
        if producer_first {
            graph.record(&producer, now);
        }
        graph.record(&consumer, now);
        if !producer_first {
            graph.record(&producer, now);
        }
        graph.record(&event(3, SpanKind::Client, "api"), now);
        graph.record(&event(3, SpanKind::Server, "auth"), now);
        graph.finish();
        assert_eq!(graph.metrics.ready.len(), 6);
        assert_eq!(
            graph
                .metrics
                .ready
                .iter()
                .filter(|m| m.name() == REQUESTS)
                .count(),
            2
        );
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_at_the_flush_deadline_is_included_in_that_flush() {
    let graph = Box::new(Graph::new(ServiceGraphConfig {
        // The regular scan is later, so the flush itself must expire the client.
        store_expiration_loop_ms: 3000,
        metrics_flush_interval_ms: 2000,
        ..Default::default()
    }));
    let input = futures::stream::iter([flattened()])
        .chain(futures::stream::pending())
        .boxed();
    let start = Instant::now();
    let mut output = graph.transform(input);
    let event = tokio::time::timeout(Duration::from_millis(2100), output.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.as_metric().name(), REQUESTS);
    assert_eq!(start.elapsed(), Duration::from_secs(2));
}

#[test]
fn replay_cannot_switch_from_the_original_parent_to_a_later_link() {
    let now = Instant::now();
    for parent_first in [true, false] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let mut consumer = linked_consumer(2);
        consumer.spans_mut()[0].parent_span_id = SpanId::new(1).ok();
        let parent = event(2, SpanKind::Producer, "parent");
        if parent_first {
            graph.record(&parent, now);
        }
        graph.record(&consumer, now);
        if !parent_first {
            graph.record(&parent, now);
        }
        graph.record(&event(1, SpanKind::Producer, "late-link"), now);
        graph.record(&consumer, now);
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        assert_eq!(
            metric(&graph, REQUESTS).tag_value("client").as_deref(),
            Some("parent")
        );
        assert_eq!(
            graph
                .metrics
                .ready
                .iter()
                .filter(|m| m.name() == REQUESTS)
                .count(),
            1
        );
        counter(&graph, UNPAIRED, 1.0);
    }
}

#[test]
fn a_single_slot_keeps_both_a_link_and_a_fallback_parent_eligible() {
    for trace in [1, 2] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 1;
        let mut graph = Graph::new(config);
        let mut consumer = linked_consumer(2);
        consumer.spans_mut()[0].parent_span_id = SpanId::new(1).ok();
        let now = Instant::now();
        graph.record(&consumer, now);
        graph.record(&event(trace, SpanKind::Producer, "queue"), now);
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        assert_eq!(graph.metrics.ready.len(), 3);
    }
}

#[test]
fn a_partially_tracked_consumer_counts_as_one_capacity_drop_unless_matched() {
    for matched in [false, true] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 1;
        let mut graph = Graph::new(config);
        let mut consumer = linked_consumer(4);
        for trace in [2, 3] {
            let mut link = consumer.spans()[0].links[0].clone();
            link.trace_id = TraceId::new(trace).unwrap();
            consumer.spans_mut()[0].links.push(link);
        }
        let now = Instant::now();
        graph.record(&consumer, now);
        if matched {
            graph.record(&event(1, SpanKind::Producer, "queue"), now);
        }
        graph.finish();
        if matched {
            counter(&graph, REQUESTS, 1.0);
            assert_eq!(graph.metrics.ready.len(), 3);
        } else {
            counter(&graph, DROPPED, 1.0);
            assert_eq!(graph.metrics.ready.len(), 1);
        }
    }
}

#[tokio::test]
async fn consumer_retries_follow_in_flight_delivery_and_replace_failed_metrics() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for producer_first in [true, false] {
        // Simulate a source reload enabling acknowledgements after the first pair.
        for initially_acknowledged in [false, true] {
            let mut graph = Graph::new(ServiceGraphConfig::default());
            let now = Instant::now();
            let producer = event(1, SpanKind::Producer, "queue");
            let send = |graph: &mut Graph| {
                let (batch, rx) = BatchNotifier::new_with_receiver();
                let mut consumer = linked_consumer(2);
                *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
                graph.record(&consumer, now);
                rx
            };
            if producer_first {
                graph.record(&producer, now);
            }
            let original = if initially_acknowledged {
                Some(send(&mut graph))
            } else {
                graph.record(&linked_consumer(2), now);
                None
            };
            if !producer_first {
                graph.record(&producer, now);
            }
            graph.metrics.flush();
            let mut duplicate = send(&mut graph);
            assert!(duplicate.try_recv().is_err());
            let last = graph.metrics.ready.pop().unwrap();
            for metric in graph.metrics.ready.drain(..) {
                metric.metadata().update_status(EventStatus::Delivered);
            }
            last.metadata().update_status(EventStatus::Errored);
            drop(last);
            if let Some(original) = original {
                assert_eq!(original.await, BatchStatus::Errored);
            }
            assert_eq!(duplicate.await, BatchStatus::Errored);
            let mut retry = send(&mut graph);
            graph.metrics.flush();
            assert!(retry.try_recv().is_err());
            counter(&graph, REQUESTS, 1.0);
            assert_eq!(graph.metrics.ready.len(), 3);
            for metric in graph.metrics.ready.drain(..) {
                metric.metadata().update_status(EventStatus::Delivered);
            }
            assert_eq!(retry.await, BatchStatus::Delivered);
            assert_eq!(send(&mut graph).await, BatchStatus::Delivered);
            graph.finish();
            assert_eq!(graph.metrics.ready.len(), 0);
        }
    }
}

#[tokio::test]
async fn pending_duplicates_wait_for_the_original_endpoint_delivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};
    for kind in [SpanKind::Producer, SpanKind::Consumer, SpanKind::Client] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let now = Instant::now();
        let send = |graph: &mut Graph| {
            let (batch, rx) = BatchNotifier::new_with_receiver();
            let mut first = event(1, kind, "first");
            *first.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
            graph.record(&first, now);
            rx
        };
        let original = send(&mut graph);
        let mut duplicate = send(&mut graph);
        assert!(duplicate.try_recv().is_err());
        let peer = match kind {
            SpanKind::Producer => SpanKind::Consumer,
            SpanKind::Consumer => SpanKind::Producer,
            _ => SpanKind::Server,
        };
        graph.record(&event(1, peer, "peer"), now);
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Rejected);
        }
        assert_eq!(original.await, BatchStatus::Rejected);
        assert_eq!(duplicate.await, BatchStatus::Rejected);
    }
}

#[tokio::test]
async fn repeated_links_in_one_acknowledged_consumer_are_not_retries() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};
    let mut graph = Graph::new(ServiceGraphConfig::default());
    let now = Instant::now();
    graph.record(&event(1, SpanKind::Producer, "queue"), now);
    let (batch, rx) = BatchNotifier::new_with_receiver();
    let mut consumer = linked_consumer(2);
    *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
    let links = &mut consumer.spans_mut()[0].links;
    links.resize(metrics::MAX_FINALIZERS + 2, links[0].clone());
    graph.record(&consumer, now);
    drop((consumer, batch));
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    for metric in graph.metrics.ready.drain(..) {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    assert_eq!(rx.await, BatchStatus::Delivered);
}

#[tokio::test]
async fn copies_in_one_preserved_event_share_the_same_acknowledgement() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for producer_first in [true, false] {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let now = Instant::now();
        let producer = event(1, SpanKind::Producer, "queue");
        if producer_first {
            graph.record(&producer, now);
        }
        let send = |graph: &mut Graph| {
            let (batch, rx) = BatchNotifier::new_with_receiver();
            let mut consumer = linked_consumer(2);
            *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
            let spans = consumer.spans_mut();
            spans.resize(metrics::MAX_FINALIZERS + 2, spans[0].clone());
            graph.record(&consumer, now);
            rx
        };
        let original = send(&mut graph);
        let retry = send(&mut graph);
        if !producer_first {
            graph.record(&producer, now);
        }
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Delivered);
        }
        assert_eq!(original.await, BatchStatus::Delivered);
        assert_eq!(retry.await, BatchStatus::Delivered);
    }
}

#[tokio::test]
async fn a_multi_link_retry_waits_once_per_in_flight_series() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    // Each pair contributes a producer and a consumer observer. Cross the
    // early flush threshold so a retry has to follow two deliveries.
    let mut config = ServiceGraphConfig::default();
    config.store.max_items = metrics::MAX_FINALIZERS;
    let mut graph = Graph::new(config);
    let now = Instant::now();
    let mut consumer = linked_consumer(10_000);
    let links = &mut consumer.spans_mut()[0].links;
    links.resize(metrics::MAX_FINALIZERS / 2 + 1, links[0].clone());
    for (idx, link) in links.iter_mut().enumerate() {
        let trace = idx as u128 + 1;
        link.trace_id = TraceId::new(trace).unwrap();
        graph.record(&event(trace, SpanKind::Producer, "queue"), now);
    }
    graph.record(&consumer, now);
    assert_eq!(graph.metrics.ready.len(), 3);
    let (batch, mut rx) = BatchNotifier::new_with_receiver();
    *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
    graph.record(&consumer, now);
    drop((consumer, batch));
    for metric in graph.metrics.ready.drain(..) {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());
    graph.finish();
    counter(&graph, REQUESTS, 1.0);
    for metric in graph.metrics.ready.drain(..) {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    assert_eq!(rx.await, BatchStatus::Delivered);
}

#[tokio::test]
async fn distinct_consumers_in_one_replay_share_their_series_delivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for (producer_first, outcome, expected) in [
        (true, EventStatus::Delivered, BatchStatus::Delivered),
        (false, EventStatus::Delivered, BatchStatus::Delivered),
        (true, EventStatus::Rejected, BatchStatus::Rejected),
        (false, EventStatus::Rejected, BatchStatus::Rejected),
    ] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = metrics::MAX_FINALIZERS + 2;
        let mut graph = Graph::new(config);
        let now = Instant::now();
        let producer = event(1, SpanKind::Producer, "queue");
        if producer_first {
            graph.record(&producer, now);
        }
        let mut consumers = linked_consumer(2);
        let spans = consumers.spans_mut();
        spans.resize(metrics::MAX_FINALIZERS + 1, spans[0].clone());
        for (idx, span) in spans.iter_mut().enumerate() {
            span.span_id = SpanId::new(idx as u64 + 2).unwrap();
        }
        graph.record(&consumers, now);
        graph.metrics.flush();
        let available = graph.available_waiters();
        let (batch, mut rx) = BatchNotifier::new_with_receiver();
        *consumers.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&consumers, now);
        drop((consumers, batch));
        if producer_first {
            // Every consumer replays the very same in-flight delivery.
            assert_eq!(graph.metrics.ready.len(), 3);
            assert_eq!(graph.available_waiters(), available - 1);
        } else {
            graph.record(&producer, now);
        }
        graph.finish();
        assert!(rx.try_recv().is_err());
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(outcome);
        }
        assert_eq!(rx.await, expected);
    }
}

#[tokio::test]
async fn replaying_both_endpoints_observes_the_replacement_delivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for (producer_first, evict) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 1;
        let mut graph = Graph::new(config);
        let now = Instant::now();
        let mut trace = event(1, SpanKind::Producer, "queue");
        let consumer = event(1, SpanKind::Consumer, "queue");
        trace.spans_mut().push(consumer.spans()[0].clone());
        if !producer_first {
            trace.spans_mut().reverse();
        }
        graph.record(&trace, now);
        graph.metrics.flush();
        counter(&graph, REQUESTS, 1.0);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Errored);
        }

        if evict {
            graph.record(&linked_consumer(3), now);
            graph.metrics.flush();
            for metric in graph.metrics.ready.drain(..) {
                metric.metadata().update_status(EventStatus::Delivered);
            }
        }

        let (batch, mut rx) = BatchNotifier::new_with_receiver();
        *trace.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&trace, now);
        drop((trace, batch));
        graph.finish();
        counter(&graph, REQUESTS, 1.0);
        assert!(rx.try_recv().is_err());
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Delivered);
        }
        assert_eq!(rx.await, BatchStatus::Delivered);
    }
}

#[tokio::test]
async fn flattened_retries_share_only_their_own_batch_delivery() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for producer_first in [true, false] {
        // The producer-only batch sees both attempts. Rejection takes
        // precedence over an earlier transient error in Vector.
        for (status, expected, producer_only) in [
            (
                EventStatus::Delivered,
                BatchStatus::Delivered,
                BatchStatus::Errored,
            ),
            (
                EventStatus::Rejected,
                BatchStatus::Rejected,
                BatchStatus::Rejected,
            ),
        ] {
            let mut graph = Graph::new(ServiceGraphConfig::default());
            let now = Instant::now();
            let mut producer = event(1, SpanKind::Producer, "queue");
            let mut consumer = event(1, SpanKind::Consumer, "worker");
            graph.record(&producer, now);
            graph.record(&consumer, now);
            graph.metrics.flush();
            for metric in graph.metrics.ready.drain(..) {
                metric.metadata().update_status(EventStatus::Errored);
            }

            let (batch, mut rx) = BatchNotifier::new_with_receiver();
            *producer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
            *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
            let (first, last) = if producer_first {
                (producer, consumer)
            } else {
                (consumer, producer)
            };
            graph.record(&first, now);

            // An interleaved producer-only retry still needs the original result.
            let (other, other_rx) = BatchNotifier::new_with_receiver();
            let mut alone = event(1, SpanKind::Producer, "queue");
            *alone.metadata_mut() = EventMetadata::default().with_batch_notifier(&other);
            graph.record(&alone, now);
            graph.record(&last, now);
            drop((batch, first, last, other, alone));
            graph.finish();
            counter(&graph, REQUESTS, 1.0);
            assert!(rx.try_recv().is_err());
            for metric in graph.metrics.ready.drain(..) {
                metric.metadata().update_status(status);
            }
            assert_eq!(rx.await, expected);
            assert_eq!(other_rx.await, producer_only);
        }
    }
}

#[tokio::test]
async fn replay_replaces_every_failed_series_even_after_tokio_would_yield() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    // A spawned task has a cooperative budget. Exceed it in a single poll.
    tokio::spawn(async {
        let mut graph = Graph::new(ServiceGraphConfig::default());
        let now = Instant::now();
        let mut consumer = linked_consumer(201);
        let links = &mut consumer.spans_mut()[0].links;
        for id in 1..=200 {
            graph.record(&event(id, SpanKind::Producer, &format!("queue{id}")), now);
            if id > 1 {
                let mut link = links[0].clone();
                link.trace_id = TraceId::new(id).unwrap();
                links.push(link);
            }
        }
        graph.record(&consumer, now);
        graph.metrics.flush();
        assert_eq!(graph.metrics.ready.len(), 600);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Errored);
        }
        let (batch, rx) = BatchNotifier::new_with_receiver();
        *consumer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&consumer, now);
        drop((batch, consumer));
        graph.finish();
        assert_eq!(graph.metrics.ready.len(), 600);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Delivered);
        }
        assert_eq!(rx.await, BatchStatus::Delivered);
    })
    .await
    .unwrap();
}

#[test]
fn absolute_latency_uses_one_otlp_histogram_type_across_flushes() {
    use crate::sinks::util::buffer::metrics::MetricSet;

    let mut graph = Graph::new(ServiceGraphConfig {
        exponential_histogram_max_size: 32,
        ..Default::default()
    });
    let mut set = MetricSet::default();
    for (seconds, sum) in [(1, 1.0), (2, 3.0)] {
        let mut client = event(1, SpanKind::Client, "shop");
        client.spans_mut()[0].duration = Duration::from_secs(seconds);
        let now = Instant::now();
        graph.record(&client, now);
        graph.record(&event(1, SpanKind::Server, "store"), now);
        graph.metrics.flush();
        let absolute = set.make_absolute(metric(&graph, CLIENT).clone()).unwrap();
        let request = metric_event_to_export_request(absolute).unwrap();
        let output = &request.resource_metrics[0].scope_metrics[0].metrics[0];
        assert_eq!(output.unit, "s");
        let Some(Data::Histogram(histogram)) = &output.data else {
            panic!("expected an explicit cumulative histogram");
        };
        assert_eq!(
            histogram.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        assert_eq!(histogram.data_points[0].count, seconds);
        assert_eq!(histogram.data_points[0].sum, Some(sum));
        graph.metrics.ready.clear();
    }
}

#[tokio::test]
async fn replay_of_a_partly_matched_consumer_ignores_unrelated_failures() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for producer_first in [true, false] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 3;
        let mut graph = Graph::new(config);
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        let last = later + Duration::from_millis(1);
        let mut producer = event(1, SpanKind::Producer, "queue");
        let mut consumer = linked_consumer(1);
        let links = &mut consumer.spans_mut()[0].links;
        for id in [2, 3] {
            let mut link = links[0].clone();
            link.trace_id = TraceId::new(id).unwrap();
            links.push(link);
        }
        graph.record(&event(2, SpanKind::Producer, "other"), now);

        if producer_first {
            graph.record(&producer, later);
            graph.record(&consumer, last);
        } else {
            graph.record(&consumer, later);
            graph.record(&producer, last);
        }
        graph.metrics.flush();
        assert_eq!(graph.metrics.ready.len(), 6);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Delivered);
        }

        // Unrelated failures evict the completed pair while the consumer
        // still waits on its other link.
        for id in [4, 5, 6] {
            graph.record(&linked_consumer(id), last);
        }
        graph.metrics.flush();
        counter(&graph, REQUESTS, 3.0);
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Errored);
        }

        producer.spans_mut().push(consumer.spans()[0].clone());
        if !producer_first {
            producer.spans_mut().reverse();
        }
        let (batch, mut rx) = BatchNotifier::new_with_receiver();
        *producer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&producer, last);
        drop((producer, batch));
        assert!(rx.try_recv().is_err());
        graph.finish();
        assert_eq!(graph.metrics.ready.len(), 0);
        assert_eq!(rx.await, BatchStatus::Delivered);
    }
}

#[tokio::test]
async fn a_duplicate_that_gets_a_store_slot_keeps_the_first_delivery_outcome() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    let mut config = ServiceGraphConfig::default();
    config.store.max_items = 2;
    let mut graph = Graph::new(config);
    let now = Instant::now();
    let mut producer = event(1, SpanKind::Producer, "queue");
    graph.record(&producer, now);
    let mut client = event(1, SpanKind::Client, "api");
    client.spans_mut()[0].span_id = SpanId::new(3).unwrap();
    graph.record(&client, now);

    // The first copy matches the producer but cannot wait for a second link.
    // A server frees a slot, so the second copy can wait for the missing link.
    let mut input = linked_consumer(1);
    let links = &mut input.spans_mut()[0].links;
    let mut missing = links[0].clone();
    missing.trace_id = TraceId::new(2).unwrap();
    links.push(missing);
    let consumer = input.spans()[0].clone();
    let mut server = event(1, SpanKind::Server, "worker").spans()[0].clone();
    server.span_id = SpanId::new(4).unwrap();
    server.parent_span_id = SpanId::new(3).ok();
    input.spans_mut().extend([server, consumer.clone()]);
    graph.record(&input, now);
    graph.metrics.flush();
    assert_eq!(graph.metrics.ready.len(), 6);
    for metric in graph.metrics.ready.drain(..) {
        let failed = metric.tag_value("client").as_deref() == Some("queue");
        metric.metadata().update_status(if failed {
            EventStatus::Errored
        } else {
            EventStatus::Delivered
        });
    }

    let (batch, mut rx) = BatchNotifier::new_with_receiver();
    *producer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
    producer.spans_mut().push(consumer);
    graph.record(&producer, now);
    drop((producer, batch));
    assert!(rx.try_recv().is_err());
    graph.finish();
    assert_eq!(graph.metrics.ready.len(), 0);
    assert_eq!(rx.await, BatchStatus::Errored);
}

#[tokio::test]
async fn fully_matched_duplicates_do_not_wait_twice_across_capacity_flushes() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    let mut graph = Graph::new(ServiceGraphConfig {
        max_series: 1,
        ..Default::default()
    });
    let now = Instant::now();
    graph.record(&event(1, SpanKind::Producer, "queue"), now);
    let (batch, rx) = BatchNotifier::new_with_receiver();
    let mut input = linked_consumer(2);
    *input.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
    let spans = input.spans_mut();
    let mut consumer = spans.pop().unwrap();
    // Alternating status forces a new series and delivery on every pair.
    for idx in 0..=metrics::MAX_FINALIZERS {
        consumer.span_id = SpanId::new(idx as u64 + 2).unwrap();
        consumer.status = if idx % 2 == 0 {
            SpanStatus::Error(String::new())
        } else {
            SpanStatus::default()
        };
        spans.extend([consumer.clone(), consumer.clone()]);
    }
    let available = graph.available_waiters();
    graph.record(&input, now);
    drop((input, batch));
    assert_eq!(graph.available_waiters(), available);
    graph.finish();
    for metric in graph.metrics.ready.drain(..) {
        metric.metadata().update_status(EventStatus::Delivered);
    }
    assert_eq!(rx.await, BatchStatus::Delivered);
}

#[tokio::test]
async fn replay_cannot_hide_the_failure_of_an_unmatched_producer() {
    use vector_lib::event::{BatchNotifier, BatchStatus, EventMetadata, EventStatus};

    for scenario in ["expired", "overflow", "new link"] {
        let mut config = ServiceGraphConfig::default();
        config.store.max_items = 3;
        config.store.ttl_ms = 100;
        let mut graph = Graph::new(config);
        let now = Instant::now();
        let mut producer = event(1, SpanKind::Producer, "queue");
        let mut consumer = linked_consumer(1);
        let links = &mut consumer.spans_mut()[0].links;
        for id in [2, 3] {
            let mut link = links[0].clone();
            link.trace_id = TraceId::new(id).unwrap();
            links.insert(0, link);
        }
        graph.record(&event(2, SpanKind::Producer, "other"), now);

        let replay_at = if scenario == "new link" {
            // The replay adds a producer that was live at admission but
            // was never referenced by the original consumer.
            graph.record(&producer, now);
            let new_link = consumer.spans_mut()[0].links.pop().unwrap();
            graph.record(&consumer, now + Duration::from_millis(1));
            consumer.spans_mut()[0].links.push(new_link);
            now + Duration::from_millis(2)
        } else if scenario == "overflow" {
            // No slot for link 1. Free one in the same batch, so the
            // producer has the same timestamp without matching the consumer.
            graph.record(&event(4, SpanKind::Client, "client"), now);
            graph.record(&consumer, now);
            graph.record(&event(4, SpanKind::Server, "server"), now);
            now
        } else {
            // Both producers expire just before the consumer. Reusing
            // the ID must not reuse the old pair's successful receipt.
            graph.record(&producer, now);
            graph.record(&consumer, now + Duration::from_millis(1));
            now + Duration::from_millis(100)
        };
        graph.metrics.flush();
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Delivered);
        }

        graph.record(&producer, replay_at);
        producer.spans_mut().push(consumer.spans()[0].clone());
        let (batch, mut rx) = BatchNotifier::new_with_receiver();
        *producer.metadata_mut() = EventMetadata::default().with_batch_notifier(&batch);
        graph.record(&producer, replay_at);
        drop((producer, batch));
        graph.finish();
        counter(&graph, UNPAIRED, 1.0);
        assert!(rx.try_recv().is_err());
        for metric in graph.metrics.ready.drain(..) {
            metric.metadata().update_status(EventStatus::Rejected);
        }
        assert_eq!(rx.await, BatchStatus::Rejected);
    }
}
