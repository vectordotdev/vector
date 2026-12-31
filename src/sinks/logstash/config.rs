use std::{num::NonZeroU64, time::Duration};

use super::{
    LogstashSinkError,
    compression::LogstashCompression,
    service::{LogstashRequest, LogstashResponse, LogstashService},
    sink::LogstashSink,
};
use crate::{
    config::ValidatedSink,
    sinks::{prelude::*, util::service::TowerRequestConfigDefaults},
    tls::{MaybeTlsSettings, TlsEnableableConfig},
};

/// Configuration for the `logstash` sink.
#[configurable_component(sink(
    "logstash",
    "Deliver log events to Logstash Beats inputs over the Lumberjack protocol."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct LogstashConfig {
    #[configurable(metadata(docs::examples = "example_routing()"))]
    pub(super) routing: RoutingConfig,

    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub(super) encoding: Transformer,

    #[serde(default)]
    pub(super) compression: LogstashCompression,

    /// The time to wait for the receiver before the window is retried on a new connection.
    ///
    /// This bounds connecting, the TLS handshake, writing a window, and the time since the last
    /// ACK received from the receiver, keep-alive ACKs included.
    #[serde(default = "default_ack_timeout_secs")]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "ACK Timeout"))]
    pub(super) ack_timeout_secs: NonZeroU64,

    #[serde(default)]
    pub(super) batch: BatchConfig<LogstashDefaultBatchSettings>,

    #[serde(default)]
    pub(super) request: TowerRequestConfig<LogstashTowerRequestConfigDefaults>,

    #[serde(default)]
    pub(super) tls: Option<TlsEnableableConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub(super) acknowledgements: AcknowledgementsConfig,
}

/// Routing options for sending windows to Logstash Beats inputs.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RoutingConfig {
    /// The Logstash Beats inputs to which to connect.
    ///
    /// Both IP addresses and hostnames are accepted formats.
    ///
    /// Each endpoint _must_ include a port. Exactly one endpoint is supported.
    #[configurable(metadata(docs::examples = "127.0.0.1:5044"))]
    #[configurable(metadata(docs::examples = "logstash.example.com:5044"))]
    pub(super) endpoints: Vec<String>,
}

fn example_routing() -> RoutingConfig {
    RoutingConfig {
        endpoints: vec!["127.0.0.1:5044".to_string()],
    }
}

const fn default_ack_timeout_secs() -> NonZeroU64 {
    NonZeroU64::new(30).expect("ACK timeout default must be nonzero")
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LogstashDefaultBatchSettings;

impl SinkBatchSettings for LogstashDefaultBatchSettings {
    const MAX_EVENTS: Option<usize> = Some(2048);
    const MAX_BYTES: Option<usize> = Some(10_000_000);
    const TIMEOUT_SECS: f64 = 1.0;
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LogstashTowerRequestConfigDefaults;

impl TowerRequestConfigDefaults for LogstashTowerRequestConfigDefaults {
    // `ack_timeout_secs` bounds each window; a slow but live receiver must not trigger a retry.
    const TIMEOUT_SECS: u64 = i64::MAX as u64; // i64 avoids TOML deserialize issue
}

impl GenerateConfig for LogstashConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::json!({ "routing": { "endpoints": ["127.0.0.1:5044"] } })
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "logstash")]
impl SinkConfig for LogstashConfig {
    fn input(&self) -> Input {
        Input::log()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedLogstash {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) batch_settings: BatcherSettings,
    pub(super) request_settings: crate::sinks::util::TowerRequestSettings,
}

#[async_trait::async_trait]
impl ValidatedSink for LogstashConfig {
    type Validated = ValidatedLogstash;

