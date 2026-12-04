mod grpc;

#[cfg(all(test, feature = "opentelemetry-integration-tests"))]
mod integration_tests;

use indoc::indoc;
use serde::{Deserialize, Deserializer, de::Error as _};
use tonic::codec::CompressionEncoding;
use vector_config::component::GenerateConfig;
use vector_lib::{codecs::encoding::SerializerConfig, configurable::configurable_component};

use crate::{
    codecs::EncodingConfigWithFraming,
    config::{AcknowledgementsConfig, DataType, Input, SinkConfig, SinkContext, ValidatedSink},
    http::Auth,
    sinks::{
        Healthcheck, VectorSink,
        http::config::{HttpMethod, HttpSinkConfig, ValidatedHttp},
        util::{
            BatchConfig, Compression, RealtimeEventBasedDefaultBatchSettings,
            RealtimeSizeBasedDefaultBatchSettings,
            http::{RequestConfig, RetryStrategy},
        },
    },
    template::{ConfinementConfig, UriTemplate},
    tls::TlsConfig,
};

use grpc::GrpcSinkConfig;

/// Transport protocol for the OpenTelemetry sink.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "protocol", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
#[configurable(metadata(docs::enum_tag_description = "The transport protocol to use."))]
pub enum OtlpProtocol {
    /// Send OTLP data over HTTP.
    Http {
        /// The HTTP method to use. Defaults to `post`.
        #[serde(default)]
        method: HttpMethod,

        auth: Option<Auth>,

        /// Encoding configuration.
        #[serde(flatten)]
        encoding: EncodingConfigWithFraming,

        /// A string to prefix the payload with.
        #[serde(default)]
        payload_prefix: String,

        /// A string to suffix the payload with.
        #[serde(default)]
        payload_suffix: String,

        #[serde(default)]
        batch: BatchConfig<RealtimeSizeBasedDefaultBatchSettings>,

        #[serde(default)]
        retry_strategy: RetryStrategy,
    },

    /// Send OTLP data over gRPC.
    Grpc {
        #[serde(default)]
        batch: BatchConfig<RealtimeEventBasedDefaultBatchSettings>,
    },
}

/// Configuration for the `opentelemetry` sink.
#[configurable_component(sink("opentelemetry", "Deliver OTLP data over HTTP or gRPC."))]
#[derive(Clone, Debug)]
#[serde(from = "OpenTelemetryConfigInput", into = "OpenTelemetryConfigInput")]
pub struct OpenTelemetryConfig(FlatOpenTelemetryConfig);

/// The canonical, flat configuration for the OpenTelemetry sink.
#[configurable_component]
#[derive(Clone, Debug)]
struct FlatOpenTelemetryConfig {
    /// The transport protocol to use.
    #[serde(flatten)]
    protocol: OtlpProtocol,

    /// The URI to send requests to.
    ///
    /// Supports template syntax (e.g. `http://localhost:4317/{{ tenant }}`). Use `http://` or
    /// `https://` and specify the collector's port. For gRPC, an omitted scheme defaults
    /// to `https` when `tls` is configured and to `http` otherwise.
    ///
    /// For the gRPC transport, Vector renders the URI for each event and batches events
    /// that share the same destination and metadata.
    ///
    /// # Examples
    ///
    /// - `http://localhost:4317` (gRPC)
    /// - `http://localhost:5318/v1/logs` (HTTP)
    #[configurable(metadata(docs::examples = "http://localhost:4317"))]
    #[configurable(metadata(docs::examples = "http://localhost:5318/v1/logs"))]
    #[configurable(metadata(
        docs::warnings = "URI templates are confined to their configured authority and path prefix. Dynamic authorities require `dangerously_allow_unconfined_template_resolution = true`."
    ))]
    uri: UriTemplate,

    #[configurable(metadata(
        docs::warnings = "The `grpc` protocol only supports `none`, `gzip`, and `zstd`. Specifying any other algorithm causes Vector to fail at startup."
    ))]
    #[serde(default)]
    compression: Compression,

    /// Outbound request settings for retries, concurrency, timeouts, and headers.
    ///
    /// For gRPC, Vector forwards `request.headers` as gRPC metadata. To authenticate gRPC
    /// requests, set a header such as `authorization: "Bearer <token>"`.
    #[serde(default)]
    request: RequestConfig,

    tls: Option<TlsConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    acknowledgements: AcknowledgementsConfig,

    #[serde(flatten)]
    confinement: ConfinementConfig,
}

