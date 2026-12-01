use std::{
    net::Ipv6Addr,
    path::{Path, PathBuf},
};

use percent_encoding::percent_decode_str;
use rand::RngExt;
use rumqttc::{MqttOptions, Proxy, ProxyAuth, ProxyType, QoS, TlsConfiguration, Transport};
use snafu::ResultExt;
use url::Url;
use vector_lib::codecs::JsonSerializerConfig;

use crate::{
    codecs::EncodingConfig,
    common::mqtt::{
        ConfigurationError, ConfigurationSnafu, MqttCommonConfig, MqttConnector, MqttError,
        TlsSnafu,
    },
    config::{AcknowledgementsConfig, Input, ProxyConfig, SinkConfig, SinkContext, ValidatedSink},
    sinks::{Healthcheck, VectorSink, mqtt::sink::MqttSink, prelude::*},
    template::{ConfinementConfig, Template},
    tls::{MaybeTlsSettings, TlsConfig, TlsSettings},
};

/// Configuration for the `mqtt` sink
#[configurable_component(sink("mqtt"))]
#[derive(Clone, Debug)]
pub struct MqttSinkConfig {
    #[serde(flatten)]
    pub common: MqttCommonConfig,

    /// If set to true, the MQTT session is cleaned on login.
    #[serde(default = "default_clean_session")]
    pub clean_session: bool,

    /// MQTT publish topic (templates allowed)
    pub topic: Template,

    /// Whether the messages should be retained by the server
    #[serde(default = "default_retain")]
    pub retain: bool,

    /// Connect to the broker through the configured `proxy`.
    ///
    /// When enabled, the `proxy` settings (this sink's, the global ones, and the `HTTP_PROXY`,
    /// `HTTPS_PROXY`, and `NO_PROXY` environment variables) apply as they do for the `http` sink.
    /// Disabled by default, so existing sinks keep connecting directly.
    #[serde(default)]
    pub use_proxy: bool,

    /// CA certificate used to verify an `https://` proxy, in PEM or DER format.
    ///
    /// Only used with `use_proxy`. When set, this is the only CA trusted for the proxy; when unset,
    /// the proxy's certificate is verified against the system root certificates. The `tls`
    /// settings apply to the broker only.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "/path/to/proxy_ca.pem"))]
    pub proxy_ca_file: Option<PathBuf>,

    pub encoding: EncodingConfig,

    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    #[serde(default = "default_qos")]
    pub quality_of_service: MqttQoS,

    #[serde(flatten)]
    pub confinement: ConfinementConfig,
}

/// Supported Quality of Service types for MQTT.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::enum_variant_names)]
pub enum MqttQoS {
    /// `AtLeastOnce`.
    #[default]
    AtLeastOnce,

    /// `AtMostOnce`.
    AtMostOnce,

    /// `ExactlyOnce`.
    ExactlyOnce,
}

impl From<MqttQoS> for QoS {
    fn from(value: MqttQoS) -> Self {
        match value {
            MqttQoS::AtLeastOnce => QoS::AtLeastOnce,
            MqttQoS::AtMostOnce => QoS::AtMostOnce,
            MqttQoS::ExactlyOnce => QoS::ExactlyOnce,
        }
    }
}

const fn default_clean_session() -> bool {
    false
}

const fn default_qos() -> MqttQoS {
    MqttQoS::AtLeastOnce
}

const fn default_retain() -> bool {
    false
}

impl Default for MqttSinkConfig {
    fn default() -> Self {
        Self {
            common: MqttCommonConfig::default(),
            clean_session: default_clean_session(),

            topic: Template::try_from("vector").expect("Cannot parse as a template"),
            retain: default_retain(),
            use_proxy: false,
            proxy_ca_file: None,
            encoding: JsonSerializerConfig::default().into(),
            acknowledgements: AcknowledgementsConfig::default(),
            quality_of_service: MqttQoS::default(),
            confinement: ConfinementConfig::default(),
        }
    }
}

