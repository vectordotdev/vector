use std::{collections::BTreeMap, sync::Arc};

use chrono::{TimeZone, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, de};
use vector_lib::{
    codecs::{JsonSerializerConfig, TextSerializerConfig},
    config::{LegacyKey, LogNamespace, log_schema},
    event::{Event, EventMetadata, LogEvent, Value},
    lookup::lookup_v2::OptionalTargetPath,
    schema::{Definition, meaning},
};
use vrl::{event_path, metadata_path, owned_value_path, path::OwnedTargetPath, value::Kind};

use super::{
    config::IndexedFields,
    sink::{HecLogsProcessedEventMetadata, HecProcessedEvent},
};
use crate::{
    codecs::{Encoder, EncodingConfig},
    config::{SinkConfig, SinkContext},
    sinks::{
        splunk_hec::{
            common::{EndpointTarget, acknowledgements::HecClientAcknowledgementsConfig},
            logs::{config::HecLogsSinkConfig, encoder::HecLogsEncoder, sink::process_log},
        },
        util::{
            BatchConfig, Compression, HttpEndpoint, TowerRequestConfig, encoding::Encoder as _,
            processed_event::ProcessedEvent, test::build_test_server,
        },
    },
    template::{ConfinedTemplate, ConfinementConfig, Template},
    test_util::addr::next_addr,
};

// Tests exercise the sink, not confinement; build a checkerless confined template.
fn confined(s: &str) -> ConfinedTemplate {
    Template::try_from(s)
        .unwrap()
        .confine(
            &ConfinementConfig::unconfined(),
            HecLogsSinkConfig::NAME,
            "template",
        )
        .unwrap()
}

#[derive(Deserialize, Debug)]
struct HecEventJson {
    time: Option<f64>,
    event: BTreeMap<String, serde_json::Value>,
    fields: BTreeMap<String, String>,
    source: Option<String>,
    sourcetype: Option<String>,
    index: Option<String>,
    host: Option<String>,
}

#[derive(Deserialize, Debug)]
struct HecEventText {
    time: f64,
    event: String,
    fields: BTreeMap<String, String>,
    source: Option<String>,
    sourcetype: Option<String>,
    index: Option<String>,
    host: Option<String>,
}

fn get_encoded_event<D: de::DeserializeOwned>(
    encoding: &EncodingConfig,
    processed_event: ProcessedEvent<LogEvent, HecLogsProcessedEventMetadata>,
) -> D {
    let encoder = hec_encoder(encoding);
    let mut bytes = Vec::new();
    encoder
        .encode_input(vec![processed_event], &mut bytes)
        .unwrap();
    serde_json::from_slice::<D>(&bytes).unwrap()
}

fn get_processed_event_timestamp(
    timestamp: Option<Value>,
    timestamp_key: Option<OptionalTargetPath>,
    auto_extract_timestamp: bool,
) -> HecProcessedEvent {
    let mut event = Event::Log(LogEvent::from("hello world"));
    event
        .as_mut_log()
        .insert(event_path!("event_sourcetype"), "test_sourcetype");
    event
        .as_mut_log()
        .insert(event_path!("event_source"), "test_source");
    event
        .as_mut_log()
        .insert(event_path!("event_index"), "test_index");
    event
        .as_mut_log()
        .insert(event_path!("host_key"), "test_host");
    event
        .as_mut_log()
        .insert(event_path!("event_field1"), "test_value1");
    event
        .as_mut_log()
        .insert(event_path!("event_field2"), "test_value2");
    event.as_mut_log().insert(event_path!("key"), "value");
    event.as_mut_log().insert(event_path!("int_val"), 123);

    if let Some(OptionalTargetPath {
        path: Some(ts_path),
    }) = &timestamp_key
    {
        if timestamp.is_some() {
            event
                .as_mut_log()
                .insert(&OwnedTargetPath::event(ts_path.path.clone()), timestamp);
        } else {
            event
                .as_mut_log()
                .remove(&OwnedTargetPath::event(ts_path.path.clone()));
        }
    }

    let sourcetype = Some(confined("{{ event_sourcetype }}"));
    let source = Some(confined("{{ event_source }}"));
    let index = Some(confined("{{ event_index }}"));
    let indexed_fields = IndexedFields::Paths(vec!["event_field1".into(), "event_field2".into()]);
    let timestamp_nanos_key = Some(String::from("ts_nanos_key"));

    process_log(
        event,
        &super::sink::HecLogData {
            sourcetype: sourcetype.as_ref(),
            source: source.as_ref(),
            index: index.as_ref(),
            host_key: Some(OptionalTargetPath {
                path: Some(OwnedTargetPath::event(owned_value_path!("host_key"))),
            }),
            indexed_fields: &indexed_fields,
            timestamp_nanos_key: timestamp_nanos_key.as_ref(),
            timestamp_key,
            endpoint_target: EndpointTarget::Event,
            auto_extract_timestamp,
        },
    )
}