/// Both input layouts accepted while the nested HTTP configuration is deprecated.
#[configurable_component(no_deser)]
#[derive(Debug)]
#[serde(untagged)]
#[configurable(metadata(serde::untagged_discriminant = "protocol"))]
enum OpenTelemetryConfigInput {
    Flat(FlatOpenTelemetryConfig),
    #[configurable(deprecated, metadata(docs::hidden))]
    Legacy(LegacyOpenTelemetryConfig),
}

/// Legacy (pre-flattening) nested format: everything under `protocol.*` with `protocol.type`.
#[configurable_component]
#[derive(Debug)]
#[serde(deny_unknown_fields)]
struct LegacyOpenTelemetryConfig {
    /// Deprecated nested settings for OTLP over HTTP.
    protocol: LegacyProtocol,
}

/// Transport allowed in the deprecated nested layout.
#[configurable_component]
#[derive(Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LegacyProtocol {
    /// The legacy format embedded the full `HttpSinkConfig` (only HTTP was supported).
    Http(HttpSinkConfig),
}

impl From<OpenTelemetryConfig> for OpenTelemetryConfigInput {
    fn from(config: OpenTelemetryConfig) -> Self {
        Self::Flat(config.0)
    }
}

impl From<OpenTelemetryConfigInput> for OpenTelemetryConfig {
    fn from(input: OpenTelemetryConfigInput) -> Self {
        let config = match input {
            OpenTelemetryConfigInput::Flat(config) => config,
            OpenTelemetryConfigInput::Legacy(config) => {
                warn!(
                    message = "DEPRECATED: The nested `protocol` block for OTLP/HTTP in the `opentelemetry` \
                               sink is deprecated. Use `protocol: http` and move the other settings under \
                               `protocol` to the sink's top level.",
                );
                config.into()
            }
        };
        Self(config)
    }
}

impl From<LegacyOpenTelemetryConfig> for FlatOpenTelemetryConfig {
    fn from(legacy: LegacyOpenTelemetryConfig) -> Self {
        match legacy.protocol {
            LegacyProtocol::Http(http) => Self {
                protocol: OtlpProtocol::Http {
                    method: http.method,
                    auth: http.auth,
                    encoding: http.encoding,
                    payload_prefix: http.payload_prefix,
                    payload_suffix: http.payload_suffix,
                    batch: http.batch,
                    retry_strategy: http.retry_strategy,
                },
                uri: http.uri,
                compression: http.compression,
                request: http.request,
                tls: http.tls,
                acknowledgements: http.acknowledgements,
                confinement: http.confinement,
            },
        }
    }
}

impl<'de> Deserialize<'de> for OpenTelemetryConfigInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;

        let is_legacy = matches!(value.get("protocol"), Some(serde_json::Value::Object(_)));

        if is_legacy {
            serde_json::from_value(value)
                .map(Self::Legacy)
                .map_err(D::Error::custom)
        } else {
            if value.get("protocol").and_then(serde_json::Value::as_str) == Some("grpc")
                && let Some(field) = [
                    "encoding",
                    "framing",
                    "retry_strategy",
                    "auth",
                    "method",
                    "payload_prefix",
                    "payload_suffix",
                ]
                .into_iter()
                .find(|field| value.get(*field).is_some())
            {
                return Err(D::Error::custom(format!(
                    "`{field}` is only valid when `protocol` is `http`"
                )));
            }

            serde_json::from_value(value)
                .map(Self::Flat)
                .map_err(D::Error::custom)
        }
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
    fn confinement_config(&self) -> Option<&ConfinementConfig> {
        Some(&self.0.confinement)
    }

    fn input(&self) -> Input {
        match &self.0.protocol {
            OtlpProtocol::Http { encoding, .. } => Input::new(encoding.config().1.input_type()),
            OtlpProtocol::Grpc { .. } => Input::new(DataType::Log | DataType::Metric),
        }
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.0.acknowledgements
    }
}

