use std::{borrow::Cow, fmt::Write as _};

use bytes::BytesMut;
use vector_lib::{
    codecs::{
        NewlineDelimitedEncoder, SyslogSerializer,
        encoding::{
            Framer,
            format::{SyslogHeader, SyslogHeaderRenderer, SyslogRFC},
        },
    },
    configurable::configurable_component,
    event::LogEvent,
};
use vrl::value::Kind;

#[cfg(not(windows))]
use crate::sinks::util::unix::UnixSinkConfig;
use crate::{
    codecs::{Encoder, Transformer, encoding::BoxedFramingError},
    config::{
        AcknowledgementsConfig, DataType, GenerateConfig, Input, SinkConfig, SinkContext,
        ValidatedSink,
    },
    schema,
    sinks::util::{tcp::TcpSinkConfig, udp::UdpSinkConfig},
    template::UnconfinedTemplate,
};

/// Configuration for the `syslog` sink.
///
/// Sends log events as syslog messages over TCP, UDP, or Unix stream sockets.
/// For syslog over TLS (RFC 5425), configure TCP with TLS, RFC 5424, and
/// octet-counting framing.
#[configurable_component(sink(
    "syslog",
    "Deliver log events to a remote syslog endpoint in RFC 5424 or RFC 3164 format."
))]
#[derive(Clone, Debug)]
pub struct SyslogSinkConfig {
    #[serde(flatten)]
    pub headers: SyslogHeaderConfig,

    #[serde(flatten)]
    pub mode: Mode,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,
}

/// Header fields for the syslog sink.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(default)]
pub struct SyslogHeaderConfig {
    /// RFC to use for formatting.
    #[configurable(metadata(docs::examples = "rfc5424"))]
    pub rfc: SyslogRFC,

    /// Facility name or code (0–23). Defaults to `user` for missing or invalid values.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "{{ .facility }}"))]
    pub facility: Option<UnconfinedTemplate>,

    /// Severity name or code (0–7). Defaults to `informational` for missing or invalid values.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "{{ .severity }}"))]
    pub severity: Option<UnconfinedTemplate>,

    /// Application name. Falls back to the event's semantic `service` field, then to `vector`.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "vector"))]
    pub app_name: Option<UnconfinedTemplate>,

    /// Process identifier. Omitted when unavailable.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "{{ .proc_id }}"))]
    pub proc_id: Option<UnconfinedTemplate>,

    /// Message identifier for RFC 5424. Ignored for RFC 3164.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "{{ .msg_id }}"))]
    pub msg_id: Option<UnconfinedTemplate>,
}

impl SyslogHeaderRenderer for SyslogHeaderConfig {
    fn render<'a>(&self, log: &'a LogEvent) -> SyslogHeader<'a> {
        // These headers are optional. Fall back just like a missing codec path.
        // Logging here can feed the same missing field back through internal_logs.
        let render =
            |template: &Option<UnconfinedTemplate>| template.as_ref()?.render_string(log).ok();

        SyslogHeader {
            rfc: self.rfc,
            facility: render(&self.facility).map(|s| Cow::Owned(s.into())),
            severity: render(&self.severity).map(|s| Cow::Owned(s.into())),
            app_name: render(&self.app_name).map(Cow::Owned),
            proc_id: render(&self.proc_id).map(Cow::Owned),
            msg_id: match self.rfc {
                SyslogRFC::Rfc5424 => render(&self.msg_id).map(Cow::Owned),
                SyslogRFC::Rfc3164 => None,
            },
        }
    }
}

/// Syslog sink mode.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The type of socket to use."))]
pub enum Mode {
    /// Send over TCP.
    Tcp(TcpMode),

    /// Send over UDP.
    Udp(UdpMode),

    /// Send over a Unix domain socket (UDS), in stream mode.
    #[serde(alias = "unix")]
    UnixStream(UnixMode),
}

/// TCP configuration.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct TcpMode {
    #[serde(flatten)]
    pub config: TcpSinkConfig,

    #[serde(default)]
    #[configurable(metadata(docs::examples = "framing_example()"))]
    pub framing: SyslogFramingConfig,
}

/// UDP configuration.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct UdpMode {
    #[serde(flatten)]
    pub config: UdpSinkConfig,
}

/// Unix Domain Socket configuration.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct UnixMode {
    #[serde(flatten)]
    pub config: UnixSinkConfig,

    #[serde(default)]
    #[configurable(metadata(docs::examples = "framing_example()"))]
    pub framing: SyslogFramingConfig,
}

