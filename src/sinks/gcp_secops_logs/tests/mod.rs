use std::io::Write as _;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use indoc::formatdoc;
use vector_lib::{config::log_schema, event::LogEvent};

use super::{
    config::SecOpsLogsConfig, request_builder::SecOpsLogsRequestBuilder, service::SecOpsLogsRequest,
};
use crate::{
    config::ValidatedSink, event::Event,
    sinks::gcp_chronicle_unstructured::partitioner::ChroniclePartitionKey,
};

mod acknowledgements;
mod config;
mod mock_server;
mod request_builder;
mod retry;
mod schema;
mod service;

const CUSTOMER_ID: &str = "c8c65bfa-5f2c-42d4-9189-64bb7b939f2c";

fn required_yaml() -> String {
    formatdoc! {"
        customer_id: {CUSTOMER_ID}
        project_id: p
        location: us
        log_type: AZURE_AD
    "}
}

fn base_yaml() -> String {
    format!("{}encoding:\n  codec: json\n", required_yaml())
}

/// The base config plus `extra_yaml`, which may replace the `encoding`.
fn config_with(extra_yaml: &str) -> SecOpsLogsConfig {
    let base = if extra_yaml.contains("encoding:") {
        required_yaml()
    } else {
        base_yaml()
    };
    serde_yaml::from_str(&format!("{base}{extra_yaml}")).unwrap()
}

fn base_config() -> SecOpsLogsConfig {
    config_with("")
}

fn request_builder(config: &SecOpsLogsConfig) -> SecOpsLogsRequestBuilder {
    let validated = config.validate().unwrap();
    SecOpsLogsRequestBuilder::new(config, validated.instance_url).unwrap()
}

fn partition_key(log_type: &str, namespace: Option<&str>) -> ChroniclePartitionKey {
    ChroniclePartitionKey {
        log_type: log_type.to_string(),
        namespace: namespace.map(str::to_string),
    }
}

fn timestamp(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
}

fn log_event_at(message: &str, time: Option<DateTime<Utc>>) -> LogEvent {
    let mut log = LogEvent::from(message);
    let timestamp_path = log_schema().timestamp_key_target_path().unwrap();
    match time {
        Some(time) => log.insert(timestamp_path, time),
        None => log.remove(timestamp_path),
    };
    log
}

fn log_event(message: &str) -> Event {
    Event::Log(log_event_at(message, Some(Utc::now())))
}

fn body_json(request: &SecOpsLogsRequest) -> serde_json::Value {
    let body = match request.content_encoding {
        Some("gzip") => gunzip(&request.body),
        None => request.body.to_vec(),
        Some(other) => panic!("unexpected content encoding {other}"),
    };
    serde_json::from_slice(&body).unwrap()
}

fn gunzip(compressed: &[u8]) -> Vec<u8> {
    let mut decoder = flate2::write::GzDecoder::new(Vec::new());
    decoder.write_all(compressed).unwrap();
    decoder.finish().unwrap()
}

fn logs(body: &serde_json::Value) -> &Vec<serde_json::Value> {
    body["inlineSource"]["logs"].as_array().unwrap()
}

fn decoded_data(log: &serde_json::Value) -> Vec<u8> {
    BASE64_STANDARD
        .decode(log["data"].as_str().unwrap())
        .unwrap()
}

fn decoded_messages(request: &SecOpsLogsRequest) -> Vec<String> {
    logs(&body_json(request))
        .iter()
        .map(|log| String::from_utf8(decoded_data(log)).unwrap())
        .collect()
}