/// Retained validation state for the selected OpenTelemetry transport.
pub struct ValidatedOpenTelemetry(ValidatedProtocol);

enum ValidatedProtocol {
    Http {
        config: Box<HttpSinkConfig>,
        validated: Box<ValidatedHttp>,
    },
    Grpc {
        config: Box<GrpcSinkConfig>,
        validated: Box<grpc::ValidatedGrpc>,
    },
}

#[async_trait::async_trait]
impl ValidatedSink for OpenTelemetryConfig {
    type Validated = ValidatedOpenTelemetry;

    fn validate(&self) -> crate::Result<Self::Validated> {
        match &self.0.protocol {
            OtlpProtocol::Http {
                method,
                auth,
                encoding,
                payload_prefix,
                payload_suffix,
                batch,
                retry_strategy,
            } => {
                let config = HttpSinkConfig {
                    uri: self.0.uri.clone(),
                    method: *method,
                    auth: auth.clone(),
                    compression: self.0.compression,
                    encoding: encoding.clone(),
                    payload_prefix: payload_prefix.clone(),
                    payload_suffix: payload_suffix.clone(),
                    batch: *batch,
                    request: self.0.request.clone(),
                    tls: self.0.tls.clone(),
                    acknowledgements: self.0.acknowledgements,
                    confinement: self.0.confinement.clone(),
                    retry_strategy: retry_strategy.clone(),
                };
                let validated = config.validate()?;
                Ok(ValidatedOpenTelemetry(ValidatedProtocol::Http {
                    config: Box::new(config),
                    validated: Box::new(validated),
                }))
            }
            OtlpProtocol::Grpc { batch } => {
                let grpc_compression = match self.0.compression {
                    Compression::None => None,
                    Compression::Gzip(_) => Some(CompressionEncoding::Gzip),
                    Compression::Zstd(_) => Some(CompressionEncoding::Zstd),
                    other => return Err(format!(
                        "gRPC transport only supports 'none', 'gzip', or 'zstd' compression, got '{other}'"
                    )
                    .into()),
                };
                let config = GrpcSinkConfig {
                    uri: self.0.uri.clone(),
                    compression: grpc_compression,
                    batch: *batch,
                    request: self.0.request.clone(),
                    tls: self.0.tls.clone(),
                    confinement: self.0.confinement.clone(),
                };
                let validated = config.validate()?;
                Ok(ValidatedOpenTelemetry(ValidatedProtocol::Grpc {
                    config: Box::new(config),
                    validated: Box::new(validated),
                }))
            }
        }
    }