const fn framing_example() -> SyslogFramingConfig {
    SyslogFramingConfig {
        method: SyslogFramingMethod::OctetCounting,
    }
}

/// Stream framing configuration.
///
/// Applies only to stream-oriented transports: TCP and Unix stream sockets. UDP
/// sends exactly one syslog message per datagram and does not use framing.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SyslogFramingConfig {
    /// The framing method used to separate syslog messages in stream transports.
    pub method: SyslogFramingMethod,
}

impl SyslogFramingConfig {
    fn build(&self) -> Framer {
        match self.method {
            SyslogFramingMethod::NewlineDelimited => NewlineDelimitedEncoder::default().into(),
            SyslogFramingMethod::OctetCounting => Framer::Boxed(Box::new(OctetCountingEncoder)),
        }
    }
}

/// Stream framing method.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyslogFramingMethod {
    /// Terminates each syslog message with a newline (LF) character.
    ///
    /// This is RFC 6587 non-transparent framing. Use octet-counting if
    /// messages can contain embedded newlines.
    #[default]
    NewlineDelimited,

    /// Prefixes each syslog message with its byte length and a space.
    ///
    /// This is RFC 6587 octet-counting framing. When used with TCP, TLS, and
    /// RFC 5424 messages, this is the framing required by RFC 5425.
    OctetCounting,
}

/// RFC 6587/RFC 5425 octet-counting framing.
#[derive(Clone, Debug, Default)]
struct OctetCountingEncoder;

impl tokio_util::codec::Encoder<()> for OctetCountingEncoder {
    type Error = BoxedFramingError;

    fn encode(&mut self, (): (), buffer: &mut BytesMut) -> Result<(), Self::Error> {
        // The buffer holds exactly one serialized message; prepend its byte
        // length and a space. Writing the digits via `fmt::Write` avoids a
        // `to_string` allocation per frame.
        let payload = buffer.split();
        buffer.reserve(21 + payload.len());
        write!(buffer, "{} ", payload.len()).expect("writing to BytesMut should never fail");
        buffer.extend_from_slice(&payload);

        Ok(())
    }
}

#[cfg(all(test, feature = "syslog-integration-tests"))]
mod integration_tests;

// Workaround for https://github.com/vectordotdev/vector/issues/22198.
#[cfg(windows)]
/// A Unix Domain Socket sink.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct UnixSinkConfig {
    /// The Unix socket path.
    ///
    /// This should be an absolute path.
    #[configurable(metadata(docs::examples = "/path/to/socket"))]
    pub path: std::path::PathBuf,
}

impl GenerateConfig for SyslogSinkConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {
            r#"address: "127.0.0.1:514"
            mode: tcp
            rfc: rfc5424"#,
        })
        .unwrap()
    }
}

impl SyslogSinkConfig {
    fn build_serializer(&self) -> SyslogSerializer {
        SyslogSerializer::with_headers(self.headers.clone()).with_source_structured_data()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "syslog")]
