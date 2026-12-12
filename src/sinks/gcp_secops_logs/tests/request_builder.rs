use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    event::{BatchNotifier, BatchStatus, Event, MetricValue},
    event_test_util,
    metrics::{self, Controller},
};

use super::{
    base_config, body_json, config_with, decoded_data, decoded_messages, gunzip, log_event,
    log_event_at, logs, partition_key, request_builder, timestamp,
};
use crate::sinks::gcp_secops_logs::{
    request_builder::SecOpsLogsRequestBuilder, service::SecOpsLogsRequest,
};

fn build(config_yaml: &str, events: Vec<Event>) -> Vec<SecOpsLogsRequest> {
    request_builder(&config_with(config_yaml))
        .build_requests(&partition_key("AZURE_AD", None), events)
}

fn only_log(requests: &[SecOpsLogsRequest]) -> serde_json::Value {
    assert_eq!(requests.len(), 1);
    let body = body_json(&requests[0]);
    let logs = logs(&body);
    assert_eq!(logs.len(), 1);
    logs[0].clone()
}

fn keys(value: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

fn text_codec() -> &'static str {
    "encoding:\n  codec: text\n"
}

fn with_notifier(event: Event) -> (Event, vector_lib::event::BatchStatusReceiver) {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    (event.with_batch_notifier(&batch), receiver)
}

fn deliver(requests: Vec<SecOpsLogsRequest>) {
    for request in requests {
        request
            .finalizers
            .update_status(vector_lib::event::EventStatus::Delivered);
    }
}

#[test]
fn field_names_are_camel_case() {
    let config = config_with("labels:\n  sensor: s1\n");
    let requests = request_builder(&config).build_requests(
        &partition_key("AZURE_AD", Some("prod")),
        vec![log_event("a")],
    );

    let body = body_json(&requests[0]);
    assert_eq!(keys(&body), ["inlineSource"]);
    assert_eq!(keys(&body["inlineSource"]), ["logs"]);
    assert_eq!(
        keys(&logs(&body)[0]),
        [
            "collectionTime",
            "data",
            "environmentNamespace",
            "labels",
            "logEntryTime"
        ]
    );
}

#[test]
fn data_is_the_json_codec_output() {
    let log = only_log(&build("", vec![log_event("hello")]));
    let data: serde_json::Value = serde_json::from_slice(&decoded_data(&log)).unwrap();
    assert_eq!(data["message"], "hello");
}

#[test]
fn data_is_the_text_codec_output() {
    let requests = build(text_codec(), vec![log_event("hello \u{e9}")]);
    assert_eq!(decoded_messages(&requests[0]), ["hello \u{e9}"]);
}

#[test]
fn log_entry_time_is_the_event_time() {
    let time = timestamp("2026-11-17T10:00:00.123456Z");
    let log = only_log(&build("", vec![log_event_at("a", Some(time)).into()]));
    assert_eq!(log["logEntryTime"], "2026-11-17T10:00:00.123456Z");
    let collection_time = timestamp(log["collectionTime"].as_str().unwrap());
    assert!(collection_time > time);
}

#[test]
fn event_without_timestamp_uses_the_collection_time() {
    let before = Utc::now();
    let log = only_log(&build("", vec![log_event_at("a", None).into()]));
    assert_eq!(log["logEntryTime"], log["collectionTime"]);
    assert!(timestamp(log["logEntryTime"].as_str().unwrap()) >= before);
}

#[test]
fn future_timestamp_is_also_the_collection_time() {
    let future = Utc::now() + Duration::days(1);
    let log = only_log(&build("", vec![log_event_at("a", Some(future)).into()]));
    assert_eq!(log["logEntryTime"], log["collectionTime"]);
    assert_eq!(timestamp(log["collectionTime"].as_str().unwrap()), future);
}

#[test]
fn empty_namespace_is_omitted() {
    for namespace in [None, Some("")] {
        let requests = request_builder(&base_config())
            .build_requests(&partition_key("AZURE_AD", namespace), vec![log_event("a")]);
        let log = only_log(&requests);
        assert!(log.get("environmentNamespace").is_none(), "{namespace:?}");
    }
}

#[test]
fn namespace_is_sent_per_log() {
    let requests = request_builder(&base_config()).build_requests(
        &partition_key("AZURE_AD", Some("prod")),
        vec![log_event("a"), log_event("b")],
    );
    let body = body_json(&requests[0]);
    for log in logs(&body) {
        assert_eq!(log["environmentNamespace"], "prod");
    }
}

