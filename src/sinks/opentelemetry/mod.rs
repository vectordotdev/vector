use indoc::indoc;
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::Value;
use vector_config::component::GenerateConfig;
use vector_lib::{codecs::encoding::SerializerConfig, configurable::configurable_component};

use crate::{
    config::{AcknowledgementsConfig, Input, SinkConfig, SinkContext, ValidatedSink},
    sinks::{
        Healthcheck, VectorSink,
        http::config::{HttpSinkConfig, ValidatedHttp},
    },
};

/// Configuration for the `OpenTelemetry` sink.
#[configurable_component(sink("opentelemetry", "Deliver OTLP data over HTTP."))]
#[derive(Clone, Debug)]
#[serde(from = "OpenTelemetryConfigInput", into = "OpenTelemetryConfigInput")]
pub struct OpenTelemetryConfig(HttpSinkConfig);

/// The canonical flat configuration for the OpenTelemetry sink.
#[configurable_component]
#[derive(Debug)]
#[serde(tag = "protocol", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The transport protocol to use."))]
enum FlatOpenTelemetryConfig {
    /// Send OTLP data over HTTP.
    Http(HttpSinkConfig),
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
            OpenTelemetryConfigInput::Flat(FlatOpenTelemetryConfig::Http(config)) => Self(config),
            OpenTelemetryConfigInput::Legacy(LegacyOpenTelemetryConfig {
                protocol: Protocol::Http(config),
            }) => {
                warn!(
                    message = "DEPRECATED: The nested `protocol` block for OTLP/HTTP in the `opentelemetry` \
                               sink is deprecated. Use `protocol: http` and move the other settings under \
                               `protocol` to the sink's top level.",
                );
                Self(config)
            }
        }
    }
}

impl From<OpenTelemetryConfig> for OpenTelemetryConfigInput {
    fn from(config: OpenTelemetryConfig) -> Self {
        Self::Flat(FlatOpenTelemetryConfig::Http(config.0))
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
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.0.confinement)
    }

    fn input(&self) -> Input {
        self.0.input()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        self.0.acknowledgements()
    }
}

#[async_trait::async_trait]
impl ValidatedSink for OpenTelemetryConfig {
    type Validated = ValidatedHttp;

    fn validate(&self) -> crate::Result<ValidatedHttp> {
        self.0.validate()
    }

    async fn build(
        &self,
        validated: &ValidatedHttp,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        warn_on_invalid_otlp_batching(&self.0);
        // Report template confinement warnings under `opentelemetry`.
        Box::pin(self.0.build_from_validated(validated, cx, Self::NAME)).await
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
    use serde_json::json;

    use super::*;
    use crate::config::{ComponentKey, Format, loading::ConfigBuilderLoader};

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
    fn config_loader_preserves_http_field_errors() {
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
}
