#![allow(missing_docs)]
use std::{
    error::Error,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::Arc,
};

pub use rdkafka::client::OAuthToken;
use rdkafka::{ClientConfig, ClientContext, Statistics, consumer::ConsumerContext};
use snafu::Snafu;
use tracing::Span;
use vector_lib::{
    configurable::configurable_component, internal_event::emit, sensitive_string::SensitiveString,
};

use crate::{
    internal_events::KafkaStatisticsReceived,
    tls::{PEM_START_MARKER, TlsEnableableConfig},
};

#[derive(Debug, Snafu)]
enum KafkaError {
    #[snafu(display("invalid path: {:?}", path))]
    InvalidPath { path: PathBuf },
}

/// Supported compression types for Kafka.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum KafkaCompression {
    /// No compression.
    #[default]
    None,

    /// Gzip.
    Gzip,

    /// Snappy.
    Snappy,

    /// LZ4.
    Lz4,

    /// Zstandard.
    Zstd,
}

/// Kafka authentication configuration.
#[configurable_component]
#[derive(Clone, Debug, Default)]
pub struct KafkaAuthConfig {
    pub(crate) sasl: Option<KafkaSaslConfig>,

    pub(crate) tls: Option<TlsEnableableConfig>,
}

/// Configuration for SASL authentication when interacting with Kafka.
#[configurable_component]
#[derive(Clone, Debug, Default)]
pub struct KafkaSaslConfig {
    /// Enables SASL authentication.
    ///
    /// Only `PLAIN`- and `SCRAM`-based mechanisms are supported when configuring SASL authentication using `sasl.*`. For
    /// other mechanisms, `librdkafka_options.*` must be used directly to configure other `librdkafka`-specific values.
    /// If using `sasl.kerberos.*` as an example, where `*` is `service.name`, `principal`, `kinit.md`, etc., then
    /// `librdkafka_options.*` as a result becomes `librdkafka_options.sasl.kerberos.service.name`,
    /// `librdkafka_options.sasl.kerberos.principal`, etc.
    ///
    /// See the [librdkafka documentation](https://github.com/edenhill/librdkafka/blob/master/CONFIGURATION.md) for details.
    ///
    /// SASL authentication is not supported on Windows.
    pub(crate) enabled: Option<bool>,

    /// The SASL username.
    #[configurable(metadata(docs::examples = "username"))]
    pub(crate) username: Option<String>,

    /// The SASL password.
    #[configurable(metadata(docs::examples = "password"))]
    pub(crate) password: Option<SensitiveString>,

    /// The SASL mechanism to use.
    #[configurable(metadata(docs::examples = "SCRAM-SHA-256"))]
    #[configurable(metadata(docs::examples = "SCRAM-SHA-512"))]
    pub(crate) mechanism: Option<String>,
}

impl KafkaAuthConfig {
    pub(crate) fn apply(&self, client: &mut ClientConfig) -> crate::Result<()> {
        let sasl_enabled = self.sasl.as_ref().and_then(|s| s.enabled).unwrap_or(false);
        let tls_enabled = self.tls.as_ref().and_then(|s| s.enabled).unwrap_or(false);

        let protocol = match (sasl_enabled, tls_enabled) {
            (false, false) => "plaintext",
            (false, true) => "ssl",
            (true, false) => "sasl_plaintext",
            (true, true) => "sasl_ssl",
        };
        client.set("security.protocol", protocol);

        if sasl_enabled {
            let sasl = self.sasl.as_ref().unwrap();
            if let Some(username) = &sasl.username {
                client.set("sasl.username", username.as_str());
            }
            if let Some(password) = &sasl.password {
                client.set("sasl.password", password.inner());
            }
            if let Some(mechanism) = &sasl.mechanism {
                client.set("sasl.mechanism", mechanism);
            }
        }

        if tls_enabled {
            let tls = self.tls.as_ref().unwrap();

            if let Some(verify_certificate) = &tls.options.verify_certificate {
                client.set(
                    "enable.ssl.certificate.verification",
                    verify_certificate.to_string(),
                );
            }

            if let Some(verify_hostname) = &tls.options.verify_hostname {
                client.set(
                    "ssl.endpoint.identification.algorithm",
                    if *verify_hostname { "https" } else { "none" },
                );
            }

            if let Some(path) = &tls.options.ca_file {
                let text = pathbuf_to_string(path)?;
                if text.contains(PEM_START_MARKER) {
                    client.set("ssl.ca.pem", text);
                } else {
                    client.set("ssl.ca.location", text);
                }
            }

            if let Some(path) = &tls.options.crt_file {
                let text = pathbuf_to_string(path)?;
                if text.contains(PEM_START_MARKER) {
                    client.set("ssl.certificate.pem", text);
                } else {
                    client.set("ssl.certificate.location", text);
                }
            }

            if let Some(path) = &tls.options.key_file {
                let text = pathbuf_to_string(path)?;
                if text.contains(PEM_START_MARKER) {
                    client.set("ssl.key.pem", text);
                } else {
                    client.set("ssl.key.location", text);
                }
            }

            if let Some(pass) = &tls.options.key_pass {
                client.set("ssl.key.password", pass);
            }
        }

        Ok(())
    }
}

fn pathbuf_to_string(path: &Path) -> crate::Result<&str> {
    path.to_str()
        .ok_or_else(|| KafkaError::InvalidPath { path: path.into() }.into())
}