#[test]
fn labels_are_value_objects() {
    let log = only_log(&build(
        "labels:\n  sensor: s1\n  site: x\n",
        vec![log_event("a")],
    ));
    assert_eq!(
        log["labels"],
        serde_json::json!({"sensor": {"value": "s1"}, "site": {"value": "x"}})
    );

    let log = only_log(&build("labels: {}\n", vec![log_event("a")]));
    assert!(log.get("labels").is_none());
}

#[test]
fn forwarder_is_sent_only_when_set() {
    let body = body_json(&build("", vec![log_event("a")])[0]);
    assert!(body["inlineSource"].get("forwarder").is_none());

    let forwarder = "projects/p/locations/us/instances/i/forwarders/f";
    let requests = build(&format!("forwarder: {forwarder}\n"), vec![log_event("a")]);
    let body = body_json(&requests[0]);
    assert_eq!(body["inlineSource"]["forwarder"], forwarder);
}

#[test]
fn log_type_is_one_percent_encoded_path_segment() {
    let requests = request_builder(&base_config())
        .build_requests(&partition_key("A/B C", None), vec![log_event("a")]);
    assert!(
        requests[0]
            .uri
            .path()
            .ends_with("/logTypes/A%2FB%20C/logs:import"),
        "{}",
        requests[0].uri
    );
}

#[test]
fn import_url_has_the_instance_path() {
    let requests = build("", vec![log_event("a")]);
    assert_eq!(
        requests[0].uri.to_string(),
        format!(
            "https://us-chronicle.googleapis.com/v1/projects/p/locations/us/instances/{}/logTypes/AZURE_AD/logs:import",
            super::CUSTOMER_ID
        )
    );
}

#[test]
fn empty_log_type_uses_the_fallback() {
    let config = config_with("fallback_log_type: VECTOR_DEV\n");
    let requests =
        request_builder(&config).build_requests(&partition_key("", None), vec![log_event("a")]);
    assert!(
        requests[0]
            .uri
            .path()
            .ends_with("/logTypes/VECTOR_DEV/logs:import")
    );
}

#[tokio::test]
async fn empty_log_type_without_fallback_rejects_the_events() {
    event_test_util::clear_recorded_events();
    let (event, receiver) = with_notifier(log_event("a"));

    let requests =
        request_builder(&base_config()).build_requests(&partition_key("", None), vec![event]);

    assert!(requests.is_empty());
    assert_eq!(receiver.await, BatchStatus::Rejected);
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
}

#[test]
fn batch_over_the_limit_is_split() {
    let mut builder = request_builder(&config_with(text_codec()));
    builder.max_request_bytes = 1_000;
    let events: Vec<Event> = (0..20)
        .map(|i| log_event(&format!("{i:03}-{}", "x".repeat(96))))
        .collect();
    let sizes: HashMap<String, (usize, usize)> = events
        .iter()
        .map(|event| {
            let message = event
                .as_log()
                .get(vrl::event_path!("message"))
                .unwrap()
                .to_string_lossy();
            let message = message.into_owned();
            let sizes = (
                event.size_of(),
                event.estimated_json_encoded_size_of().get(),
            );
            (message, sizes)
        })
        .collect();

    let requests = builder.build_requests(&partition_key("AZURE_AD", None), events);

    assert!(requests.len() > 1, "{} requests", requests.len());
    let mut seen = HashSet::new();
    for request in &requests {
        assert!(request.body.len() <= 1_000, "{} bytes", request.body.len());
        let messages = decoded_messages(request);
        let metadata = &request.metadata;
        assert_eq!(metadata.event_count(), messages.len());
        assert_eq!(
            metadata.events_byte_size(),
            messages.iter().map(|m| sizes[m].0).sum::<usize>()
        );
        let json_size = metadata
            .events_estimated_json_encoded_byte_size()
            .size()
            .unwrap();
        assert_eq!(json_size.0, messages.len());
        assert_eq!(
            json_size.1.get(),
            messages.iter().map(|m| sizes[m].1).sum::<usize>()
        );
        assert_eq!(metadata.request_encoded_size(), request.body.len());
        assert_eq!(metadata.request_wire_size(), request.body.len());
        for message in messages {
            assert!(seen.insert(message), "an event is in two requests");
        }
    }
    assert_eq!(seen.len(), 20);
}

#[test]
fn compressed_request_sizes() {
    let requests = build("compression: gzip\n", vec![log_event("a"), log_event("b")]);
    let request = &requests[0];
    assert_eq!(request.content_encoding, Some("gzip"));
    let uncompressed = gunzip(&request.body);
    assert_eq!(request.metadata.request_encoded_size(), uncompressed.len());
    assert_eq!(request.metadata.request_wire_size(), request.body.len());
}