fn get_processed_event() -> HecProcessedEvent {
    get_processed_event_timestamp(
        Some(vrl::value::Value::Timestamp(
            Utc.timestamp_nanos(1_638_366_107_111_456_123),
        )),
        Some(OptionalTargetPath {
            path: Some(OwnedTargetPath::event(owned_value_path!("timestamp"))),
        }),
        false,
    )
}

fn get_event_with_token(msg: &str, token: &str) -> Event {
    let mut event = Event::Log(LogEvent::from(msg));
    event.metadata_mut().set_splunk_hec_token(Arc::from(token));
    event
}

fn encode_with_indexed_fields(config: &serde_json::Value) -> serde_json::Value {
    let indexed_fields: IndexedFields = serde::Deserialize::deserialize(config).unwrap();
    assert_eq!(&serde_json::to_value(&indexed_fields).unwrap(), config);

    let mut log = LogEvent::default();
    log.insert(event_path!("nested", "field"), 42);
    log.insert(event_path!("enabled"), true);
    let processed = process_log(
        Event::Log(log),
        &super::sink::HecLogData {
            sourcetype: None,
            source: None,
            index: None,
            host_key: None,
            indexed_fields: &indexed_fields,
            timestamp_nanos_key: None,
            timestamp_key: None,
            endpoint_target: EndpointTarget::Event,
            auto_extract_timestamp: true,
        },
    );
    let encoded =
        get_encoded_event::<serde_json::Value>(&JsonSerializerConfig::default().into(), processed);
    assert_eq!(
        encoded["event"],
        serde_json::json!({"nested": {"field": 42}, "enabled": true})
    );
    encoded["fields"].clone()
}

#[test]
fn indexed_fields_map_rejects_parse_only_strftime_directive() {
    let config = serde_json::json!({"offset": "{{ nested.field }}%#z"});
    assert!(serde_json::from_value::<IndexedFields>(config).is_err());
}

#[test]
fn indexed_fields_map_renders_each_value_independently() {
    let fields = encode_with_indexed_fields(&serde_json::json!({
        "location": "MYLOCATION",
        "missing": "{{ absent }}",
        "output.name": "{{ nested.field }}",
        "count[0]": "item {{ nested.field }}",
        "open": "{{ literal",
        "close": "literal }}",
        "progress": "{{ nested.field }}%%",
        "percent": "100%",
        "literal": "%#z",
        "offset": "{{ nested.field }} %%#z %z",
        "year": "%Y"
    }));
    assert_eq!(
        fields,
        serde_json::json!({
            "location": "MYLOCATION",
            "output.name": "42",
            "count[0]": "item 42",
            "open": "{{ literal",
            "close": "literal }}",
            // Without a time directive Vector preserves the literal segment verbatim.
            "progress": "42%%",
            "percent": "100%",
            "literal": "%#z",
            "offset": "42 %#z +0000",
            "year": "%Y"
        })
    );
}

#[test]
fn indexed_fields_list_preserves_paths_and_types() {
    let fields =
        encode_with_indexed_fields(&serde_json::json!(["nested.field", "enabled", "absent"]));
    assert_eq!(
        fields,
        serde_json::json!({"nested": {"field": 42}, "enabled": true})
    );
}

#[test]
fn splunk_process_log_event() {
    let processed_event = get_processed_event();
    let metadata = processed_event.metadata;

    assert_eq!(metadata.sourcetype, Some("test_sourcetype".to_string()));
    assert_eq!(metadata.source, Some("test_source".to_string()));
    assert_eq!(metadata.index, Some("test_index".to_string()));
    assert_eq!(metadata.host, Some(Value::from("test_host")));
    assert!(metadata.fields.contains(vrl::event_path!("event_field1")));
    assert!(metadata.fields.contains(vrl::event_path!("event_field2")));
}