impl SinkConfig for SyslogSinkConfig {
    fn input(&self) -> Input {
        let requirement = schema::Requirement::empty()
            .optional_meaning("host", Kind::bytes().or_undefined())
            .optional_meaning("service", Kind::bytes().or_undefined());

        Input::new(DataType::Log).with_schema_requirement(requirement)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub enum ValidatedSyslog {
    Tcp {
        host: String,
        port: u16,
    },
    Udp,
    #[cfg(unix)]
    UnixStream,
}

#[async_trait::async_trait]
impl ValidatedSink for SyslogSinkConfig {
    type Validated = ValidatedSyslog;

    fn validate(&self) -> crate::Result<ValidatedSyslog> {
        match &self.mode {
            Mode::Tcp(TcpMode { config, .. }) => {
                let (host, port) = config.parse_address()?;
                Ok(ValidatedSyslog::Tcp { host, port })
            }
            Mode::Udp(UdpMode { config }) => {
                config.parse_address()?;
                Ok(ValidatedSyslog::Udp)
            }
            #[cfg(unix)]
            Mode::UnixStream(_) => Ok(ValidatedSyslog::UnixStream),
            #[cfg(not(unix))]
            Mode::UnixStream(_) => {
                Err("Unix stream mode is supported only on Unix platforms.".into())
            }
        }
    }

    async fn build(
        &self,
        validated: &ValidatedSyslog,
        cx: SinkContext,
    ) -> crate::Result<(super::VectorSink, super::Healthcheck)> {
        let serializer = self.build_serializer();
        // No user-configurable transformer: the syslog serializer handles all
        // field extraction internally. Users who need field filtering should
        // use the `socket` sink with `encoding.codec = "syslog"` instead.
        let transformer = Transformer::default();

        match (validated, &self.mode) {
            (ValidatedSyslog::Tcp { host, port }, Mode::Tcp(TcpMode { config, framing })) => {
                let encoder = Encoder::<Framer>::new(framing.build(), serializer.into());
                config.build_with_address(
                    host.clone(),
                    *port,
                    transformer,
                    encoder,
                    cx.input_detach,
                )
            }
            (ValidatedSyslog::Udp, Mode::Udp(UdpMode { config })) => {
                let encoder = Encoder::<()>::new(serializer.into());
                config.build(transformer, encoder, None)
            }
            #[cfg(unix)]
            (ValidatedSyslog::UnixStream, Mode::UnixStream(UnixMode { config, framing })) => {
                let encoder = Encoder::<Framer>::new(framing.build(), serializer.into());
                config.build(
                    transformer,
                    encoder,
                    super::util::service::net::UnixMode::Stream,
                    cx.input_detach,
                )
            }
            #[cfg(not(unix))]
            (_, Mode::UnixStream(_)) => {
                Err("Unix stream mode is supported only on Unix platforms.".into())
            }
            _ => unreachable!("validated state does not match config mode"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::ready, net::SocketAddr, time::Duration};

    use futures::{StreamExt as _, stream};
    use tokio::{
        io::AsyncReadExt as _,
        net::TcpListener,
        task::JoinHandle,
        time::{sleep, timeout},
    };
    use tokio_stream::wrappers::TcpListenerStream;
    use tokio_util::codec::{Encoder as _, FramedRead, LinesCodec};
    use vector_lib::{
        config::LogNamespace,
        event::{BatchNotifier, BatchStatus, Event, LogEvent},
        lookup::owned_value_path,
    };
    use vrl::event_path;

    use super::*;
    use crate::{
        config::SinkContext,
        test_util::{
            CountReceiver,
            addr::next_addr,
            components::{SINK_TAGS, assert_sink_compliance, run_and_assert_sink_compliance},
            random_lines_with_stream, trace_init,
        },
        tls::{self, MaybeTlsSettings, TlsEnableableConfig},
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SyslogSinkConfig>();
    }

    #[test]
    fn flat_headers_render_per_event_and_fall_back_when_missing() {
        let config: SyslogSinkConfig = serde_yaml::from_str(
            r#"
            mode: udp
            address: 127.0.0.1:514
            facility: local0
            severity: "{{ .level }}"
            app_name: "{{ .app }}"
            proc_id: "{{ .pid }}"
            msg_id: "id-{{ .id }}"
            "#,
        )
        .unwrap();
        let mut serializer = config.build_serializer();
        let mut output = BytesMut::new();
        let mut log = LogEvent::from("first");
        log.insert(event_path!("level"), 3);
        log.insert(event_path!("app"), "my app");
        log.insert(event_path!("pid"), 123);
        log.insert(event_path!("id"), "abc");
        serializer.encode(Event::Log(log), &mut output).unwrap();
        let line = std::str::from_utf8(&output).unwrap();
        assert!(line.starts_with("<131>1 "), "{line}");
        assert!(line.ends_with(" my_app 123 id-abc - first"), "{line}");

        output.clear();
        serializer
            .encode(Event::Log(LogEvent::from("second")), &mut output)
            .unwrap();
        let line = std::str::from_utf8(&output).unwrap();
        assert!(line.starts_with("<134>1 "), "{line}");
        assert!(line.ends_with(" vector - - - second"), "{line}");
    }

    #[test]
    fn missing_header_fields_do_not_feed_back_into_internal_logs() {
        let headers = SyslogHeaderConfig {
            severity: Some(UnconfinedTemplate::try_from("{{ .severity }}").unwrap()),
            ..Default::default()
        };
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.reopen().unwrap())
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let log = LogEvent::from("internal log without a severity field");
        tracing::subscriber::with_default(subscriber, || {
            assert!(headers.render(&log).severity.is_none());
        });
        let output = std::fs::read_to_string(logs.path()).unwrap();
        assert!(output.is_empty(), "unexpected internal log: {output}");
    }

    #[test]
    fn rejects_nested_syslog_options() {
        for mode in ["tcp", "udp"] {
            let config = serde_json::json!({
                "mode": mode,
                "address": "127.0.0.1:514",
                "syslog": {"rfc": "rfc3164"}
            });
            let error = serde_json::from_value::<SyslogSinkConfig>(config).unwrap_err();
            assert!(error.to_string().contains("syslog"), "{error}");
        }
    }

    #[test]
    fn acknowledgements_require_an_object() {
        let mut config = SyslogSinkConfig::generate_config();
        config["acknowledgements"] = serde_json::json!({"enabled": true});
        serde_json::from_value::<SyslogSinkConfig>(config.clone()).expect("valid acknowledgements");
        config["acknowledgements"] = serde_json::json!(true);
        assert!(serde_json::from_value::<SyslogSinkConfig>(config).is_err());
    }

    #[test]
    fn tls_is_only_valid_for_tcp() {
        for mut config in [
            serde_json::json!({"mode": "udp", "address": "127.0.0.1:514"}),
            serde_json::json!({"mode": "unix_stream", "path": "/tmp/syslog.sock"}),
            serde_json::json!({"mode": "unix", "path": "/tmp/syslog.sock"}),
        ] {
            serde_json::from_value::<SyslogSinkConfig>(config.clone()).expect("valid transport");
            config["tls"] = serde_json::json!({"enabled": true});
            let error = serde_json::from_value::<SyslogSinkConfig>(config).unwrap_err();
            assert!(error.to_string().contains("tls"), "{error}");
        }

        let mut tcp = SyslogSinkConfig::generate_config();
        tcp["tls"] = serde_json::json!({"enabled": true});
        serde_json::from_value::<SyslogSinkConfig>(tcp).expect("TCP supports TLS");
    }

    #[test]
    fn input_accepts_optional_syslog_metadata() {
        let config: SyslogSinkConfig =
            serde_json::from_value(SyslogSinkConfig::generate_config()).unwrap();
        let input = config.input();
        let requirement = input.schema_requirement();
        let definition =
            schema::Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_metadata_field(
                    &owned_value_path!("syslog", "hostname"),
                    Kind::bytes().or_undefined(),
                    Some("host"),
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "appname"),
                    Kind::bytes().or_undefined(),
                    Some("service"),
                );

        assert_eq!(requirement.validate(&definition, true), Ok(()));
        let invalid = definition.with_metadata_field(
            &owned_value_path!("syslog", "hostname"),
            Kind::integer(),
            Some("host"),
        );
        assert!(requirement.validate(&invalid, true).is_err());
    }

    #[test]
    fn validate_rejects_invalid_addresses() {
        for mode in ["tcp", "udp"] {
            let config: SyslogSinkConfig = toml::from_str(&format!(
                r#"
                mode = "{mode}"
                address = "missing-port"
                "#,
            ))
            .expect("config should parse");

            assert!(
                config.validate().is_err(),
                "{mode} address without a port should fail validation"
            );
        }
    }

    #[tokio::test]
    async fn component_spec_compliance() {
        trace_init();

        let (_guard, addr) = next_addr();
        let _receiver = CountReceiver::receive_lines(addr);

        let mut config: SyslogSinkConfig =
            serde_json::from_value(SyslogSinkConfig::generate_config())
                .expect("config should be valid");
        // Point to our local test listener instead of the default address.
        config.mode = Mode::Tcp(TcpMode {
            config: TcpSinkConfig::from_address(addr.to_string()),
            framing: SyslogFramingConfig::default(),
        });

        let context = SinkContext::default();
        let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

        let event = Event::Log(LogEvent::from("spec compliance"));
        run_and_assert_sink_compliance(sink, stream::once(ready(event)), &SINK_TAGS).await;
    }

    #[tokio::test]
    async fn tcp_syslog_rfc5424() {
        trace_init();

        let (_guard, addr) = next_addr();
        let mut receiver = CountReceiver::receive_lines(addr);

        let config = SyslogSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address(addr.to_string()),
                framing: SyslogFramingConfig::default(),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let mut event = Event::Log(LogEvent::from("test syslog message"));
        event.as_mut_log().insert(event_path!("host"), "test-host");

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        receiver.connected().await;
        let output = receiver.await;
        assert!(!output.is_empty(), "No messages received");
        let line = &output[0];
        // RFC 5424: <PRI>VERSION TIMESTAMP HOSTNAME APP-NAME ...
        // The version is always "1", so after the closing ">" we expect "1 ".
        assert!(line.starts_with('<'), "Expected syslog format, got: {line}");
        assert!(
            line.contains(">1 "),
            "Expected RFC 5424 version marker, got: {line}"
        );
        assert!(
            line.contains("test-host"),
            "Host not found in output: {line}"
        );
        assert!(
            line.contains("test syslog message"),
            "Message not found in output: {line}"
        );
    }

    #[tokio::test]
    async fn tcp_syslog_rfc3164() {
        trace_init();

        let (_guard, addr) = next_addr();
        let mut receiver = CountReceiver::receive_lines(addr);

        let config: SyslogSinkConfig = toml::from_str(&format!(
            r#"
            mode = "tcp"
            address = "{addr}"
            rfc = "rfc3164"
            "#,
        ))
        .expect("config should parse");

        let mut event = Event::Log(LogEvent::from("rfc3164 test message"));
        event.as_mut_log().insert(event_path!("host"), "myhost");

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        receiver.connected().await;
        let output = receiver.await;
        assert!(!output.is_empty(), "No messages received");
        let line = &output[0];
        // RFC 3164: <PRI>TIMESTAMP HOSTNAME TAG: MSG
        // Should NOT contain ">1 " (that's RFC 5424's version field).
        assert!(line.starts_with('<'), "Expected syslog format, got: {line}");
        assert!(
            !line.contains(">1 "),
            "RFC 3164 should not have version field, got: {line}"
        );
        assert!(line.contains("myhost"), "Host not found in output: {line}");
        assert!(
            line.contains("rfc3164 test message"),
            "Message not found in output: {line}"
        );
    }

    /// Verifies that literal values and templates reach the TCP receiver.
    #[tokio::test]
    async fn tcp_syslog_custom_fields() {
        trace_init();

        let (_guard, addr) = next_addr();
        let mut receiver = CountReceiver::receive_lines(addr);

        let config: SyslogSinkConfig = toml::from_str(&format!(
            r#"
            mode = "tcp"
            address = "{addr}"
            rfc = "rfc5424"
            app_name = "myservice"
            proc_id = "worker-{{{{ .pid }}}}"
            msg_id = "audit"
            facility = "{{{{ .syslog_facility }}}}"
            severity = "{{{{ .syslog_severity }}}}"
            "#,
        ))
        .expect("config should parse");

        let mut event = Event::Log(LogEvent::from("custom fields test"));
        event.as_mut_log().insert(event_path!("pid"), 42);
        event
            .as_mut_log()
            .insert(event_path!("syslog_facility"), "local0");
        event
            .as_mut_log()
            .insert(event_path!("syslog_severity"), "error");

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        receiver.connected().await;
        let output = receiver.await;
        assert!(!output.is_empty(), "No messages received");
        let line = &output[0];
        assert!(
            line.starts_with("<131>"),
            "Custom facility and severity did not produce expected PRI: {line}"
        );
        assert!(
            line.contains(" myservice worker-42 audit - "),
            "Custom headers not found in output: {line}"
        );
        assert!(
            line.contains("custom fields test"),
            "Message not found in output: {line}"
        );
    }

    /// Sends multiple events over TCP and verifies that newline-delimited
    /// framing produces the correct number of distinct messages.
    #[tokio::test]
    async fn tcp_multiple_events() {
        trace_init();

        let (_guard, addr) = next_addr();
        let mut receiver = CountReceiver::receive_lines(addr);

        let config = SyslogSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address(addr.to_string()),
                framing: SyslogFramingConfig::default(),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let (lines, events) = random_lines_with_stream(10, 100, None);

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(events).await
        })
        .await
        .expect("Running sink failed");

        receiver.connected().await;
        let output = receiver.await;
        assert_eq!(
            lines.len(),
            output.len(),
            "Expected {} messages but got {}",
            lines.len(),
            output.len()
        );
        for (source, received) in lines.iter().zip(output.iter()) {
            assert!(
                received.starts_with('<'),
                "Expected syslog format, got: {received}"
            );
            assert!(
                received.contains(source),
                "Source line not found in output.\nExpected to contain: {source}\nGot: {received}"
            );
        }
    }