#[tokio::test]
async fn oversize_event_is_rejected_and_the_others_are_sent() {
    event_test_util::clear_recorded_events();
    let mut builder = request_builder(&config_with(text_codec()));
    builder.max_request_bytes = 1_000;
    let (small_1, small_1_status) = with_notifier(log_event("small-1"));
    let (large, large_status) = with_notifier(log_event(&"x".repeat(1_000)));
    let (small_2, small_2_status) = with_notifier(log_event("small-2"));

    let requests = builder.build_requests(
        &partition_key("AZURE_AD", None),
        vec![small_1, large, small_2],
    );

    assert_eq!(decoded_messages(&requests[0]), ["small-1", "small-2"]);
    assert_eq!(large_status.await, BatchStatus::Rejected);
    deliver(requests);
    assert_eq!(small_1_status.await, BatchStatus::Delivered);
    assert_eq!(small_2_status.await, BatchStatus::Delivered);
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
}

#[tokio::test]
async fn request_at_the_limit_is_kept_whole() {
    // A future time is also the collection time, so both bodies have the same length.
    let future = timestamp("2099-01-01T00:00:00Z");
    let event = |message| Event::from(log_event_at(message, Some(future)));
    let mut builder = request_builder(&config_with(text_codec()));
    let one = builder.build_requests(&partition_key("AZURE_AD", None), vec![event("a")]);
    builder.max_request_bytes = one[0].body.len();
    let (event, status) = with_notifier(event("b"));

    let requests = builder.build_requests(&partition_key("AZURE_AD", None), vec![event]);

    assert_eq!(requests[0].body.len(), builder.max_request_bytes);
    deliver(requests);
    assert_eq!(status.await, BatchStatus::Delivered);
}

fn reset_metrics() -> &'static Controller {
    metrics::init_test();
    let controller = Controller::get().unwrap();
    controller.reset();
    controller
}

fn discarded_events_total(controller: &Controller) -> f64 {
    controller
        .capture_metrics()
        .iter()
        .filter(|metric| metric.name() == "component_discarded_events_total")
        .map(|metric| match metric.value() {
            MetricValue::Counter { value } => *value,
            other => panic!("unexpected metric value: {other:?}"),
        })
        .sum()
}

#[tokio::test]
async fn empty_codec_output_is_rejected() {
    event_test_util::clear_recorded_events();
    let controller = reset_metrics();
    let (empty, empty_status) = with_notifier(log_event(""));
    let (other, other_status) = with_notifier(log_event("other"));

    let requests = build(text_codec(), vec![empty, other]);

    assert_eq!(decoded_messages(&requests[0]), ["other"]);
    assert_eq!(empty_status.await, BatchStatus::Rejected);
    deliver(requests);
    assert_eq!(other_status.await, BatchStatus::Delivered);
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
    event_test_util::contains_name_once("SinkRequestBuildError").unwrap();
    assert_eq!(discarded_events_total(controller), 1.0);
}

fn gelf_event(message: &str, host: Option<&str>) -> Event {
    let mut log = log_event_at(message, Some(Utc::now()));
    if let Some(host) = host {
        log.insert(vrl::event_path!("host"), host);
    }
    log.into()
}