impl_generate_config_from_default!(MqttSinkConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "mqtt")]
impl SinkConfig for MqttSinkConfig {
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.confinement)
    }

    fn input(&self) -> Input {
        Input::log()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedMqttSink {
    topic: ConfinedTemplate,
}

#[async_trait::async_trait]
impl ValidatedSink for MqttSinkConfig {
    type Validated = ValidatedMqttSink;

    fn validate(&self) -> crate::Result<ValidatedMqttSink> {
        // Reject an empty client ID, matching `build_connector` which rejects it
        // before the runtime connector is created.
        if self.common.client_id.as_deref() == Some("") {
            return Err(Box::new(MqttError::Configuration {
                source: ConfigurationError::EmptyClientId,
            }));
        }
        // Username and password must be either both provided or both missing.
        match (&self.common.user, &self.common.password) {
            (Some(_), Some(_)) | (None, None) => {}
            _ => {
                return Err(Box::new(MqttError::Configuration {
                    source: ConfigurationError::InvalidCredentials,
                }));
            }
        }
        self.encoding.validate()?;
        let topic = self
            .topic
            .clone()
            .confine(&self.confinement, Self::NAME, "topic")?;
        Ok(ValidatedMqttSink { topic })
    }

    async fn build(
        &self,
        validated: &ValidatedMqttSink,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let ValidatedMqttSink { topic } = validated.clone();
        let connector = self.build_connector(cx.proxy())?;
        let sink = MqttSink::new(self, topic, connector.clone())?;
        Ok((
            VectorSink::from_event_streamsink(sink),
            Box::pin(async move { connector.healthcheck() }),
        ))
    }
}

impl MqttSinkConfig {
    fn build_connector(&self, proxy: &ProxyConfig) -> Result<MqttConnector, MqttError> {
        let client_id = self.common.client_id.clone().unwrap_or_else(|| {
            let hash = rand::rng()
                .sample_iter(&rand_distr::Alphanumeric)
                .take(6)
                .map(char::from)
                .collect::<String>();
            format!("vectorSink{hash}")
        });

        if client_id.is_empty() {
            return Err(ConfigurationError::EmptyClientId).context(ConfigurationSnafu);
        }
        let tls =
            MaybeTlsSettings::from_config(self.common.tls.as_ref(), false).context(TlsSnafu)?;
        let mut options =
            MqttOptions::new(&client_id, (self.common.host.as_str(), self.common.port));
        options.set_keep_alive(self.common.keep_alive);
        options.set_max_packet_size(self.common.max_packet_size, self.common.max_packet_size);
        options.set_clean_session(self.clean_session);
        match (&self.common.user, &self.common.password) {
            (Some(user), Some(password)) => {
                options.set_credentials(user, password.clone());
            }
            (None, None) => {}
            _ => {
                return Err(MqttError::Configuration {
                    source: ConfigurationError::InvalidCredentials,
                });
            }
        }
        if let Some(tls) = tls.tls() {
            let ca = tls.authorities_pem().flatten().collect();
            let client_auth = tls.identity_pem();
            // Honor the user-configured `tls.alpn_protocols` (e.g. `x-amzn-mqtt-ca`, required to
            // reach AWS IoT Core over port 443), falling back to `mqtt` when it is not set.
            let alpn = self
                .common
                .tls
                .as_ref()
                .and_then(|tls| tls.options.alpn_protocols.as_ref())
                .filter(|protocols| !protocols.is_empty())
                .map_or_else(
                    || vec![b"mqtt".to_vec()],
                    |protocols| protocols.iter().map(|p| p.clone().into_bytes()).collect(),
                );
            options.set_transport(Transport::Tls(TlsConfiguration::Simple {
                ca,
                client_auth,
                alpn: Some(alpn),
            }));
        }
        if !self.use_proxy && self.proxy_ca_file.is_some() {
            warn!(message = "Ignoring `proxy_ca_file` because `use_proxy` is not enabled.");
        }
        if self.use_proxy {
            if let Some(proxy) = build_proxy(
                proxy,
                &self.common.host,
                self.common.port,
                tls.tls().is_some(),
                self.proxy_ca_file.as_deref(),
            )
            .context(ConfigurationSnafu)?
            {
                info!(
                    message = "Connecting to the MQTT broker through a proxy.",
                    proxy = %format!("{}:{}", proxy.addr, proxy.port),
                );
                options.set_proxy(proxy);
            } else {
                info!(message = "No proxy applies to the MQTT broker, connecting directly.");
            }
        }
        Ok(MqttConnector::new(options))
    }
}

/// Selects the proxy for the broker connection from Vector's standard `proxy` settings: the
/// `https` proxy when the broker connection uses TLS, the `http` proxy otherwise. The broker is
/// reached through an HTTP `CONNECT` tunnel, so broker TLS stays end-to-end. Proxy selection
/// matches the `http` sink's (`lib/vector-http/src/connector.rs`).
fn build_proxy(
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
    broker_tls: bool,
    proxy_ca_file: Option<&Path>,
) -> Result<Option<Proxy>, ConfigurationError> {
    // Bracket IPv6 literals as in the `http` sink's URI authority, so `[::1]:1883` entries match.
    let authority = if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    if !proxy.enabled || proxy.no_proxy.matches(host) || proxy.no_proxy.matches(&authority) {
        return Ok(None);
    }
    let Some(endpoint) = (if broker_tls {
        &proxy.https
    } else {
        &proxy.http
    }) else {
        return Ok(None);
    };
    // Messages never include `endpoint`, it may carry proxy credentials.
    let invalid = |reason: &str| ConfigurationError::InvalidProxy {
        reason: reason.to_owned(),
    };
    let url = Url::parse(endpoint).map_err(|_| invalid("proxy endpoint is not a valid URL"))?;
    let ty = match url.scheme() {
        "http" => ProxyType::Http,
        // `proxy_ca_file` is only read here, once an `https://` proxy actually applies.
        "https" => ProxyType::Https(
            proxy_tls(proxy_ca_file)
                .map_err(|reason| ConfigurationError::InvalidProxy { reason })?,
        ),
        _ => {
            return Err(invalid(
                "only `http://` and `https://` proxy endpoints are supported",
            ));
        }
    };
    // rumqttc uses `addr` both to connect (needs `[...]`) and as the TLS server name (must not
    // have them), so an IPv6 literal can only work without TLS to the proxy.
    if matches!(ty, ProxyType::Https(_)) && matches!(url.host(), Some(url::Host::Ipv6(_))) {
        return Err(invalid(
            "IPv6 address literals are not supported for `https://` proxy endpoints",
        ));
    }
    let addr = url
        .host_str()
        .ok_or_else(|| invalid("proxy endpoint has no host"))?
        .to_owned();
    let decode = |part: &str| {
        percent_decode_str(part)
            .decode_utf8()
            .map(std::borrow::Cow::into_owned)
            .map_err(|_| invalid("proxy credentials are not valid UTF-8"))
    };
    // Like the `http` sink, credentials are only sent when the URL has a password.
    let auth = match url.password() {
        None => ProxyAuth::None,
        Some(password) => ProxyAuth::Basic {
            username: decode(url.username())?,
            password: decode(password)?,
        },
    };
    Ok(Some(Proxy {
        ty,
        auth,
        addr,
        port: url
            .port_or_known_default()
            .ok_or_else(|| invalid("proxy endpoint has no port"))?,
    }))
}

/// TLS to an `https://` proxy is verified against `proxy_ca_file` when set, the platform roots
/// otherwise. Unlike the `http` sink, the sink's `tls` settings (CA and client certificate) are
/// kept for the broker, since the proxy and the broker are often signed by different CAs.
fn proxy_tls(proxy_ca_file: Option<&Path>) -> Result<TlsConfiguration, String> {
    let Some(ca_file) = proxy_ca_file else {
        return TlsConfiguration::try_default_rustls()
            .map_err(|_| "could not load platform root certificates for the proxy".to_owned());
    };
    let ca: Vec<u8> = TlsSettings::from_options(Some(&TlsConfig {
        ca_file: Some(ca_file.to_owned()),
        ..Default::default()
    }))
    .map_err(|error| format!("could not load `proxy_ca_file`: {error}"))?
    .authorities_pem()
    .flatten()
    .collect();
    if ca.is_empty() {
        return Err("`proxy_ca_file` contains no certificates".to_owned());
    }
    Ok(TlsConfiguration::Simple {
        ca,
        client_auth: None,
        alpn: None,
    })
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use std::io;

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use vector_lib::tls::TlsEnableableConfig;

    use super::*;
    use crate::config::ValidatedSink;
    use crate::template::{ConfinementConfig, Template};

    fn proxy_config(http: Option<&str>, https: Option<&str>) -> ProxyConfig {
        ProxyConfig {
            http: http.map(Into::into),
            https: https.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn proxy_ignored_unless_use_proxy() {
        let proxy = proxy_config(Some("http://proxy:3128"), None);
        let config = MqttSinkConfig::default();
        assert!(
            config
                .build_connector(&proxy)
                .unwrap()
                .options
                .proxy()
                .is_none()
        );
        let config = MqttSinkConfig {
            use_proxy: true,
            ..Default::default()
        };
        assert!(
            config
                .build_connector(&proxy)
                .unwrap()
                .options
                .proxy()
                .is_some()
        );
    }

    #[test]
    fn proxy_picked_by_broker_tls() {
        let config = proxy_config(Some("http://plain:3128"), Some("http://secure:3129"));
        let plain = build_proxy(&config, "broker", 1883, false, None)
            .unwrap()
            .unwrap();
        assert_eq!((plain.addr.as_str(), plain.port), ("plain", 3128));
        let secure = build_proxy(&config, "broker", 8883, true, None)
            .unwrap()
            .unwrap();
        assert_eq!((secure.addr.as_str(), secure.port), ("secure", 3129));
        assert!(matches!(secure.auth, ProxyAuth::None));
    }

    #[test]
    fn proxy_basic_auth_is_decoded() {
        let config = proxy_config(Some("http://us%40er:p%3Ass@proxy"), None);
        let proxy = build_proxy(&config, "broker", 1883, false, None)
            .unwrap()
            .unwrap();
        assert_eq!(proxy.port, 80);
        assert!(matches!(
            proxy.auth,
            ProxyAuth::Basic { ref username, ref password } if username == "us@er" && password == "p:ss"
        ));
    }

    #[test]
    fn proxy_skipped_when_disabled_unset_or_bypassed() {
        let mut config = proxy_config(Some("http://proxy:3128"), None);
        assert!(
            build_proxy(&config, "broker", 1883, true, None)
                .unwrap()
                .is_none()
        );
        config.no_proxy = "broker".into();
        assert!(
            build_proxy(&config, "broker", 1883, false, None)
                .unwrap()
                .is_none()
        );
        config = proxy_config(Some("http://proxy:3128"), None);
        config.enabled = false;
        assert!(
            build_proxy(&config, "broker", 1883, false, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn proxy_https_endpoint_uses_tls() {
        let config = proxy_config(None, Some("https://proxy"));
        let proxy = build_proxy(&config, "broker", 8883, true, None)
            .unwrap()
            .unwrap();
        assert_eq!(proxy.port, 443);
        assert!(matches!(proxy.ty, ProxyType::Https(_)));
    }

    #[test]
    fn proxy_auth_requires_password() {
        let config = proxy_config(Some("http://user@proxy:3128"), None);
        let proxy = build_proxy(&config, "broker", 1883, false, None)
            .unwrap()
            .unwrap();
        assert!(matches!(proxy.auth, ProxyAuth::None));
    }

    #[test]
    fn proxy_https_endpoint_trusts_proxy_ca_file_only() {
        let proxy = proxy_config(None, Some("https://proxy:3129"));
        let ca_file = crate::tls::TEST_PEM_CA_PATH;
        let broker_tls = Some(TlsEnableableConfig {
            enabled: Some(true),
            options: crate::tls::TlsConfig {
                ca_file: Some(ca_file.into()),
                crt_file: Some(crate::tls::TEST_PEM_CLIENT_CRT_PATH.into()),
                key_file: Some(crate::tls::TEST_PEM_CLIENT_KEY_PATH.into()),
                ..Default::default()
            },
        });
        let connector_proxy = |proxy_ca_file: Option<&str>| {
            let config = MqttSinkConfig {
                common: MqttCommonConfig {
                    tls: broker_tls.clone(),
                    ..Default::default()
                },
                use_proxy: true,
                proxy_ca_file: proxy_ca_file.map(Into::into),
                ..Default::default()
            };
            config
                .build_connector(&proxy)
                .unwrap()
                .options
                .proxy()
                .unwrap()
        };
        // The broker's `tls` settings are not reused for the proxy: system roots, no client cert.
        assert!(matches!(
            connector_proxy(None).ty,
            ProxyType::Https(TlsConfiguration::Rustls(_))
        ));
        assert!(matches!(
            connector_proxy(Some(ca_file)).ty,
            ProxyType::Https(TlsConfiguration::Simple { ref ca, client_auth: None, .. }) if !ca.is_empty()
        ));
    }

    #[test]
    fn proxy_no_proxy_matches_cidr_and_host_port() {
        let mut config = proxy_config(Some("http://proxy:3128"), None);
        config.no_proxy = "10.0.0.0/8".into();
        assert!(
            build_proxy(&config, "10.1.2.3", 1883, false, None)
                .unwrap()
                .is_none()
        );
        config.no_proxy = "broker:1883".into();
        assert!(
            build_proxy(&config, "broker", 1883, false, None)
                .unwrap()
                .is_none()
        );
        assert!(
            build_proxy(&config, "broker", 1884, false, None)
                .unwrap()
                .is_some()
        );
    }

    /// Reads from `stream` until `buf` contains `needle`.
    async fn read_until(
        stream: &mut (impl AsyncRead + Unpin),
        buf: &mut Vec<u8>,
        needle: &[u8],
    ) -> io::Result<()> {
        let mut chunk = [0u8; 4096];
        while !buf.windows(needle.len()).any(|window| window == needle) {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    /// Serves one connection as an HTTP `CONNECT` proxy and returns the request head plus the
    /// tunneled bytes, read until they contain `expect`.
    async fn serve_connect(
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        expect: &[u8],
    ) -> io::Result<(String, Vec<u8>)> {
        let mut head = Vec::new();
        read_until(&mut stream, &mut head, b"\r\n\r\n").await?;
        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await?;
        let mut tunneled = Vec::new();
        read_until(&mut stream, &mut tunneled, expect).await?;
        Ok((String::from_utf8_lossy(&head).into_owned(), tunneled))
    }

    /// Runs the sink's MQTT event loop against a fake proxy at `proxy_url(addr)`, served over TLS
    /// when `server_tls` is set.
    async fn capture_through_proxy(
        config: MqttSinkConfig,
        proxy_url: impl FnOnce(std::net::SocketAddr) -> String,
        server_tls: Option<TlsEnableableConfig>,
        expect: &[u8],
    ) -> io::Result<(String, Vec<u8>)> {
        let mut listener = MaybeTlsSettings::from_config(server_tls.as_ref(), true)
            .unwrap()
            .bind(&"127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let url = proxy_url(listener.local_addr().unwrap());
        let proxy = proxy_config(Some(&url), Some(&url));
        let (_client, mut eventloop) = config.build_connector(&proxy).unwrap().connect();
        let driver = tokio::spawn(async move { while eventloop.poll().await.is_ok() {} });
        let serve = async {
            let stream = listener.accept().await.map_err(io::Error::other)?;
            serve_connect(stream, expect).await
        };
        let captured = tokio::time::timeout(Duration::from_secs(10), serve)
            .await
            .expect("client never reached the proxy");
        driver.abort();
        captured
    }

    /// Writes a `127.0.0.1` server certificate signed by the test CA, with its key. rustls needs a
    /// subject alternative name, which the checked-in test certificates do not have.
    fn proxy_server_tls() -> TlsEnableableConfig {
        use openssl::{
            asn1::Asn1Time,
            bn::BigNum,
            ec::{EcGroup, EcKey},
            hash::MessageDigest,
            nid::Nid,
            pkey::PKey,
            x509::{
                X509, X509NameBuilder,
                extension::{BasicConstraints, ExtendedKeyUsage, SubjectAlternativeName},
            },
        };

        let ca = X509::from_pem(&std::fs::read(crate::tls::TEST_PEM_CA_PATH).unwrap()).unwrap();
        let ca_key =
            PKey::private_key_from_pem(&std::fs::read("tests/data/ca/private/ca.key.pem").unwrap())
                .unwrap();
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "127.0.0.1").unwrap();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap())
            .unwrap();
        cert.set_subject_name(&name.build()).unwrap();
        cert.set_issuer_name(ca.subject_name()).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        cert.append_extension(BasicConstraints::new().build().unwrap())
            .unwrap();
        cert.append_extension(ExtendedKeyUsage::new().server_auth().build().unwrap())
            .unwrap();
        let san = SubjectAlternativeName::new()
            .ip("127.0.0.1")
            .build(&cert.x509v3_context(Some(&ca), None))
            .unwrap();
        cert.append_extension(san).unwrap();
        cert.sign(&ca_key, MessageDigest::sha256()).unwrap();

        let dir = crate::test_util::temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let (crt_file, key_file) = (dir.join("proxy.crt"), dir.join("proxy.key"));
        std::fs::write(&crt_file, cert.build().to_pem().unwrap()).unwrap();
        std::fs::write(&key_file, key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        TlsEnableableConfig {
            enabled: Some(true),
            options: crate::tls::TlsConfig {
                crt_file: Some(crt_file),
                key_file: Some(key_file),
                ..Default::default()
            },
        }
    }

    fn tls_broker_config() -> MqttSinkConfig {
        MqttSinkConfig {
            common: MqttCommonConfig {
                host: "broker.invalid".into(),
                port: 8883,
                tls: Some(TlsEnableableConfig {
                    enabled: Some(true),
                    options: crate::tls::TlsConfig {
                        ca_file: Some(crate::tls::TEST_PEM_CA_PATH.into()),
                        ..Default::default()
                    },
                }),
                ..Default::default()
            },
            use_proxy: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn tls_broker_is_tunneled_with_broker_sni() {
        let (head, tunneled) = capture_through_proxy(
            tls_broker_config(),
            |addr| format!("http://{addr}"),
            None,
            b"broker.invalid",
        )
        .await
        .unwrap();
        assert!(
            head.starts_with("CONNECT broker.invalid:8883 HTTP/1.1\r\n"),
            "{head}"
        );
        // A TLS ClientHello addressed to the broker, not the proxy.
        assert_eq!(tunneled.first(), Some(&0x16));
    }

    #[tokio::test]
    async fn tls_broker_is_tunneled_through_https_proxy_trusted_by_proxy_ca_file() {
        let config = MqttSinkConfig {
            proxy_ca_file: Some(crate::tls::TEST_PEM_CA_PATH.into()),
            ..tls_broker_config()
        };
        let (head, tunneled) = capture_through_proxy(
            config,
            |addr| format!("https://{addr}"),
            Some(proxy_server_tls()),
            b"broker.invalid",
        )
        .await
        .unwrap();
        assert!(
            head.starts_with("CONNECT broker.invalid:8883 HTTP/1.1\r\n"),
            "{head}"
        );
        // The broker's ClientHello, sent inside the TLS session with the proxy.
        assert_eq!(tunneled.first(), Some(&0x16));
    }

    #[tokio::test]
    async fn https_proxy_not_trusted_without_proxy_ca_file() {
        // The test CA is only in the broker's `tls.ca_file`, which must not be used for the proxy.
        let result = capture_through_proxy(
            tls_broker_config(),
            |addr| format!("https://{addr}"),
            Some(proxy_server_tls()),
            b"broker.invalid",
        )
        .await;
        assert!(result.is_err(), "proxy handshake should be rejected");
    }

    #[tokio::test]
    async fn plain_broker_is_tunneled_with_proxy_auth() {
        let config = MqttSinkConfig {
            common: MqttCommonConfig {
                host: "broker.invalid".into(),
                ..Default::default()
            },
            use_proxy: true,
            ..Default::default()
        };
        let (head, tunneled) = capture_through_proxy(
            config,
            |addr| format!("http://us%40er:p%3Ass@{addr}"),
            None,
            b"MQTT",
        )
        .await
        .unwrap();
        assert!(
            head.starts_with("CONNECT broker.invalid:1883 HTTP/1.1\r\n"),
            "{head}"
        );
        // base64("us@er:p:ss")
        assert!(
            head.contains("Proxy-Authorization: Basic dXNAZXI6cDpzcw==\r\n"),
            "{head}"
        );
        // An MQTT CONNECT packet.
        assert_eq!(tunneled.first(), Some(&0x10));
    }

    #[test]
    fn proxy_ca_file_only_read_when_https_proxy_applies() {
        let missing = Some("/nonexistent/proxy_ca.pem");
        let connect = |proxy: ProxyConfig| {
            MqttSinkConfig {
                common: MqttCommonConfig {
                    host: "localhost".into(),
                    ..Default::default()
                },
                use_proxy: true,
                proxy_ca_file: missing.map(Into::into),
                ..Default::default()
            }
            .build_connector(&proxy)
        };
        // Bypassed, disabled, and `http://` proxies never need the CA.
        let mut bypassed = proxy_config(Some("https://proxy:3129"), None);
        bypassed.no_proxy = "localhost".into();
        let mut disabled = proxy_config(Some("https://proxy:3129"), None);
        disabled.enabled = false;
        for proxy in [
            bypassed,
            disabled,
            proxy_config(Some("http://proxy:3128"), None),
        ] {
            assert!(connect(proxy).is_ok());
        }
        let err = connect(proxy_config(Some("https://proxy:3129"), None))
            .err()
            .unwrap();
        assert!(err.to_string().contains("proxy_ca_file"), "{err}");
    }

    #[test]
    fn no_proxy_matches_bracketed_ipv6_broker_with_port() {
        let mut config = proxy_config(Some("http://proxy:3128"), None);
        config.no_proxy = "[::1]:1883".into();
        assert!(
            build_proxy(&config, "::1", 1883, false, None)
                .unwrap()
                .is_none()
        );
        assert!(
            build_proxy(&config, "::1", 1884, false, None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn proxy_rejects_ipv6_https_endpoint() {
        let config = proxy_config(None, Some("https://[::1]:3129"));
        assert!(build_proxy(&config, "broker", 8883, true, None).is_err());
        let config = proxy_config(Some("http://[::1]:3128"), None);
        let proxy = build_proxy(&config, "broker", 1883, false, None)
            .unwrap()
            .unwrap();
        assert_eq!(proxy.addr, "[::1]");
    }

    #[test]
    fn proxy_rejects_unknown_scheme_without_leaking_credentials() {
        let config = proxy_config(None, Some("socks5://user:secret@proxy:1080"));
        let err = build_proxy(&config, "broker", 8883, true, None).unwrap_err();
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<MqttSinkConfig>();
    }

    #[test]
    fn validate_rejects_empty_client_id() {
        let config = MqttSinkConfig {
            common: MqttCommonConfig {
                client_id: Some(String::new()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            config.validate().is_err(),
            "an empty client_id should fail validation"
        );
    }

    #[test]
    fn validate_rejects_partial_credentials() {
        let config = MqttSinkConfig {
            common: MqttCommonConfig {
                user: Some("user".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            config.validate().is_err(),
            "credentials with only a username should fail validation"
        );
    }

    #[test]
    fn validate_returns_confined_topic() {
        let config = MqttSinkConfig {
            topic: Template::try_from("test-topic").unwrap(),
            ..Default::default()
        };
        let validated = config.validate().expect("validation should succeed");
        assert_eq!(validated.topic.to_string(), "test-topic");
    }

    #[test]
    fn confinement_rejects_unconfined_topic() {
        let template = Template::try_from("{{ topic }}").unwrap();
        let config = ConfinementConfig::default();
        let result = template.confine(&config, "mqtt", "topic");
        assert!(result.is_err());
    }

    #[test]
    fn confinement_opt_out_allows_unconfined_topic() {
        let template = Template::try_from("{{ topic }}").unwrap();
        let config = ConfinementConfig {
            dangerously_allow_unconfined_template_resolution: true,
        };
        let result = template.confine(&config, "mqtt", "topic");
        assert!(result.is_ok());
    }

    #[test]
    fn confinement_allows_prefixed_topic() {
        let template = Template::try_from("events-{{ env }}").unwrap();
        let config = ConfinementConfig::default();
        let result = template.confine(&config, "mqtt", "topic");
        assert!(result.is_ok());
    }
}