    #[test]
    fn octet_counting_appends_independent_frames() {
        let framing = SyslogFramingConfig {
            method: SyslogFramingMethod::OctetCounting,
        };
        let serializer = vector_lib::codecs::SyslogSerializerConfig::default().build();
        let mut encoder = Encoder::<Framer>::new(framing.build(), serializer.into());
        let mut output = BytesMut::new();
        let messages = ["first", "line one\n第二行", "last"];
        for message in messages {
            encoder
                .encode_into(Event::Log(LogEvent::from(message)), &mut output)
                .unwrap();
        }

        let frames = decode_octet_counted_frames(&output);
        assert_eq!(frames.len(), messages.len());
        for (frame, message) in frames.iter().zip(messages) {
            assert!(frame.starts_with("<14>1 "), "{frame:?}");
            assert!(frame.ends_with(message), "{frame:?}");
        }
    }

    #[tokio::test]
    async fn tcp_syslog_octet_counting() {
        trace_init();

        let (_guard, addr) = next_addr();
        let receiver = spawn_tcp_receiver(addr).await;

        let config: SyslogSinkConfig = toml::from_str(&format!(
            r#"
            mode = "tcp"
            address = "{addr}"
            framing.method = "octet_counting"
            rfc = "rfc5424"
            "#,
        ))
        .expect("config should parse");

        // A multibyte character distinguishes a byte count from a character count.
        let message = "line one\n第二行";
        let event = Event::Log(LogEvent::from(message));

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        let output = receiver.await.expect("receiver task should complete");
        let frames = decode_octet_counted_frames(&output);
        assert_eq!(frames.len(), 1, "Expected one octet-counted frame");
        assert!(
            frames[0].ends_with(message),
            "Multiline message was not preserved in one frame: {:?}",
            frames[0]
        );
        assert!(
            !output.ends_with(b"\n"),
            "Octet-counting should not add newline framing: {:?}",
            String::from_utf8_lossy(&output)
        );
    }