#[tokio::test]
async fn codec_error_is_rejected_and_the_others_are_encoded() {
    event_test_util::clear_recorded_events();
    let controller = reset_metrics();
    let (with_host, with_host_status) = with_notifier(gelf_event("first", Some("h")));
    let (without_host, without_host_status) = with_notifier(gelf_event("second", None));
    let (last, last_status) = with_notifier(gelf_event("third", Some("h")));

    let requests = build(
        "encoding:\n  codec: gelf\n",
        vec![with_host, without_host, last],
    );

    let body = body_json(&requests[0]);
    let short_messages: Vec<_> = logs(&body)
        .iter()
        .map(|log| {
            let gelf: serde_json::Value = serde_json::from_slice(&decoded_data(log)).unwrap();
            gelf["short_message"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(short_messages, ["first", "third"]);
    assert_eq!(without_host_status.await, BatchStatus::Rejected);
    deliver(requests);
    assert_eq!(with_host_status.await, BatchStatus::Delivered);
    assert_eq!(last_status.await, BatchStatus::Delivered);
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
    assert_eq!(discarded_events_total(controller), 1.0);
}

fn body_len_at_fixed_time(builder: &SecOpsLogsRequestBuilder, message: &str) -> usize {
    let event = Event::from(log_event_at(
        message,
        Some(timestamp("2099-01-01T00:00:00Z")),
    ));
    builder.build_requests(&partition_key("AZURE_AD", None), vec![event])[0]
        .body
        .len()
}

#[test]
fn gzip_that_grows_the_body_past_the_limit_is_not_used() {
    let plain = request_builder(&config_with(text_codec()));
    let limit = body_len_at_fixed_time(&plain, "a");
    // Level 0 stores the data, so the gzip framing makes the body larger.
    let mut stored = request_builder(&config_with(&format!(
        "{}compression:\n  algorithm: gzip\n  level: 0\n",
        text_codec()
    )));
    stored.max_request_bytes = limit;
    let event = Event::from(log_event_at("b", Some(timestamp("2099-01-01T00:00:00Z"))));

    let requests = stored.build_requests(&partition_key("AZURE_AD", None), vec![event]);

    assert_eq!(requests[0].content_encoding, None);
    assert_eq!(requests[0].body.len(), limit);
    assert_eq!(requests[0].metadata.request_wire_size(), limit);
    assert_eq!(decoded_messages(&requests[0]), ["b"]);
}

#[test]
fn gzip_that_fits_the_limit_is_used() {
    let plain = request_builder(&config_with(text_codec()));
    let limit = body_len_at_fixed_time(&plain, "a");
    let mut gzip = request_builder(&config_with(&format!(
        "{}compression: gzip\n",
        text_codec()
    )));
    gzip.max_request_bytes = limit;
    let event = Event::from(log_event_at("b", Some(timestamp("2099-01-01T00:00:00Z"))));

    let requests = gzip.build_requests(&partition_key("AZURE_AD", None), vec![event]);

    assert_eq!(requests[0].content_encoding, Some("gzip"));
    assert!(requests[0].body.len() <= limit);
}

#[tokio::test]
async fn out_of_range_timestamp_rejects_only_its_event() {
    event_test_util::clear_recorded_events();
    // A millisecond epoch read as seconds: year 55840.
    let far_future = DateTime::from_timestamp(1_700_000_000_000, 0).unwrap();
    let (good, good_status) = with_notifier(log_event("good"));
    let (bad, bad_status) = with_notifier(log_event_at("bad", Some(far_future)).into());

    let requests = build(text_codec(), vec![good, bad]);

    assert_eq!(decoded_messages(&requests[0]), ["good"]);
    assert_eq!(bad_status.await, BatchStatus::Rejected);
    deliver(requests);
    assert_eq!(good_status.await, BatchStatus::Delivered);
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
}

#[test]
fn timestamps_at_the_range_edges() {
    let edges = [
        (-62_135_596_800, true),  // 0001-01-01T00:00:00Z
        (253_402_300_799, true),  // 9999-12-31T23:59:59Z
        (-62_135_596_801, false), // 0000-12-31T23:59:59Z
        (253_402_300_800, false), // 10000-01-01T00:00:00Z
    ];
    for (seconds, accepted) in edges {
        let time = DateTime::from_timestamp(seconds, 0).unwrap();
        let requests = build(text_codec(), vec![log_event_at("a", Some(time)).into()]);
        assert_eq!(!requests.is_empty(), accepted, "{time}");
    }
}

#[test]
fn leap_second_timestamps_are_normalized() {
    for (input, expected) in [
        (
            "2016-12-31T23:59:59.999999999Z",
            "2016-12-31T23:59:59.999999999Z",
        ),
        ("2016-12-31T23:59:60Z", "2017-01-01T00:00:00Z"),
        ("2016-12-31T23:59:60.500Z", "2017-01-01T00:00:00.500Z"),
        (
            "2016-12-31T23:59:60.999999999Z",
            "2017-01-01T00:00:00.999999999Z",
        ),
    ] {
        let log = only_log(&build(
            text_codec(),
            vec![log_event_at("a", Some(timestamp(input))).into()],
        ));
        assert_eq!(log["logEntryTime"], expected, "{input}");
    }

    let future = timestamp("2099-12-31T23:59:60Z");
    let log = only_log(&build(
        text_codec(),
        vec![log_event_at("a", Some(future)).into()],
    ));
    assert_eq!(log["logEntryTime"], "2100-01-01T00:00:00Z");
    assert_eq!(log["collectionTime"], "2100-01-01T00:00:00Z");
}

#[tokio::test]
async fn leap_second_at_end_of_year_9999_is_rejected() {
    let (good, good_status) = with_notifier(log_event("good"));
    let (bad, bad_status) =
        with_notifier(log_event_at("bad", Some(timestamp("9999-12-31T23:59:60Z"))).into());

    let requests = build(text_codec(), vec![good, bad]);

    assert_eq!(decoded_messages(&requests[0]), ["good"]);
    assert_eq!(bad_status.await, BatchStatus::Rejected);
    deliver(requests);
    assert_eq!(good_status.await, BatchStatus::Delivered);
}