    fn validate(&self) -> crate::Result<ValidatedLogstash> {
        let (host, port) = self.validate_endpoint()?;
        let batch_settings = self.batch.validate()?.into_batcher_settings()?;
        let request_settings = self.request.into_settings();

        Ok(ValidatedLogstash {
            host,
            port,
            batch_settings,
            request_settings,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedLogstash,
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let tls = MaybeTlsSettings::from_config(self.tls.as_ref(), false)?;
        let ValidatedLogstash {
            host,
            port,
            batch_settings,
            request_settings,
        } = validated.clone();

        let service = LogstashService::new(
            host,
            port,
            tls,
            Duration::from_secs(self.ack_timeout_secs.get()),
        );

        let healthcheck = healthcheck(service.clone()).boxed();

        let service = ServiceBuilder::new()
            .settings(request_settings, LogstashRetryLogic)
            .service(service);

        let sink = LogstashSink {
            batch_settings,
            transformer: self.encoding.clone(),
            compression: self.compression,
            service,
        };

        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

/// Checks that a connection, including the TLS handshake when enabled, can be opened.
async fn healthcheck(service: LogstashService) -> crate::Result<()> {
    service.connect().await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct LogstashRetryLogic;

impl RetryLogic for LogstashRetryLogic {
    type Error = LogstashSinkError;
    type Request = LogstashRequest;
    type Response = LogstashResponse;

    fn is_retriable_error(&self, _error: &Self::Error) -> bool {
        true
    }
}

impl LogstashConfig {
    fn validate_endpoint(&self) -> crate::Result<(String, u16)> {
        match self.routing.endpoints.as_slice() {
            [endpoint] => {
                let uri = endpoint.parse::<http::Uri>()?;
                let host = uri
                    .host()
                    .ok_or_else(|| format!("Missing host in endpoint `{endpoint}`."))?;
                let host = host
                    .strip_prefix('[')
                    .and_then(|host| host.strip_suffix(']'))
                    .unwrap_or(host)
                    .to_string();
                let port = uri
                    .port_u16()
                    .ok_or_else(|| format!("Missing port in endpoint `{endpoint}`."))?;
                Ok((host, port))
            }
            [] => Err("`routing.endpoints` must contain an endpoint.".into()),
            _ => Err("`routing.endpoints` must contain exactly one endpoint.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, time::Duration};

    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::*;
    use crate::{
        sinks::util::buffer::compression::CompressionLevel,
        test_util::addr::next_addr,
        tls::{TEST_PEM_CA_PATH, TlsConfig},
    };

    fn parse(yaml: &str) -> LogstashConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<LogstashConfig>();
    }

    #[test]
    fn defaults() {
        let config = parse("routing:\n  endpoints: [\"127.0.0.1:5044\"]");
        assert_eq!(
            config.compression,
            LogstashCompression::Zlib(CompressionLevel::const_default())
        );
        assert_eq!(config.ack_timeout_secs.get(), 30);

        let validated = config.validate().unwrap();
        assert_eq!(validated.host, "127.0.0.1");
        assert_eq!(validated.port, 5044);
        assert_eq!(validated.batch_settings.size_limit, 10_000_000);
        assert_eq!(validated.batch_settings.item_limit, 2048);
        assert_eq!(validated.batch_settings.timeout, Duration::from_secs(1));
        assert_eq!(
            validated.request_settings.timeout,
            Duration::from_secs(i64::MAX as u64)
        );
        assert_eq!(
            validated.request_settings.retry_attempts,
            isize::MAX as usize
        );
    }

    #[test]
    fn parses_compression() {
        let compression = |value: &str| {
            parse(&format!(
                "routing:\n  endpoints: [\"h:1\"]\ncompression: {value}"
            ))
            .compression
        };
        assert_eq!(compression("none"), LogstashCompression::None);
        assert_eq!(
            compression("{ algorithm: zlib, level: 9 }"),
            LogstashCompression::Zlib(CompressionLevel::Val(9))
        );
        assert!(
            serde_yaml::from_str::<LogstashConfig>(
                "routing:\n  endpoints: [\"h:1\"]\ncompression: gzip"
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_zero_ack_timeout() {
        assert!(
            serde_yaml::from_str::<LogstashConfig>(
                "routing:\n  endpoints: [\"h:1\"]\nack_timeout_secs: 0"
            )
            .is_err()
        );
    }

    #[test]
    fn requires_exactly_one_endpoint() {
        for endpoints in ["[]", "[\"a:5044\", \"b:5044\"]"] {
            let config = parse(&format!("routing:\n  endpoints: {endpoints}"));
            assert!(config.validate().is_err(), "{endpoints} should be rejected");
        }
    }

    #[test]
    fn requires_endpoint_port() {
        let config = parse("routing:\n  endpoints: [\"logstash.example.com\"]");
        assert!(config.validate().is_err());
    }

    #[test]
    fn strips_brackets_from_ipv6_endpoint() {
        let config = parse("routing:\n  endpoints: [\"[::1]:5044\"]");
        assert_eq!(
            config.validate_endpoint().unwrap(),
            ("::1".to_string(), 5044)
        );
    }

    async fn healthcheck(addr: SocketAddr, tls: Option<TlsEnableableConfig>) -> crate::Result<()> {
        let mut config = parse(&format!("routing:\n  endpoints: [\"{addr}\"]"));
        config.tls = tls;
        let validated = config.validate().unwrap();
        let (_sink, healthcheck) =
            ValidatedSink::build(&config, &validated, SinkContext::default())
                .await
                .unwrap();
        healthcheck.await
    }

    fn client_tls() -> TlsEnableableConfig {
        TlsEnableableConfig {
            enabled: Some(true),
            options: TlsConfig {
                ca_file: Some(TEST_PEM_CA_PATH.into()),
                verify_hostname: Some(false),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn healthcheck_passes_when_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        healthcheck(addr, None).await.unwrap();
    }

    #[tokio::test]
    async fn healthcheck_fails_without_receiver() {
        let (_guard, addr) = next_addr();

        assert!(healthcheck(addr, None).await.is_err());
    }

    #[tokio::test]
    async fn healthcheck_passes_after_tls_handshake() {
        let (_guard, addr) = next_addr();
        let tls =
            MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true).unwrap();
        let mut listener = tls.bind(&addr).await.unwrap();
        tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            // Reading drives the server side of the handshake.
            _ = stream.read(&mut [0; 1]).await;
        });

        healthcheck(addr, Some(client_tls())).await.unwrap();
    }

    #[tokio::test]
    async fn healthcheck_fails_on_tls_handshake_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
        });

        assert!(healthcheck(addr, Some(client_tls())).await.is_err());
    }
}