    fn tls_client_config(
        addr: SocketAddr,
        server_name: &str,
        ca_file: Option<&str>,
    ) -> SyslogSinkConfig {
        serde_json::from_value(serde_json::json!({
            "mode": "tcp",
            "address": addr.to_string(),
            "tls": {
                "enabled": true,
                "server_name": server_name,
                "ca_file": ca_file
            },
            "framing": {"method": "octet_counting"}
        }))
        .expect("TLS config should parse")
    }

    #[tokio::test]
    async fn tls_healthcheck_rejects_wrong_name_and_untrusted_ca() {
        let (_guard, addr) = next_addr();
        let config = TlsEnableableConfig::test_config();
        let server = MaybeTlsSettings::from_config(Some(&config), true).unwrap();
        let mut listener = server.bind(&addr).await.expect("TLS receiver should bind");

        // Change one trust condition at a time. Use the one-shot healthcheck
        // because a running sink retries failed connections.
        for (name, ca) in [
            ("wrong.invalid", Some(tls::TEST_PEM_INTERMEDIATE_CA_PATH)),
            ("localhost", None),
        ] {
            let config = tls_client_config(addr, name, ca);
            let (_sink, healthcheck) = SinkConfig::build(&config, SinkContext::default())
                .await
                .unwrap();
            let accept = async {
                let mut peer = listener.accept().await.unwrap();
                peer.handshake().await
            };
            let handshake = async { tokio::join!(healthcheck, accept) };
            let (client, peer) = timeout(Duration::from_secs(10), handshake)
                .await
                .expect("TLS handshake timed out");
            let error = client.expect_err("unverified peer passed healthcheck");
            let cause = error.source().expect("missing TCP error source");
            assert!(
                matches!(
                    cause.downcast_ref::<tls::TlsError>(),
                    Some(tls::TlsError::Handshake { .. })
                ),
                "expected a TLS handshake error for {name}, got {error}"
            );
            assert!(peer.is_err(), "unexpected handshake success for {name}");
        }
    }