    async fn build(
        &self,
        validated: &Self::Validated,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        match &validated.0 {
            ValidatedProtocol::Http { config, validated } => {
                warn_on_invalid_otlp_batching(config);
                Box::pin(config.build_from_validated(validated, cx, Self::NAME)).await
            }
            ValidatedProtocol::Grpc { config, validated } => config.build(validated, cx),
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
    use http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::config::{Format, loading::ConfigBuilderLoader};

    fn config_to_json(config: &OpenTelemetryConfig) -> serde_json::Value {
        serde_json::to_value(config).expect("config should serialize to JSON")
    }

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
            json!({"batch": {"max_events": 0}}),
            json!({"compression": "snappy"}),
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
    fn preserves_confinement_for_flat_and_legacy_configuration() {
        for protocol in ["http", "grpc"] {
            let mut flat = json!({
                "protocol": protocol,
                "uri": "http://{{ host }}:4317",
            });
            if protocol == "http" {
                flat["encoding"] = json!({"codec": "json"});
            }
            let config: OpenTelemetryConfig = serde_json::from_value(flat.clone()).unwrap();
            assert!(
                config.validate().is_err(),
                "dynamic authority must require opt-out"
            );
            flat["dangerously_allow_unconfined_template_resolution"] = json!(true);
            let config: OpenTelemetryConfig = serde_json::from_value(flat.clone()).unwrap();
            config
                .validate()
                .expect("explicit opt-out should be retained");

            if protocol == "http" {
                flat.as_object_mut().unwrap().remove("protocol");
                flat["type"] = json!("http");
                let legacy: OpenTelemetryConfig =
                    serde_json::from_value(json!({"protocol": flat})).unwrap();
                assert!(
                    legacy
                        .0
                        .confinement
                        .dangerously_allow_unconfined_template_resolution
                );
                legacy
                    .validate()
                    .expect("legacy opt-out should be retained");
            }
        }
    }

    #[test]
    fn flat_http_format_parses() {
        let config: OpenTelemetryConfig = toml::from_str(indoc! {r#"
            protocol = "http"
            uri = "http://localhost:8889/write"
            method = "post"
            batch.max_events = 1
            encoding.codec = "json"
            framing.method = "bytes"
            [request.headers]
            content-type = "application/json"
        "#})
        .unwrap();

        assert_eq!(config.0.uri.to_string(), "http://localhost:8889/write");
        match config.0.protocol {
            OtlpProtocol::Http {
                method,
                batch,
                retry_strategy,
                ..
            } => {
                assert_eq!(method, HttpMethod::Post);
                assert_eq!(batch.max_events, Some(1));
                assert_eq!(retry_strategy, RetryStrategy::Default);
            }
            OtlpProtocol::Grpc { .. } => panic!("expected HTTP protocol"),
        }
    }

    #[test]
    fn legacy_format_parses_and_maps_to_flat_equivalent() {
        let legacy: OpenTelemetryConfig = toml::from_str(indoc! {r#"
            [protocol]
            type = "http"
            uri = "http://localhost:8889/write"
            method = "post"
            batch.max_events = 1
            encoding.codec = "json"
            framing.method = "bytes"
            [protocol.request.headers]
            content-type = "application/json"
        "#})
        .unwrap();

        let flat: OpenTelemetryConfig = toml::from_str(indoc! {r#"
            protocol = "http"
            uri = "http://localhost:8889/write"
            method = "post"
            batch.max_events = 1
            encoding.codec = "json"
            framing.method = "bytes"
            [request.headers]
            content-type = "application/json"
        "#})
        .unwrap();

        assert_eq!(config_to_json(&legacy), config_to_json(&flat));
    }

    #[test]
    fn config_loader_accepts_nested_and_flat_http() {
        let load_sink = |input: &str| {
            let builder = ConfigBuilderLoader::default()
                .load_from_input(input.as_bytes(), Format::Toml)
                .expect("config should load through Vector's config loader");
            serde_json::to_value(&builder.sinks.values().next().unwrap().inner).unwrap()
        };

        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .with_max_level(tracing::Level::WARN)
            .finish();
        let legacy = tracing::subscriber::with_default(subscriber, || {
            load_sink(indoc! {r#"
                [sinks.otel]
                type = "opentelemetry"
                inputs = ["in"]

                [sinks.otel.protocol]
                type = "http"
                uri = "http://localhost:4318/v1/logs"
                encoding.codec = "otlp"
                retry_strategy.type = "custom"
                retry_strategy.status_codes = [502]
            "#})
        });
        let flat = load_sink(indoc! {r#"
            [sinks.otel]
            type = "opentelemetry"
            inputs = ["in"]
            protocol = "http"
            uri = "http://localhost:4318/v1/logs"
            encoding.codec = "otlp"
            retry_strategy.type = "custom"
            retry_strategy.status_codes = [502]
        "#});
        assert_eq!(legacy, flat);
        assert_eq!(legacy["protocol"], "http");
        assert_eq!(legacy["uri"], "http://localhost:4318/v1/logs");
        assert!(
            std::fs::read_to_string(logs.path())
                .unwrap()
                .contains("DEPRECATED: The nested `protocol` block for OTLP/HTTP")
        );
    }

    #[test]
    fn config_loader_preserves_opentelemetry_field_errors() {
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
                    "protocol": "grpc",
                    "uri": "http://localhost:4317",
                    "batch": {"max_events": "invalid"},
                }),
                "Coercion failed at 'sinks.otel.batch.max_events': Expected integer",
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
                json!({"protocol": "http", "uri": "http://localhost:4318/v1/logs"}),
                "Missing required property 'encoding'",
            ),
            (
                json!({"protocol": "grpc"}),
                "Missing required property 'uri'",
            ),
        ] {
            let mut config = json!({"sinks": {"otel": options}});
            let sink = config["sinks"]["otel"].as_object_mut().unwrap();
            sink.insert("type".to_owned(), json!("opentelemetry"));
            sink.insert("inputs".to_owned(), json!(["in"]));

            let input = serde_yaml::to_string(&config).unwrap();
            let errors = ConfigBuilderLoader::default()
                .load_from_input(input.as_bytes(), Format::Yaml)
                .expect_err("invalid OpenTelemetry config should fail to load");
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "expected {expected:?}, got {errors:?} for {input}"
            );
        }
    }

    #[test]
    fn legacy_format_rejects_unknown_protocol_fields() {
        let err = toml::from_str::<OpenTelemetryConfig>(indoc! {r#"
            [protocol]
            type = "http"
            uri = "http://localhost:8889/write"
            encoding.codec = "json"
            unknown_field = true
        "#})
        .unwrap_err();

        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn legacy_format_rejects_mixed_top_level_fields() {
        let err = toml::from_str::<OpenTelemetryConfig>(indoc! {r#"
            uri = "http://localhost:8889/write"
            [protocol]
            type = "http"
            uri = "http://localhost:8889/write"
            encoding.codec = "json"
        "#})
        .unwrap_err();

        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn flat_format_error_on_missing_uri() {
        let err = toml::from_str::<OpenTelemetryConfig>(indoc! {r#"
            protocol = "http"
            encoding.codec = "json"
        "#})
        .unwrap_err();

        assert!(err.to_string().contains("uri"));
    }

    #[test]
    fn flat_format_error_on_invalid_protocol_type() {
        let err = toml::from_str::<OpenTelemetryConfig>(indoc! {r#"
            protocol = 123
            uri = "http://localhost:8889/write"
        "#})
        .unwrap_err();

        assert_ne!(err.to_string(), "");
    }

    #[test]
    fn flat_http_retry_strategy_parses() {
        let config: OpenTelemetryConfig = toml::from_str(indoc! {r#"
            protocol = "http"
            uri = "http://localhost:8889/write"
            encoding.codec = "json"
            retry_strategy.type = "custom"
            retry_strategy.status_codes = [502]
        "#})
        .unwrap();

        match config.0.protocol {
            OtlpProtocol::Http { retry_strategy, .. } => {
                assert_eq!(
                    retry_strategy,
                    RetryStrategy::Custom {
                        status_codes: vec![StatusCode::BAD_GATEWAY],
                    }
                );
            }
            OtlpProtocol::Grpc { .. } => panic!("expected HTTP protocol"),
        }
    }

    #[test]
    fn grpc_compression_uses_the_sink_config() {
        for (compression, expected) in [
            ("none", None),
            ("gzip", Some(CompressionEncoding::Gzip)),
            ("zstd", Some(CompressionEncoding::Zstd)),
        ] {
            let config: OpenTelemetryConfig = serde_json::from_value(json!({
                "protocol": "grpc",
                "uri": "http://localhost:4317",
                "compression": compression,
            }))
            .unwrap();
            let ValidatedOpenTelemetry(ValidatedProtocol::Grpc { config, .. }) =
                config.validate().unwrap()
            else {
                panic!("expected gRPC configuration");
            };
            assert_eq!(config.compression, expected);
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
            let expected = format!("`{field}` is only valid when `protocol` is `http`");
            assert!(
                errors.iter().any(|error| error.contains(&expected)),
                "unexpected errors: {errors:?}"
            );
        }
    }
}