fn hec_encoder(encoding: &EncodingConfig) -> HecLogsEncoder {
    let transformer = encoding.transformer();
    let serializer = encoding.build().unwrap();
    let encoder = Encoder::<()>::new(serializer);
    HecLogsEncoder {
        transformer,
        encoder,
        auto_extract_timestamp: false,
    }
}

#[test]
fn splunk_encode_log_event_json() {
    let processed_event = get_processed_event();
    let hec_data =
        get_encoded_event::<HecEventJson>(&JsonSerializerConfig::default().into(), processed_event);
    let event = hec_data.event;

    assert_eq!(event.get("key").unwrap(), &serde_json::Value::from("value"));
    assert_eq!(event.get("int_val").unwrap(), &serde_json::Value::from(123));
    assert_eq!(
        event
            .get(&log_schema().message_key().unwrap().to_string())
            .unwrap(),
        &serde_json::Value::from("hello world")
    );
    assert!(!event.contains_key(log_schema().timestamp_key().unwrap().to_string().as_str()));

    assert_eq!(hec_data.source, Some("test_source".to_string()));
    assert_eq!(hec_data.sourcetype, Some("test_sourcetype".to_string()));
    assert_eq!(hec_data.index, Some("test_index".to_string()));
    assert_eq!(hec_data.host, Some("test_host".to_string()));

    assert_eq!(hec_data.fields.get("event_field1").unwrap(), "test_value1");

    assert_eq!(hec_data.time, Some(1_638_366_107.111));
    assert_eq!(
        event.get("ts_nanos_key").unwrap(),
        &serde_json::Value::from(456_123)
    );
}

#[test]
fn splunk_encode_log_event_text() {
    let processed_event = get_processed_event();
    let hec_data =
        get_encoded_event::<HecEventText>(&TextSerializerConfig::default().into(), processed_event);

    assert_eq!(hec_data.event.as_str(), "hello world");

    assert_eq!(hec_data.source, Some("test_source".to_string()));
    assert_eq!(hec_data.sourcetype, Some("test_sourcetype".to_string()));
    assert_eq!(hec_data.index, Some("test_index".to_string()));
    assert_eq!(hec_data.host, Some("test_host".to_string()));

    assert_eq!(hec_data.fields.get("event_field1").unwrap(), "test_value1");

    assert_eq!(hec_data.time, 1_638_366_107.111);
}

