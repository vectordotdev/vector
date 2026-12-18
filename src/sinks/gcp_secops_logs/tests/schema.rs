//! The sink's input schema requirement in the Vector log namespace.

use chrono::Utc;
use vector_lib::{
    config::LogNamespace,
    event::{Event, LogEvent},
    lookup::OwnedTargetPath,
    schema::Definition,
};
use vrl::value::{Kind, Value};

use super::{base_config, body_json, config_with, logs, partition_key, request_builder, timestamp};
use crate::config::SinkConfig;

/// What a `stdin` or bytes-decoded `socket` source produces in the Vector namespace: a message
/// and an ingest time, but no `timestamp` meaning.
fn vector_namespace_bytes_definition() -> Definition {
    Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
        .with_meaning(OwnedTargetPath::event_root(), "message")
        .with_standard_vector_source_metadata()
}

#[test]
fn input_without_a_timestamp_meaning_is_accepted() {
    let requirement = base_config().input().schema_requirement().clone();
    let definition = vector_namespace_bytes_definition();

    assert!(requirement.validate(&definition, false).is_ok());
    assert!(requirement.validate(&definition, true).is_ok());
}

#[test]
fn timestamp_meaning_of_another_kind_is_still_rejected() {
    let requirement = base_config().input().schema_requirement().clone();
    let definition = Definition::new_with_default_metadata(
        Kind::object(vrl::value::kind::Collection::empty().with_known("ts", Kind::bytes())),
        [LogNamespace::Vector],
    )
    .with_meaning(
        OwnedTargetPath::event(vrl::owned_value_path!("ts")),
        "timestamp",
    );

    assert!(requirement.validate(&definition, true).is_err());
}

#[test]
fn vector_namespace_event_without_timestamp_uses_the_collection_time() {
    let mut log = LogEvent::from(Value::from("x"));
    LogNamespace::Vector.insert_standard_vector_source_metadata(&mut log, "stdin", Utc::now());
    log.metadata_mut()
        .set_schema_definition(&std::sync::Arc::new(vector_namespace_bytes_definition()));
    assert!(log.get_timestamp().is_none());
    let before = Utc::now();

    let requests = request_builder(&config_with("encoding:\n  codec: text\n"))
        .build_requests(&partition_key("AZURE_AD", None), vec![Event::Log(log)]);

    let body = body_json(&requests[0]);
    let entry = &logs(&body)[0];
    assert_eq!(entry["logEntryTime"], entry["collectionTime"]);
    assert!(timestamp(entry["logEntryTime"].as_str().unwrap()) >= before);
}

// `demo_logs` has no `timestamp` meaning in the Vector namespace, like `stdin` and `socket`,
// and unlike `stdin` it starts nothing when it is built.
#[cfg(feature = "sources-demo_logs")]
#[tokio::test]
async fn vector_namespace_topology_without_timestamp_builds() {
    use crate::{
        config::{ConfigDiff, Format, load_from_str},
        topology::builder::TopologyPiecesBuilder,
    };

    let toml = indoc::indoc! {r#"
        [schema]
        log_namespace = true

        [sources.in]
        type = "demo_logs"
        format = "shuffle"
        lines = ["x"]

        [sinks.out]
        type = "gcp_secops_logs"
        inputs = ["in"]
        customer_id = "c8c65bfa-5f2c-42d4-9189-64bb7b939f2c"
        project_id = "p"
        location = "us"
        log_type = "AZURE_AD"
        endpoint = "http://127.0.0.1:9"
        skip_authentication = true
        healthcheck.enabled = false
        encoding.codec = "text"
    "#};
    let config = load_from_str(toml, Format::Toml).unwrap();
    let diff = ConfigDiff::initial(&config);

    let errors = TopologyPiecesBuilder::new(&config, &diff)
        .build()
        .await
        .err()
        .unwrap_or_default();

    assert!(errors.is_empty(), "{errors:?}");
}