    #[tokio::test]
    async fn tcp_tls_syslog_octet_counting_rfc5425() {
        trace_init();

        let (_guard, addr) = next_addr();
        let receiver = spawn_tls_tcp_receiver(addr).await;

        let ca = Some(tls::TEST_PEM_INTERMEDIATE_CA_PATH);
        let config = tls_client_config(addr, "localhost", ca);
        let event = Event::Log(LogEvent::from("tls syslog test"));

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            let input = stream::once(ready(event.into()));
            timeout(Duration::from_secs(10), sink.run(input))
                .await
                .expect("TLS send timed out")
        })
        .await
        .expect("Running sink failed");

        let output = receiver.await.expect("receiver task should complete");
        let frames = decode_octet_counted_frames(&output);
        assert_eq!(frames.len(), 1, "Expected one RFC5425 frame");
        assert!(
            frames[0].contains(">1 "),
            "Expected RFC5424 message inside RFC5425 frame: {:?}",
            frames[0]
        );
        assert!(
            frames[0].contains("tls syslog test"),
            "Message not found in RFC5425 frame: {:?}",
            frames[0]
        );
    }

    #[tokio::test]
    async fn udp_syslog() {
        trace_init();

        let (_guard, addr) = next_addr();
        let receiver = std::net::UdpSocket::bind(addr).expect("Failed to bind UDP socket");
        // Fail instead of hanging the runtime if the datagram never arrives.
        receiver
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("Failed to set read timeout");

        let config = SyslogSinkConfig {
            mode: Mode::Udp(UdpMode {
                config: UdpSinkConfig::from_address(addr.to_string()),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let context = SinkContext::default();
        assert_sink_compliance(&SINK_TAGS, async move {
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            let event = Event::Log(LogEvent::from("udp syslog test"));
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        let mut buf = [0; 1024];
        let size = receiver
            .recv_from(&mut buf)
            .expect("Did not receive message")
            .0;

        let packet = String::from_utf8(buf[..size].to_vec()).expect("Invalid data received");
        assert!(
            packet.starts_with('<'),
            "Expected syslog format, got: {packet}"
        );
        assert!(
            packet.contains(">1 "),
            "Expected RFC 5424 version marker, got: {packet}"
        );
        assert!(
            packet.contains("udp syslog test"),
            "Message not found in output: {packet}"
        );
        assert!(
            !packet.ends_with('\n'),
            "UDP syslog packets should contain exactly one syslog message without stream framing: {packet:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_syslog() {
        trace_init();

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("syslog.sock");
        let mut receiver = CountReceiver::receive_lines_unix(out_path.clone());

        let config = SyslogSinkConfig {
            mode: Mode::UnixStream(UnixMode {
                config: UnixSinkConfig::new(out_path),
                framing: SyslogFramingConfig::default(),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let event = Event::Log(LogEvent::from("unix syslog test"));

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        receiver.connected().await;
        let output = receiver.await;
        assert!(!output.is_empty(), "No messages received");
        let line = &output[0];
        assert!(line.starts_with('<'), "Expected syslog format, got: {line}");
        assert!(
            line.contains(">1 "),
            "Expected RFC 5424 version marker, got: {line}"
        );
        assert!(
            line.contains("unix syslog test"),
            "Message not found in output: {line}"
        );
    }

    /// Verifies that batch finalizers are marked `Delivered` after a successful
    /// TCP send so downstream acknowledgement chains complete correctly.
    #[tokio::test]
    async fn tcp_finalizers_delivered_on_success() {
        trace_init();

        let (_guard, addr) = next_addr();
        let _receiver = CountReceiver::receive_lines(addr);

        let config = SyslogSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address(addr.to_string()),
                framing: SyslogFramingConfig::default(),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from("ack-tcp-test").with_batch_notifier(&batch));
        drop(batch);

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        assert_eq!(
            receiver.try_recv(),
            Ok(BatchStatus::Delivered),
            "TCP sink should mark batch finalizer Delivered"
        );
    }

    /// Verifies that batch finalizers are marked `Delivered` after a successful
    /// UDP send. This guards the connectionless datagram path in
    /// `src/sinks/util/datagram.rs::send_and_emit`.
    #[tokio::test]
    async fn udp_finalizers_delivered_on_success() {
        trace_init();

        let (_guard, addr) = next_addr();
        let receiver = std::net::UdpSocket::bind(addr).expect("Failed to bind UDP socket");
        // Fail instead of hanging the runtime if the datagram never arrives.
        receiver
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("Failed to set read timeout");

        let config = SyslogSinkConfig {
            mode: Mode::Udp(UdpMode {
                config: UdpSinkConfig::from_address(addr.to_string()),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let (batch, mut ack_receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from("ack-udp-test").with_batch_notifier(&batch));
        drop(batch);

        let context = SinkContext::default();
        assert_sink_compliance(&SINK_TAGS, async move {
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        // Drain the datagram so the receiver socket is properly cleaned up.
        let mut buf = [0; 1024];
        receiver
            .recv_from(&mut buf)
            .expect("Did not receive message");

        assert_eq!(
            ack_receiver.try_recv(),
            Ok(BatchStatus::Delivered),
            "UDP sink should mark batch finalizer Delivered"
        );
    }

    /// Forces a hard TCP disconnect mid-stream and verifies the sink reconnects
    /// to a freshly-bound listener and continues delivering events. Mirrors
    /// `src/sinks/socket.rs::tests::reconnect`.
    #[tokio::test]
    async fn tcp_reconnect_after_server_close() {
        trace_init();

        let (_guard, addr) = next_addr();
        let config = SyslogSinkConfig {
            mode: Mode::Tcp(TcpMode {
                // Keep events in flight when the first peer disconnects.
                config: TcpSinkConfig::new(addr.to_string(), None, None, Some(16 * 1024)),
                framing: SyslogFramingConfig::default(),
            }),
            headers: SyslogHeaderConfig::default(),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let context = SinkContext::default();
        let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

        let (lines, events) = random_lines_with_stream(1000, 10_000, None);
        let sink_handle = tokio::spawn(run_and_assert_sink_compliance(sink, events, &SINK_TAGS));

        // First listener: drain a handful of events then drop the connection.
        TcpListenerStream::new(TcpListener::bind(addr).await.unwrap())
            .next()
            .await
            .unwrap()
            .map(|socket| FramedRead::new(socket, LinesCodec::new()))
            .unwrap()
            .map(|x| x.unwrap())
            .take(20)
            .collect::<Vec<_>>()
            .await;

        if cfg!(windows) {
            sleep(Duration::from_secs(1)).await;
        }

        let mut receiver = CountReceiver::receive_lines(addr);
        timeout(Duration::from_secs(5), receiver.connected())
            .await
            .expect("syslog sink did not reconnect after the TCP peer closed");

        sink_handle.await.unwrap();
        let second_peer_lines = receiver.await;
        let last = lines.last().unwrap();
        assert!(
            second_peer_lines
                .iter()
                .any(|line| line.ends_with(last.as_str())),
            "the second peer did not receive the final message"
        );
    }

    async fn spawn_tcp_receiver(addr: SocketAddr) -> JoinHandle<Vec<u8>> {
        let listener = TcpListener::bind(addr)
            .await
            .expect("TCP receiver should bind");

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("TCP should accept");
            let mut output = Vec::new();
            timeout(Duration::from_secs(5), socket.read_to_end(&mut output))
                .await
                .expect("TCP read should complete")
                .expect("TCP read should succeed");
            output
        })
    }

    async fn spawn_tls_tcp_receiver(addr: SocketAddr) -> JoinHandle<Vec<u8>> {
        let config = Some(TlsEnableableConfig::test_config());
        let tls = MaybeTlsSettings::from_config(config.as_ref(), true)
            .expect("TLS settings should build");
        let mut listener = tls.bind(&addr).await.expect("TLS receiver should bind");

        tokio::spawn(async move {
            let mut socket = listener.accept().await.expect("TLS should accept");
            let mut output = Vec::new();
            timeout(Duration::from_secs(5), socket.read_to_end(&mut output))
                .await
                .expect("TLS read should complete")
                .expect("TLS read should succeed");
            output
        })
    }

    fn decode_octet_counted_frames(output: &[u8]) -> Vec<String> {
        let mut frames = Vec::new();
        let mut cursor = 0;

        while cursor < output.len() {
            let length_start = cursor;
            while cursor < output.len() && output[cursor].is_ascii_digit() {
                cursor += 1;
            }

            assert!(
                cursor > length_start,
                "Octet-counted frame must start with a non-empty length: {:?}",
                String::from_utf8_lossy(output)
            );
            assert!(
                cursor < output.len() && output[cursor] == b' ',
                "Octet-counted frame length must be followed by a space: {:?}",
                String::from_utf8_lossy(output)
            );

            let length = std::str::from_utf8(&output[length_start..cursor])
                .expect("Length should be UTF-8")
                .parse::<usize>()
                .expect("Length should be numeric");
            cursor += 1;

            let frame_end = cursor + length;
            assert!(
                frame_end <= output.len(),
                "Octet-counted frame length exceeds available bytes"
            );
            frames.push(
                String::from_utf8(output[cursor..frame_end].to_vec())
                    .expect("Syslog frame should be UTF-8"),
            );
            cursor = frame_end;
        }

        frames
    }
}