/// Supplies SASL/OAUTHBEARER tokens to a Kafka client.
///
/// librdkafka asks for a token when the client is first polled and again when about 80% of the
/// token's remaining lifetime has passed, but only when the client uses SASL/OAUTHBEARER without
/// librdkafka's built-in OIDC support (`sasl.oauthbearer.method=oidc`). The `kafka` source takes a
/// provider in `KafkaSourceConfig::build_with_oauth_token_provider`.
///
/// The client sends the token to the configured bootstrap servers, which `librdkafka_options` can
/// override, and to the brokers that they advertise. With `security.protocol=sasl_plaintext` or with
/// certificate verification off, the token is not protected in transit. The provider does not get
/// the broker list, so return only tokens meant for the brokers of a configuration that you trust.
///
/// The provider runs on the thread that polls the client, which can be inside a Tokio runtime, so
/// it must not call `block_on`. It should return quickly, for example with a token from a cache
/// that a separate task keeps fresh.
pub trait OAuthTokenProvider: Send + Sync {
    /// Returns the token for the client to use.
    ///
    /// `oauthbearer_config` is the client's `sasl.oauthbearer.config` option, if set. It comes from
    /// the same configuration as the brokers, so do not let it choose the token audience or
    /// identity. `OAuthToken::lifetime_ms` is the expiry time in milliseconds since the Unix epoch,
    /// not a duration. The brokers do not receive `OAuthToken::principal_name`, but librdkafka
    /// writes it in its log messages, including authentication errors, so it must not be secret.
    ///
    /// # Errors
    ///
    /// Returns an error when no valid token is available. Get the first token before the client
    /// starts, so that its first request does not fail. librdkafka asks again about 10 seconds
    /// after an error, and reports the error message as an authentication error when it differs
    /// from the previous one, so the message must not contain the token. A panic, an empty error
    /// message, a token with characters other than visible ASCII, space, tab, CR, or LF, or an
    /// expiry time that overflows when librdkafka converts it to microseconds is replaced with an
    /// error that does not contain the token. The panic hook still prints the panic message, so it
    /// must not contain the token either.
    fn token(&self, oauthbearer_config: Option<&str>) -> Result<OAuthToken, vector_lib::Error>;
}

impl<F> OAuthTokenProvider for F
where
    F: Fn(Option<&str>) -> Result<OAuthToken, vector_lib::Error> + Send + Sync,
{
    fn token(&self, oauthbearer_config: Option<&str>) -> Result<OAuthToken, vector_lib::Error> {
        self(oauthbearer_config)
    }
}

pub(crate) struct KafkaStatisticsContext {
    pub(crate) expose_lag_metrics: bool,
    pub(crate) span: Span,
    /// Answers the SASL/OAUTHBEARER token requests that reach `generate_oauth_token`.
    pub(crate) oauth_token_provider: Option<Arc<dyn OAuthTokenProvider>>,
}

impl ClientContext for KafkaStatisticsContext {
    fn stats(&self, statistics: Statistics) {
        // This callback get executed on a separate thread within the rdkafka library, so we need
        // to propagate the span here to attach the component tags to the emitted events.
        let _entered = self.span.enter();
        emit(KafkaStatisticsReceived {
            statistics: &statistics,
            expose_lag_metrics: self.expose_lag_metrics,
        });
    }

    // rust-rdkafka calls this only for a context that sets `ENABLE_REFRESH_OAUTH_TOKEN`. This
    // context keeps the default `false`, so the sink never calls it. The `kafka` source context
    // sets the constant and forwards its token requests here.
    fn generate_oauth_token(
        &self,
        oauthbearer_config: Option<&str>,
    ) -> Result<OAuthToken, Box<dyn Error>> {
        let provider = self.oauth_token_provider.as_deref().ok_or(
            "Vector has no SASL/OAUTHBEARER token source: use `sasl.oauthbearer.method=oidc` in \
             `librdkafka_options` (Vector cannot refresh `enable.sasl.oauthbearer.unsecure.jwt` \
             tokens; applications that embed Vector can pass a token provider instead)",
        )?;
        // librdkafka does not ask again after an empty error message, and copies a token with
        // characters that it does not allow into its error message. The error is formatted and
        // dropped inside `catch_unwind`, because its `Display` and `Drop` are provider code too.
        let token = catch_unwind(AssertUnwindSafe(|| {
            provider
                .token(oauthbearer_config)
                .map_err(|error| error.to_string())
        }))
        .map_err(|_| "the SASL/OAUTHBEARER token provider panicked")?
        .map_err(|message| -> Box<dyn Error> {
            if message.is_empty() {
                "the SASL/OAUTHBEARER token provider failed without an error message".into()
            } else {
                message.into()
            }
        })?;
        if let Some(offset) = token
            .token
            .bytes()
            .position(|byte| !matches!(byte, b' '..=b'~' | b'\t' | b'\n' | b'\r'))
        {
            return Err(format!(
                "the SASL/OAUTHBEARER token from the provider has a character that is not \
                 allowed at byte {offset}"
            )
            .into());
        }
        // librdkafka multiplies `lifetime_ms` by 1000 in a signed 64-bit integer, without an
        // overflow check, before it validates the expiry time.
        if token.lifetime_ms.checked_mul(1_000).is_none() {
            return Err(
                "the SASL/OAUTHBEARER token from the provider has an expiry time out of range"
                    .into(),
            );
        }
        Ok(token)
    }
}

impl ConsumerContext for KafkaStatisticsContext {}
