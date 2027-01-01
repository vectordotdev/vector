mod grpc;

#[cfg(all(test, feature = "opentelemetry-integration-tests"))]
mod integration_tests;

use grpc::{GrpcSinkConfig, ValidatedGrpc};
use indoc::indoc;
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::Value;
use vector_config::component::GenerateConfig;
use vector_lib::{codecs::encoding::SerializerConfig, configurable::configurable_component};

use crate::{
    config::{
        AcknowledgementsConfig, DataType, Input, SinkConfig, SinkContext, ValidatedSink,
        loading::SecretBindings,
    },
    sinks::{
        Healthcheck, VectorSink,
        http::config::{HttpSinkConfig, ValidatedHttp},
    },
};

/// Configuration for the `OpenTelemetry` sink.
#[configurable_component(sink("opentelemetry", "Deliver OTLP data over HTTP or gRPC."))]
#[derive(Clone, Debug)]
#[serde(from = "OpenTelemetryConfigInput", into = "OpenTelemetryConfigInput")]
pub struct OpenTelemetryConfig {
    transport: FlatOpenTelemetryConfig,
    // Preserve the input scope so the HTTP config can bind its original fields.
    legacy_http_layout: bool,
}

/// The canonical flat configuration for the OpenTelemetry sink.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "protocol", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The transport protocol to use."))]
#[allow(
    clippy::large_enum_variant,
    reason = "Only one configuration is stored per sink."
)]
enum FlatOpenTelemetryConfig {
    /// Send OTLP data over HTTP.
    Http(HttpSinkConfig),
    /// Send OTLP logs and metrics over gRPC.
    Grpc(GrpcSinkConfig),
}

/// Both layouts accepted while the nested HTTP configuration is deprecated.
#[configurable_component(no_deser)]
#[derive(Debug)]
#[serde(untagged)]
#[configurable(metadata(serde::untagged_discriminant = "protocol"))]
enum OpenTelemetryConfigInput {
    Flat(FlatOpenTelemetryConfig),
    #[configurable(deprecated, metadata(docs::hidden))]
    Legacy(LegacyOpenTelemetryConfig),
}

/// The deprecated nested configuration for the OpenTelemetry sink.
#[configurable_component]
#[derive(Debug)]
struct LegacyOpenTelemetryConfig {
    /// Legacy protocol configuration.
    protocol: Protocol,
}

/// Transport protocol for the deprecated nested configuration.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(rename_all = "snake_case", tag = "type")]
#[configurable(metadata(docs::enum_tag_description = "The communication protocol."))]
pub enum Protocol {
    /// Send data over HTTP.
    Http(HttpSinkConfig),
}

impl<'de> Deserialize<'de> for OpenTelemetryConfigInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        if value.get("protocol").is_some_and(Value::is_object) {
            serde_json::from_value(value)
                .map(Self::Legacy)
                .map_err(D::Error::custom)
        } else {
            serde_json::from_value(value)
                .map(Self::Flat)
                .map_err(D::Error::custom)
        }
    }
}

impl From<OpenTelemetryConfigInput> for OpenTelemetryConfig {
    fn from(input: OpenTelemetryConfigInput) -> Self {
        match input {
            OpenTelemetryConfigInput::Flat(transport) => Self {
                transport,
                legacy_http_layout: false,
            },
            OpenTelemetryConfigInput::Legacy(LegacyOpenTelemetryConfig {
                protocol: Protocol::Http(config),
            }) => {
                warn!(
                    message = "DEPRECATED: The nested `protocol` block for OTLP/HTTP in the `opentelemetry` \
                               sink is deprecated. Use `protocol: http` and move the other settings under \
                               `protocol` to the sink's top level.",
                );
                Self {
                    transport: FlatOpenTelemetryConfig::Http(config),
                    legacy_http_layout: true,
                }
            }
        }
    }
}

impl From<OpenTelemetryConfig> for OpenTelemetryConfigInput {
    fn from(config: OpenTelemetryConfig) -> Self {
        Self::Flat(config.transport)
    }
}