#[tokio::test]
async fn splunk_passthrough_token() {
    let (_guard, addr) = next_addr();
    let config = HecLogsSinkConfig {
        default_token: "token".to_string().into(),
        endpoint: HttpEndpoint::parse(&format!("http://{addr}")).unwrap(),
        host_key: None,
        indexed_fields: IndexedFields::default(),
        index: None,
        sourcetype: None,
        source: None,
        encoding: JsonSerializerConfig::default().into(),
        compression: Compression::None,
        batch: BatchConfig::default(),
        request: TowerRequestConfig::default(),
        tls: None,
        acknowledgements: HecClientAcknowledgementsConfig::default(),
        timestamp_nanos_key: None,
        timestamp_key: None,
        auto_extract_timestamp: None,
        endpoint_target: EndpointTarget::Event,
        confinement: ConfinementConfig::default(),
    };
    let cx = SinkContext::default();

    let (sink, _) = config.build(cx).await.unwrap();

    let (rx, _trigger, server) = build_test_server(addr);
    tokio::spawn(server);

    let events = vec![
        get_event_with_token("message-1", "passthrough-token-1"),
        get_event_with_token("message-2", "passthrough-token-2"),
        Event::Log(LogEvent::from("default token will be used")),
    ];

    sink.run_events(events).await.unwrap();

    let mut tokens = rx
        .take(3)
        .map(|r| {
            r.0.headers
                .get("Authorization")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .await;

    tokens.sort();
    assert_eq!(
        tokens,
        vec![
            "Splunk passthrough-token-1",
            "Splunk passthrough-token-2",
            "Splunk token"
        ]
    );
}

#[test]
fn splunk_encode_log_event_json_timestamps() {
    fn get_hec_data_for_timestamp_test(
        timestamp: Option<Value>,
        timestamp_path: Option<OptionalTargetPath>,
        auto_extract_timestamp: bool,
    ) -> HecEventJson {
        let processed_event =
            get_processed_event_timestamp(timestamp, timestamp_path, auto_extract_timestamp);
        get_encoded_event::<HecEventJson>(&JsonSerializerConfig::default().into(), processed_event)
    }

    crate::test_util::trace_init();

    let timestamp_key = Some(OptionalTargetPath {
        path: Some(OwnedTargetPath::event(owned_value_path!("timestamp"))),
    });

    let no_timestamp = Some(OptionalTargetPath::none());
    let dont_auto_extract = false;
    let do_auto_extract = true;

    // no timestamp_key is provided
    let mut hec_data = get_hec_data_for_timestamp_test(None, no_timestamp, dont_auto_extract);
    assert_eq!(hec_data.time, None);

    // timestamp_key is provided but timestamp is not valid type
    hec_data = get_hec_data_for_timestamp_test(
        Some(vrl::value::Value::Integer(0)),
        timestamp_key.clone(),
        dont_auto_extract,
    );
    assert_eq!(hec_data.time, None);

    // timestamp_key is provided but no timestamp in the event
    hec_data = get_hec_data_for_timestamp_test(None, timestamp_key.clone(), dont_auto_extract);
    assert_eq!(hec_data.time, None);

    // timestamp_key is provided and timestamp is valid
    hec_data = get_hec_data_for_timestamp_test(
        Some(Value::Timestamp(Utc::now())),
        timestamp_key.clone(),
        dont_auto_extract,
    );
    assert!(hec_data.time.is_some());

    // timestamp_key is provided and timestamp is valid, but auto_extract_timestamp is set
    hec_data = get_hec_data_for_timestamp_test(
        Some(Value::Timestamp(Utc::now())),
        timestamp_key,
        do_auto_extract,
    );
    assert_eq!(hec_data.time, None);
}

#[test]
fn splunk_encode_log_event_semantic_meanings() {
    let metadata = EventMetadata::default().with_schema_definition(&Arc::new(
        Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
            .with_source_metadata(
                "splunk_hec",
                Some(LegacyKey::InsertIfEmpty(owned_value_path!("hostname"))),
                &owned_value_path!("hostname"),
                Kind::bytes(),
                Some(meaning::HOST),
            )
            .with_source_metadata(
                "splunk_hec",
                Some(LegacyKey::InsertIfEmpty(owned_value_path!("timestamp"))),
                &owned_value_path!("timestamp"),
                Kind::timestamp(),
                Some(meaning::TIMESTAMP),
            ),
    ));

    let mut log = LogEvent::new_with_metadata(metadata);
    log.insert(event_path!("message"), "the_message");

    // insert an arbitrary metadata field such that the log becomes Vector namespaced
    log.insert(metadata_path!("vector", "foo"), "bar");

    let og_time = Utc::now();

    // determine the time we expect to get after encoding
    #[expect(clippy::cast_precision_loss, reason = "Match HEC timestamp rounding.")]
    let expected_time = (og_time.timestamp_millis() as f64) / 1000f64;

    log.insert(metadata_path!("splunk_hec", "hostname"), "roast");
    log.insert(
        metadata_path!("splunk_hec", "timestamp"),
        Value::Timestamp(og_time),
    );

    assert_eq!(log.namespace(), LogNamespace::Vector);

    let event = Event::Log(log);

    let processed_event = process_log(
        event,
        &super::sink::HecLogData {
            sourcetype: None,
            source: None,
            index: None,
            host_key: None,
            indexed_fields: &IndexedFields::default(),
            timestamp_nanos_key: None,
            timestamp_key: None,
            endpoint_target: EndpointTarget::Event,
            auto_extract_timestamp: false,
        },
    );

    let hec_data =
        get_encoded_event::<HecEventJson>(&JsonSerializerConfig::default().into(), processed_event);

    assert_eq!(hec_data.time, Some(expected_time));

    assert_eq!(hec_data.host, Some("roast".to_string()));
}