impl GenerateConfig for OpenTelemetryConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc! {r"
            protocol: http
            uri: http://localhost:5318/v1/logs
            encoding:
              codec: json
        "})
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "opentelemetry")]
impl SinkConfig for OpenTelemetryConfig {
    fn bind_secrets(&mut self, secrets: &mut SecretBindings<'_>) -> crate::Result<()> {
        match &mut self.transport {
            FlatOpenTelemetryConfig::Http(config) if self.legacy_http_layout => {
                config.bind_secrets(&mut secrets.scoped("protocol"))
            }
            FlatOpenTelemetryConfig::Http(config) => config.bind_secrets(secrets),
            FlatOpenTelemetryConfig::Grpc(_) => Ok(()),
        }
    }

    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(match &self.transport {
            FlatOpenTelemetryConfig::Http(config) => &config.confinement,
            FlatOpenTelemetryConfig::Grpc(config) => &config.confinement,
        })
    }

    fn input(&self) -> Input {
        match &self.transport {
            FlatOpenTelemetryConfig::Http(config) => config.input(),
            FlatOpenTelemetryConfig::Grpc(_) => Input::new(DataType::Log | DataType::Metric),
        }
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        match &self.transport {
            FlatOpenTelemetryConfig::Http(config) => config.acknowledgements(),
            FlatOpenTelemetryConfig::Grpc(config) => &config.acknowledgements,
        }
    }
}

pub enum ValidatedOpenTelemetry {
    Http(ValidatedHttp),
    Grpc(ValidatedGrpc),
}

#[async_trait::async_trait]
impl ValidatedSink for OpenTelemetryConfig {
    type Validated = ValidatedOpenTelemetry;

    fn validate(&self) -> crate::Result<Self::Validated> {
        match &self.transport {
            FlatOpenTelemetryConfig::Http(config) => {
                config.validate().map(ValidatedOpenTelemetry::Http)
            }
            FlatOpenTelemetryConfig::Grpc(config) => {
                config.validate().map(ValidatedOpenTelemetry::Grpc)
            }
        }
    }

    async fn build(
        &self,
        validated: &Self::Validated,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        match (&self.transport, validated) {
            (FlatOpenTelemetryConfig::Http(config), ValidatedOpenTelemetry::Http(validated)) => {
                warn_on_invalid_otlp_batching(config);
                Box::pin(config.build_from_validated(validated, cx, Self::NAME)).await
            }
            (FlatOpenTelemetryConfig::Grpc(config), ValidatedOpenTelemetry::Grpc(validated)) => {
                config.build(validated, cx)
            }
            _ => Err("validated OpenTelemetry transport does not match config".into()),
        }
    }
}

fn warn_on_invalid_otlp_batching(config: &HttpSinkConfig) {
    let (_, serializer) = config.encoding.config();
    let is_json = matches!(serializer, SerializerConfig::Json(_));
    let batches_more_than_one = !matches!(config.batch.max_events, Some(1));
    if is_json && batches_more_than_one {
        tracing::warn!(
            message = "`opentelemetry` sink is configured with `encoding.codec = json` and \
                       `batch.max_events` greater than 1. This produces invalid OTLP request \
                       bodies that receivers reject with HTTP 400. Use `encoding.codec = otlp` \
                       (recommended) or set `batch.max_events = 1`. See \
                       https://github.com/vectordotdev/vector/issues/22054.",
        );
    }
}

#[cfg(test)]
mod test {
    use futures::StreamExt as _;
    use prost::Message as _;
    use serde_json::json;
    use vector_lib::{
        event::{BatchNotifier, BatchStatus, Event, LogEvent},
        opentelemetry::proto::{
            collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value as PbValue,
        },
    };
    use vrl::event_path;

    use super::*;
    use crate::{
        config::{ComponentKey, Format, loading::ConfigBuilderLoader},
        sinks::util::test::build_test_server,
        test_util::addr::next_addr,
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<super::OpenTelemetryConfig>();
    }

    #[test]
    fn validate_produces_usable_state() {
        let config: OpenTelemetryConfig =
            serde_json::from_value(OpenTelemetryConfig::generate_config()).unwrap();
        config.validate().expect("validation should succeed");
    }

    #[test]
    fn config_loader_preserves_nested_http_settings_and_warns() {
        let load = |input: &str| {
            ConfigBuilderLoader::default()
                .interpolate_env(false)
                .load_from_input(input.as_bytes(), Format::Yaml)
                .expect("OpenTelemetry sink configuration should load")
        };
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let (flat, legacy) = tracing::subscriber::with_default(subscriber, || {
            let flat = load(indoc! {"
                sinks:
                  otel:
                    type: opentelemetry
                    inputs: [in]
                    protocol: http
                    uri: http://localhost:4318/v1/logs
                    encoding: {codec: otlp}
                    batch: {max_events: 7}
                    request: {headers: {X-Test: test}}
                    retry_strategy: {type: custom, status_codes: [502]}
                    acknowledgements: {enabled: true}
                    dangerously_allow_unconfined_template_resolution: true
            "});
            let legacy = load(indoc! {"
                sinks:
                  otel:
                    type: opentelemetry
                    inputs: [in]
                    uri: http://ignored.example/
                    protocol:
                      type: http
                      uri: http://localhost:4318/v1/logs
                      encoding: {codec: otlp}
                      batch: {max_events: 7}
                      request: {headers: {X-Test: test}}
                      retry_strategy: {type: custom, status_codes: [502]}
                      acknowledgements: {enabled: true}
                      dangerously_allow_unconfined_template_resolution: true
            "});
            (flat, legacy)
        });
        let key = ComponentKey::from("otel");
        let flat_config = serde_json::to_value(&flat.sinks[&key].inner).unwrap();
        let legacy_config = serde_json::to_value(&legacy.sinks[&key].inner).unwrap();
        assert_eq!(flat_config, legacy_config);
        assert_eq!(legacy_config["protocol"], "http");
        assert_eq!(legacy_config["uri"], "http://localhost:4318/v1/logs");
        assert_eq!(flat.loading_warnings, Vec::<String>::new());
        assert!(
            legacy
                .loading_warnings
                .iter()
                .any(|warning| warning.contains("`/sinks/otel/uri` is ignored")),
            "{:?}",
            legacy.loading_warnings
        );
        assert_eq!(
            std::fs::read_to_string(logs.path())
                .unwrap()
                .matches("DEPRECATED: The nested `protocol` block for OTLP/HTTP")
                .count(),
            1
        );
    }

    #[test]
    fn config_loader_preserves_transport_field_errors() {
        for (options, expected) in [
            (
                json!({
                    "protocol": "http",
                    "uri": "http://localhost:4318/v1/logs",
                    "encoding": {"codec": "otlp"},
                    "compression": "invalid",
                }),
                "sinks.otel.compression",
            ),
            (
                json!({
                    "protocol": {
                        "type": "http",
                        "uri": "http://localhost:4318/v1/logs",
                        "encoding": {"codec": "otlp"},
                        "batch": {"max_events": "invalid"},
                    }
                }),
                "Coercion failed at 'sinks.otel.protocol.batch.max_events': Expected integer",
            ),
            (
                json!({"protocol": "grpc", "uri": "http://localhost:4317", "batch": {"max_events": "invalid"}}),
                "sinks.otel.batch.max_events",
            ),
            (
                json!({"protocol": "grpc"}),
                "Missing required property 'uri'",
            ),
            (
                json!({"protocol": "http", "encoding": {"codec": "otlp"}}),
                "Missing required property 'uri'",
            ),
        ] {
            let mut config = json!({"sinks": {"otel": options}});
            let sink = config["sinks"]["otel"].as_object_mut().unwrap();
            sink.insert("type".to_owned(), json!("opentelemetry"));
            sink.insert("inputs".to_owned(), json!(["in"]));

            let input = serde_yaml::to_string(&config).unwrap();
            let errors = ConfigBuilderLoader::default()
                .interpolate_env(false)
                .load_from_input(input.as_bytes(), Format::Yaml)
                .expect_err("invalid OpenTelemetry configuration should fail to load");
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "expected {expected:?}, got {errors:?} for {input}"
            );
        }
    }

    #[tokio::test]
    async fn builds_from_retained_validation_for_both_protocols() {
        for value in [
            json!({
                "protocol": "http",
                "uri": "http://localhost:4318/v1/logs",
                "encoding": {"codec": "otlp"},
            }),
            json!({"protocol": "grpc", "uri": "localhost:4317"}),
        ] {
            let config: OpenTelemetryConfig = serde_json::from_value(value).unwrap();
            let validated = config.validate().unwrap();
            let mut cx = SinkContext::default();
            cx.healthcheck.enabled = false;
            let (_, healthcheck) = ValidatedSink::build(&config, &validated, cx).await.unwrap();
            healthcheck.await.unwrap();
        }
    }

    #[tokio::test]
    async fn http_groups_native_logs_after_filtering_and_preserves_otlp_envelopes() {
        let (_guard, address) = next_addr();
        let (requests, trigger, server) = build_test_server(address);
        tokio::spawn(server);
        let config: OpenTelemetryConfig = serde_json::from_value(json!({
            "protocol": "http",
            "uri": format!("http://{address}/v1/logs"),
            "encoding": {"codec": "otlp", "except_fields": ["resources.ignored"]},
            "compression": "none",
        }))
        .unwrap();

        let native_log = |message, ignored| {
            let mut log = LogEvent::from(message);
            log.insert(event_path!("resources", "service.name"), "checkout");
            log.insert(event_path!("resources", "ignored"), ignored);
            log
        };
        let envelope = LogEvent::try_from(json!({
            "resourceLogs": [{
                "schemaUrl": "https://opentelemetry.io/schemas/1.27.0",
                "scopeLogs": [{
                    "logRecords": [
                        {"body": {"stringValue": "relayed first"}},
                        {"body": {"stringValue": "relayed second"}}
                    ]
                }]
            }]
        }))
        .unwrap();
        let (batch, status) = BatchNotifier::new_with_receiver();
        let events = [
            native_log("first", "a"),
            native_log("second", "b"),
            envelope,
            native_log("third", "c"),
        ]
        .map(|log| Event::Log(log.with_batch_notifier(&batch)));
        drop(batch);

        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        sink.run_events(events).await.unwrap();
        drop(trigger);
        assert_eq!(status.await, BatchStatus::Delivered);

        let requests: Vec<_> = requests.collect().await;
        let [(parts, body)] = requests.as_slice() else {
            panic!("expected one OTLP request");
        };
        assert_eq!(parts.uri.path(), "/v1/logs");
        let request = ExportLogsServiceRequest::decode(body.clone()).unwrap();
        let [first, relayed, last] = request.resource_logs.as_slice() else {
            panic!("expected two native groups and one relayed group");
        };
        assert_eq!(first.resource, last.resource);
        assert_eq!(first.resource.as_ref().unwrap().attributes.len(), 1);
        assert_eq!(
            relayed.schema_url,
            "https://opentelemetry.io/schemas/1.27.0"
        );
        for (group, expected) in [
            (first, &["first", "second"][..]),
            (relayed, &["relayed first", "relayed second"][..]),
            (last, &["third"][..]),
        ] {
            let [scope] = group.scope_logs.as_slice() else {
                panic!("expected one scope group");
            };
            let messages: Vec<_> = scope
                .log_records
                .iter()
                .map(|record| match &record.body.as_ref().unwrap().value {
                    Some(PbValue::StringValue(message)) => message.as_str(),
                    _ => panic!("expected a string log body"),
                })
                .collect();
            assert_eq!(messages, expected);
        }
    }

    #[test]
    fn validates_grpc_configuration_without_environment_access() {
        let config: OpenTelemetryConfig = serde_json::from_value(json!({
            "protocol": "grpc",
            "uri": "https://localhost:4317",
            "tls": {"ca_file": "/nonexistent/vector-24972-ca.pem"}
        }))
        .unwrap();
        config
            .validate()
            .expect("structural validation must not read TLS files");

        for extra in [
            json!({"uri": ""}),
            json!({"uri": "http://localhost:notaport"}),
            json!({"batch": {"max_events": 0}}),
            json!({"request": {"headers": {"invalid key": "value"}}}),
        ] {
            let mut value = json!({"protocol": "grpc", "uri": "http://localhost:4317"});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let config: OpenTelemetryConfig = serde_json::from_value(value.clone()).unwrap();
            assert!(
                config.validate().is_err(),
                "invalid configuration accepted: {value}"
            );
        }
    }

    #[test]
    fn grpc_dynamic_authority_requires_explicit_opt_out() {
        let mut value = json!({"protocol": "grpc", "uri": "http://{{ host }}:4317"});
        let config: OpenTelemetryConfig = serde_json::from_value(value.clone()).unwrap();
        assert!(config.validate().is_err());

        value["dangerously_allow_unconfined_template_resolution"] = json!(true);
        let config: OpenTelemetryConfig = serde_json::from_value(value).unwrap();
        config
            .validate()
            .expect("explicit opt-out should be retained");
    }

    #[test]
    fn grpc_accepts_only_supported_compression_algorithms() {
        for (compression, valid) in [
            (json!("none"), true),
            (json!("gzip"), true),
            (json!("zstd"), true),
            (json!("snappy"), false),
            (json!({"algorithm": "gzip", "level": 1}), false),
        ] {
            let config = json!({"protocol": "grpc", "uri": "http://localhost:4317", "compression": compression});
            let config: OpenTelemetryConfig = serde_json::from_value(config).unwrap();
            assert_eq!(config.validate().is_ok(), valid, "{compression}");
        }
    }

    #[test]
    fn config_loader_rejects_http_only_fields_for_grpc() {
        let config = indoc! {"
            sinks:
              otel:
                type: opentelemetry
                inputs: [in]
                uri: http://localhost:4317
                protocol: grpc
        "};
        for (field, value) in [
            ("auth", "{strategy: bearer, token: test-token}"),
            ("encoding", "{codec: otlp, except_fields: [example_field]}"),
            ("framing", "{method: bytes}"),
            ("method", "post"),
            ("payload_prefix", "prefix"),
            ("payload_suffix", "suffix"),
            ("retry_strategy", "{type: custom, status_codes: [502]}"),
        ] {
            let input = format!("{config}    {field}: {value}\n");
            let errors = ConfigBuilderLoader::default()
                .load_from_input(input.as_bytes(), Format::Yaml)
                .unwrap_err();
            let expected = format!("`{field}`");
            assert!(
                errors.iter().any(|error| error.contains(&expected)),
                "unexpected errors: {errors:?}"
            );
        }
    }
}
