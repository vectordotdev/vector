use std::{io, net::SocketAddr, num::NonZeroU64, path::PathBuf, time::Duration};
use vector_lib::internal_event::{emit, register};

use bytes::Bytes;
use chrono::Utc;
use listenfd::ListenFd;
use smallvec::SmallVec;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::{
        OctetCountingDecoder, SyslogDeserializerConfig,
        decoding::{Deserializer, Framer, format::Deserializer as FormatDeserializer},
        internal_events::{DecoderDeserializeError, DecoderFrameTooLongError},
    },
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    internal_event::{
        ByteSize, BytesReceived, ComponentEventsDropped, InternalEventHandle as _, Protocol,
        UNINTENTIONAL,
    },
    ipallowlist::IpAllowlistConfig,
    lookup::{OwnedValuePath, lookup_v2::OptionalValuePath, path},
};
use vrl::{event_path, value::Value};

#[cfg(unix)]
use crate::sources::util::{
    build_unix_datagram_source_with_message_decoder, build_unix_stream_source,
};
use crate::{
    SourceSender,
    codecs::Decoder,
    config::{
        DataType, GenerateConfig, Resource, SourceConfig, SourceContext, SourceOutput, UnixOnly,
        log_schema,
    },
    event::Event,
    internal_events::{
        SocketBindError, SocketEventsReceived, SocketMode, SocketOversizedDatagram,
        SocketReceiveError, StreamClosedError,
    },
    net,
    shutdown::ShutdownSignal,
    sources::util::net::{
        SocketListenAddr, TcpNullAcker, TcpSource, UdpBatchReceiver, try_bind_udp_socket,
    },
    tcp::TcpKeepaliveConfig,
    tls::{MaybeTlsSettings, TlsSourceConfig},
};

/// Configuration for the `syslog` source.
#[configurable_component(source("syslog", "Collect logs sent via Syslog."))]
#[derive(Clone, Debug)]
pub struct SyslogConfig {
    #[serde(flatten)]
    mode: Mode,

    /// The maximum length of an incoming message, in bytes.
    ///
    /// Messages larger than this limit are dropped. TCP, Unix stream, and Unix datagram
    /// default to 100 KiB. UDP uses the same default for its receive buffer and applies a
    /// message limit only when this option is set.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    max_length: Option<usize>,

    /// Overrides the name of the log field used to add the peer host to each event.
    ///
    /// If using TCP or UDP, the value is the peer host's address, including the port. For example, `1.2.3.4:9000`. If using
    /// UDS, the value is the socket path itself.
    ///
    /// By default, the [global `log_schema.host_key` option][global_host_key] is used.
    ///
    /// [global_host_key]: https://vector.dev/docs/reference/configuration/global-options/#log_schema.host_key
    host_key: Option<OptionalValuePath>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub log_namespace: Option<bool>,
}

/// Listener mode for the `syslog` source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The type of socket to use."))]
#[allow(clippy::large_enum_variant)]
pub enum Mode {
    /// Listen on TCP.
    Tcp {
        address: SocketListenAddr,

        keepalive: Option<TcpKeepaliveConfig>,

        permit_origin: Option<IpAllowlistConfig>,

        tls: Option<TlsSourceConfig>,

        /// The size of the receive buffer used for each connection.
        ///
        /// This should not typically needed to be changed.
        #[configurable(metadata(docs::type_unit = "bytes"))]
        receive_buffer_bytes: Option<usize>,

        /// The maximum number of TCP connections that are allowed at any given time.
        connection_limit: Option<u32>,

        /// The timeout, in seconds, before a TLS handshake is aborted if it has not completed.
        ///
        /// This bounds how long a connection can hold its slot against `connection_limit`
        /// before the TLS handshake finishes, protecting against clients that open a
        /// connection but never complete (or never start) a handshake.
        #[configurable(metadata(docs::type_unit = "seconds"))]
        tls_handshake_timeout_secs: Option<NonZeroU64>,
    },

    /// Listen on UDP.
    Udp {
        address: SocketListenAddr,

        /// The size of the receive buffer used for the listening socket.
        ///
        /// This should not typically needed to be changed.
        #[configurable(metadata(docs::type_unit = "bytes"))]
        receive_buffer_bytes: Option<usize>,
    },

    /// Listen on a Unix domain stream socket.
    ///
    /// For Unix datagram sockets, use `unix_datagram` mode.
    Unix(UnixOnly<UnixConfig>),

    /// Listen on a Unix domain datagram socket.
    #[serde(alias = "unix_dgram")]
    UnixDatagram(UnixOnly<UnixDatagramConfig>),
}

/// Unix domain socket configuration for the `syslog` source.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct UnixConfig {
    /// The Unix socket path.
    ///
    /// This should be an absolute path.
    #[configurable(metadata(docs::examples = "/path/to/socket"))]
    path: PathBuf,

    /// Unix file mode bits to be applied to the unix socket file as its designated file permissions.
    ///
    /// The file mode value can be specified in any numeric format supported by your configuration
    /// language, but it is most intuitive to use an octal number.
    socket_file_mode: Option<u32>,
}

/// Unix domain datagram socket configuration for the `syslog` source.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct UnixDatagramConfig {
    /// The Unix socket path.
    ///
    /// This should be an absolute path.
    #[configurable(metadata(docs::examples = "/path/to/socket"))]
    path: PathBuf,

    /// Unix file mode bits to be applied to the socket file.
    socket_file_mode: Option<u32>,

    /// The size of the receive buffer used for the listening socket.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    receive_buffer_bytes: Option<usize>,

    /// Maximum memory used for payload buffers in one `recvmmsg` batch.
    ///
    /// The event count remains capped at 256. If omitted, payload buffers
    /// are capped at 16 MiB per source.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    max_batch_bytes: Option<usize>,
}

impl SyslogConfig {
    #[cfg(test)]
    #[must_use]
    pub const fn from_mode(mode: Mode) -> Self {
        Self {
            mode,
            host_key: None,
            max_length: None,
            log_namespace: None,
        }
    }
}

impl Default for SyslogConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Tcp {
                address: SocketListenAddr::SocketAddr("0.0.0.0:514".parse().unwrap()),
                keepalive: None,
                permit_origin: None,
                tls: None,
                receive_buffer_bytes: None,
                connection_limit: None,
                tls_handshake_timeout_secs: None,
            },
            host_key: None,
            max_length: None,
            log_namespace: None,
        }
    }
}

impl GenerateConfig for SyslogConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(SyslogConfig::default()).unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "syslog")]
impl SourceConfig for SyslogConfig {
    #[allow(clippy::too_many_lines)]
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        let stream_max_length = self
            .max_length
            .unwrap_or_else(crate::serde::default_max_length);
        let host_key = self
            .host_key
            .clone()
            .and_then(|k| k.path)
            .or(log_schema().host_key().cloned());

        match self.mode.clone() {
            Mode::Tcp {
                address,
                keepalive,
                permit_origin,
                tls,
                receive_buffer_bytes,
                connection_limit,
                tls_handshake_timeout_secs,
            } => {
                let source = SyslogTcpSource {
                    max_length: stream_max_length,
                    host_key,
                    log_namespace,
                };
                let shutdown_secs = Duration::from_secs(30);
                let tls_config = tls.as_ref().map(|tls| tls.tls_config.clone());
                let tls_client_metadata_key = tls
                    .as_ref()
                    .and_then(|tls| tls.client_metadata_key.clone())
                    .and_then(|k| k.path);
                let tls = MaybeTlsSettings::from_config(tls_config.as_ref(), true)?;
                source.run(
                    address,
                    keepalive,
                    shutdown_secs,
                    tls,
                    None, // tls_reloader: not wired for this source
                    tls_client_metadata_key,
                    receive_buffer_bytes,
                    None,
                    tls_handshake_timeout_secs,
                    cx,
                    false.into(),
                    connection_limit,
                    permit_origin.map(Into::into),
                    SyslogConfig::NAME,
                    log_namespace,
                )
            }
            Mode::Udp {
                address,
                receive_buffer_bytes,
            } => Ok(udp(
                address,
                self.max_length,
                host_key,
                receive_buffer_bytes,
                cx.shutdown,
                log_namespace,
                cx.out,
            )),
            Mode::Unix(config) => {
                let (max_length, host_key, log_namespace, shutdown, out) = (
                    stream_max_length,
                    host_key,
                    log_namespace,
                    cx.shutdown,
                    cx.out,
                );
                config.on_unix(
                    (max_length, host_key, log_namespace, shutdown, out),
                    #[cfg(unix)]
                    |config, (max_length, host_key, log_namespace, shutdown, out)| {
                        let decoder = syslog_stream_decoder(max_length, log_namespace);

                        build_unix_stream_source(
                            config.path,
                            config.socket_file_mode,
                            decoder,
                            move |events, host| {
                                handle_events(
                                    events,
                                    &host_key,
                                    host.map(Value::from),
                                    log_namespace,
                                );
                            },
                            shutdown,
                            out,
                        )
                    },
                )
            }
            Mode::UnixDatagram(config) => {
                let (max_length, host_key, log_namespace, shutdown, out) = (
                    stream_max_length,
                    host_key,
                    log_namespace,
                    cx.shutdown,
                    cx.out,
                );
                config.on_unix(
                    (max_length, host_key, log_namespace, shutdown, out),
                    #[cfg(unix)]
                    |config, (max_length, host_key, log_namespace, shutdown, out)| {
                        let decoder =
                            SyslogDeserializerConfig::from_source(SyslogConfig::NAME).build();

                        build_unix_datagram_source_with_message_decoder(
                            config.path,
                            config.socket_file_mode,
                            max_length,
                            config.receive_buffer_bytes,
                            config.max_batch_bytes,
                            decoder,
                            log_namespace,
                            true,
                            move |events, host| {
                                handle_events(
                                    events,
                                    &host_key,
                                    host.map(Value::from),
                                    log_namespace,
                                );
                            },
                            shutdown,
                            out,
                        )
                    },
                )
            }
        }
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let schema_definition = SyslogDeserializerConfig::from_source(SyslogConfig::NAME)
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata();

        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        match self.mode.clone() {
            Mode::Tcp { address, .. } => vec![address.as_tcp_resource()],
            Mode::Udp { address, .. } => vec![address.as_udp_resource()],
            Mode::Unix(_) | Mode::UnixDatagram(_) => vec![],
        }
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
struct SyslogTcpSource {
    max_length: usize,
    host_key: Option<OwnedValuePath>,
    log_namespace: LogNamespace,
}

fn syslog_stream_decoder(max_length: usize, log_namespace: LogNamespace) -> Decoder {
    Decoder::new(
        Framer::OctetCounting(OctetCountingDecoder::new_with_max_length(max_length)),
        Deserializer::Syslog(SyslogDeserializerConfig::from_source(SyslogConfig::NAME).build()),
    )
    .with_log_namespace(log_namespace)
}

impl TcpSource for SyslogTcpSource {
    type Error = vector_lib::codecs::decoding::Error;
    type Item = SmallVec<[Event; 1]>;
    type Decoder = Decoder;
    type Acker = TcpNullAcker;

    fn decoder(&self) -> Self::Decoder {
        syslog_stream_decoder(self.max_length, self.log_namespace)
    }

    fn handle_events(&self, events: &mut [Event], host: SocketAddr) {
        handle_events(
            events,
            &self.host_key,
            Some(Value::from(host.ip().to_string())),
            self.log_namespace,
        );
    }

    fn build_acker(&self, _: &[Self::Item]) -> Self::Acker {
        TcpNullAcker
    }
}

#[allow(clippy::too_many_lines)]
pub fn udp(
    addr: SocketListenAddr,
    max_length: Option<usize>,
    host_key: Option<OwnedValuePath>,
    receive_buffer_bytes: Option<usize>,
    mut shutdown: ShutdownSignal,
    log_namespace: LogNamespace,
    mut out: SourceSender,
) -> super::Source {
    Box::pin(async move {
        let listenfd = ListenFd::from_env();
        let socket = try_bind_udp_socket(addr, listenfd).await.map_err(|error| {
            emit(SocketBindError {
                mode: SocketMode::Udp,
                error: &error,
            });
            super::SourceError::from(error)
        })?;

        if let Some(receive_buffer_bytes) = receive_buffer_bytes
            && let Err(error) = net::set_receive_buffer_size(&socket, receive_buffer_bytes)
        {
            warn!(message = "Failed configuring receive buffer size on UDP socket.", %error);
        }

        let max_length = max_length.unwrap_or_else(crate::serde::default_max_length);
        let mut receiver = UdpBatchReceiver::from_socket(socket, max_length).map_err(|error| {
            emit(SocketReceiveError {
                mode: SocketMode::Udp,
                error: &error,
            });
            super::SourceError::from(error)
        })?;
        #[cfg(target_os = "linux")]
        if matches!(addr, SocketListenAddr::SocketAddr(_)) {
            receiver.enable_gro();
        }

        info!(
            message = "Listening.",
            addr = %addr,
            r#type = "udp"
        );

        let bytes_received = register(BytesReceived::from(Protocol::UDP));
        let parser = SyslogDeserializerConfig::from_source(SyslogConfig::NAME).build();

        loop {
            let batch = tokio::select! {
                batch_result = receiver.recv_batch() => match batch_result {
                    Ok(batch) => batch,
                    Err(error) => {
                        #[cfg(windows)]
                        if error.raw_os_error() == Some(10040) {
                            emit(SocketOversizedDatagram {
                                mode: SocketMode::Udp,
                            });
                        }
                        emit(SocketReceiveError {
                            mode: SocketMode::Udp,
                            error: &error,
                        });
                        continue;
                    }
                },
                _ = &mut shutdown => return Ok(()),
            };

            if batch.is_empty() {
                continue;
            }

            bytes_received.emit(ByteSize(batch.received_bytes()));
            let mut output = Vec::with_capacity(batch.len());
            for datagram in batch.iter() {
                if datagram.ancillary_truncated {
                    let error = io::Error::new(
                        io::ErrorKind::InvalidData,
                        "UDP ancillary data was truncated",
                    );
                    emit(SocketReceiveError {
                        mode: SocketMode::Udp,
                        error: &error,
                    });
                    continue;
                }
                if datagram.truncated {
                    emit(SocketOversizedDatagram {
                        mode: SocketMode::Udp,
                    });
                    emit(DecoderFrameTooLongError {
                        length: datagram.payload.len(),
                        max_length,
                    });
                    emit(ComponentEventsDropped::<UNINTENTIONAL> {
                        count: 1,
                        reason: "UDP datagram exceeded max_length.",
                    });
                    continue;
                }

                match parser.parse(Bytes::copy_from_slice(datagram.payload), log_namespace) {
                    Ok(mut events) => {
                        let count = events.len();
                        emit(SocketEventsReceived {
                            mode: SocketMode::Udp,
                            byte_size: events.estimated_json_encoded_size_of(),
                            count,
                        });
                        let received_from = Value::from(datagram.address.ip().to_string());
                        handle_events(&mut events, &host_key, Some(received_from), log_namespace);
                        output.extend(events);
                    }
                    Err(error) => {
                        // Parsing datagrams directly bypasses the decoder's error instrumentation.
                        emit(DecoderDeserializeError { error: &error });
                        emit(SocketReceiveError {
                            mode: SocketMode::Udp,
                            error: &error,
                        });
                    }
                }
            }

            drop(batch);
            if output.is_empty() {
                continue;
            }

            let count = output.len();
            // Drain decoded events during graceful shutdown. The topology enforces the deadline.
            if let Err(error) = out.send_batch(output).await {
                emit(StreamClosedError { count });
                return Err(error.into());
            }
        }
    })
}

#[allow(
    clippy::ref_option,
    reason = "Keep batch notifier and optional metadata signatures consistent with the existing finalization callbacks. https://github.com/vectordotdev/vector/issues/23659"
)]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Changing this source helper signature is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
fn handle_events(
    events: &mut [Event],
    host_key: &Option<OwnedValuePath>,
    default_host: Option<Value>,
    log_namespace: LogNamespace,
) {
    for event in events {
        enrich_syslog_event(event, host_key, default_host.clone(), log_namespace);
    }
}

#[allow(
    clippy::ref_option,
    reason = "Keep batch notifier and optional metadata signatures consistent with the existing finalization callbacks. https://github.com/vectordotdev/vector/issues/23659"
)]
fn enrich_syslog_event(
    event: &mut Event,
    host_key: &Option<OwnedValuePath>,
    default_host: Option<Value>,
    log_namespace: LogNamespace,
) {
    let log = event.as_mut_log();

    if let Some(default_host) = &default_host {
        log_namespace.insert_source_metadata(
            SyslogConfig::NAME,
            log,
            Some(LegacyKey::Overwrite(path!("source_ip"))),
            path!("source_ip"),
            default_host.clone(),
        );
    }

    let parsed_hostname = log_namespace
        .get_source_metadata(
            SyslogConfig::NAME,
            log,
            path!("hostname"),
            path!("hostname"),
        )
        .map(|hostname| Value::from(hostname.coerce_to_bytes()));

    if let Some(parsed_host) = parsed_hostname.or(default_host) {
        let legacy_host_key = host_key.as_ref().map(LegacyKey::Overwrite);

        log_namespace.insert_source_metadata(
            SyslogConfig::NAME,
            log,
            legacy_host_key,
            path!("host"),
            parsed_host,
        );
    }

    log_namespace.insert_standard_vector_source_metadata(log, SyslogConfig::NAME, Utc::now());

    if log_namespace == LogNamespace::Legacy {
        let timestamp = log
            .get(event_path!("timestamp"))
            .and_then(|timestamp| timestamp.as_timestamp().copied())
            .unwrap_or_else(Utc::now);
        log.maybe_insert(log_schema().timestamp_key_target_path(), timestamp);
    }

    trace!(
        message = "Processing one event.",
        event = ?event
    );
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, fmt, str::FromStr};

    use bytes::Bytes;
    use chrono::prelude::*;
    use futures::StreamExt;
    use indoc::indoc;
    use rand::{RngExt, rng};
    use serde::Deserialize;
    use tokio::time::{Duration, Instant, sleep};
    use tokio_util::codec::BytesCodec;
    use vector_lib::{
        assert_event_data_eq,
        codecs::decoding::format::Deserializer,
        config::ComponentKey,
        lookup::{OwnedTargetPath, PathPrefix, event_path, owned_value_path},
        schema::Definition,
    };
    use vrl::value::{Kind, ObjectMap, Value, kind::Collection};

    use super::*;
    use crate::{
        config::log_schema,
        event::{Event, LogEvent},
        test_util::{
            CountReceiver,
            addr::next_addr,
            components::{SOCKET_PUSH_SOURCE_TAGS, assert_source_compliance},
            random_maps, random_string, send_encodable, send_lines, wait_for_tcp,
        },
    };

    fn event_from_bytes(
        host_key: &str,
        default_host: Option<Value>,
        bytes: Bytes,
        log_namespace: LogNamespace,
    ) -> Option<Event> {
        let parser = SyslogDeserializerConfig::from_source(SyslogConfig::NAME).build();
        let mut events = parser.parse(bytes, log_namespace).ok()?;
        handle_events(
            &mut events,
            &Some(owned_value_path!(host_key)),
            default_host,
            log_namespace,
        );
        Some(events.remove(0))
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SyslogConfig>();
    }

    #[test]
    fn unix_mode_deserializes_on_all_platforms() {
        let config: SyslogConfig = serde_yaml::from_str(indoc::indoc! {r"
            mode: unix
            path: /tmp/vector-syslog.sock
        "})
        .unwrap();

        assert!(matches!(config.mode, Mode::Unix(_)));
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = SyslogConfig {
            log_namespace: Some(true),
            ..Default::default()
        };

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_meaning(OwnedTargetPath::event_root(), "message")
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "timestamp"),
                    Kind::timestamp(),
                    Some("timestamp"),
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "hostname"),
                    Kind::bytes().or_undefined(),
                    Some("host"),
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "source_ip"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "severity"),
                    Kind::bytes().or_undefined(),
                    Some("severity"),
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "facility"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "version"),
                    Kind::integer().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "appname"),
                    Kind::bytes().or_undefined(),
                    Some("service"),
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "msgid"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "procid"),
                    Kind::integer().or_bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "structured_data"),
                    Kind::object(Collection::from_unknown(Kind::object(
                        Collection::from_unknown(Kind::bytes()),
                    ))),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("syslog", "tls_client_metadata"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                    None,
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = SyslogConfig::default();

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(
            &owned_value_path!("message"),
            Kind::bytes(),
            Some("message"),
        )
        .with_event_field(
            &owned_value_path!("timestamp"),
            Kind::timestamp(),
            Some("timestamp"),
        )
        .with_event_field(
            &owned_value_path!("hostname"),
            Kind::bytes().or_undefined(),
            Some("host"),
        )
        .with_event_field(
            &owned_value_path!("source_ip"),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!("severity"),
            Kind::bytes().or_undefined(),
            Some("severity"),
        )
        .with_event_field(
            &owned_value_path!("facility"),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!("version"),
            Kind::integer().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!("appname"),
            Kind::bytes().or_undefined(),
            Some("service"),
        )
        .with_event_field(
            &owned_value_path!("msgid"),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!("procid"),
            Kind::integer().or_bytes().or_undefined(),
            None,
        )
        .unknown_fields(Kind::object(Collection::from_unknown(Kind::bytes())))
        .with_standard_vector_source_metadata();

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn config_tcp() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: tcp
            address: "127.0.0.1:1235"
            "#,
        })
        .unwrap();
        assert!(matches!(config.mode, Mode::Tcp { .. }));
    }

    #[test]
    fn config_tcp_with_receive_buffer_size() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: tcp
            address: "127.0.0.1:1235"
            receive_buffer_bytes: 256
            "#,
        })
        .unwrap();

        let Mode::Tcp {
            receive_buffer_bytes,
            ..
        } = config.mode
        else {
            panic!("expected Mode::Tcp")
        };

        assert_eq!(receive_buffer_bytes, Some(256));
    }

    #[test]
    fn config_tcp_keepalive_empty() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: tcp
            address: "127.0.0.1:1235"
            "#,
        })
        .unwrap();

        let Mode::Tcp { keepalive, .. } = config.mode else {
            panic!("expected Mode::Tcp")
        };

        assert_eq!(keepalive, None);
    }

    #[test]
    fn config_tcp_keepalive_full() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: tcp
            address: "127.0.0.1:1235"
            keepalive:
              time_secs: 7200
            "#,
        })
        .unwrap();

        let Mode::Tcp { keepalive, .. } = config.mode else {
            panic!("expected Mode::Tcp")
        };

        let keepalive = keepalive.expect("keepalive config not set");

        assert_eq!(keepalive.time_secs, Some(7200));
    }

    #[test]
    fn config_udp() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: udp
            address: "127.0.0.1:1235"
            max_length: 32187
            "#,
        })
        .unwrap();
        assert!(matches!(config.mode, Mode::Udp { .. }));
        assert_eq!(config.max_length, Some(32187));
    }

    #[test]
    fn config_udp_with_receive_buffer_size() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: udp
            address: "127.0.0.1:1235"
            max_length: 32187
            receive_buffer_bytes: 256
            "#,
        })
        .unwrap();

        let Mode::Udp {
            receive_buffer_bytes,
            ..
        } = config.mode
        else {
            panic!("expected Mode::Udp")
        };

        assert_eq!(receive_buffer_bytes, Some(256));
    }

    #[cfg(unix)]
    #[test]
    fn config_unix() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: unix
            path: "127.0.0.1:1235"
            "#,
        })
        .unwrap();
        assert!(matches!(config.mode, Mode::Unix(_)));
    }

    #[cfg(unix)]
    #[test]
    fn config_unix_permissions() {
        let config: SyslogConfig = serde_yaml::from_str(indoc! {
            r#"
            mode: unix
            path: "127.0.0.1:1235"
            socket_file_mode: 511
            "#,
        })
        .unwrap();
        let socket_file_mode = match config.mode {
            Mode::Unix(config) => config.platform_independent().socket_file_mode,
            _ => panic!("expected Mode::Unix"),
        };

        assert_eq!(socket_file_mode, Some(0o777));
    }

    #[cfg(unix)]
    #[test]
    fn config_unix_datagram_and_alias() {
        for mode in ["unix_datagram", "unix_dgram"] {
            let config: SyslogConfig = serde_yaml::from_str(&format!(
                "mode: {mode}\npath: /tmp/vector-syslog.sock\nsocket_file_mode: 432\nreceive_buffer_bytes: 8388608\nmax_batch_bytes: 4194304\n"
            ))
            .unwrap();

            match config.mode {
                Mode::UnixDatagram(config) => {
                    let config = config.platform_independent();
                    assert_eq!(config.path, PathBuf::from("/tmp/vector-syslog.sock"));
                    assert_eq!(config.socket_file_mode, Some(0o660));
                    assert_eq!(config.receive_buffer_bytes, Some(8 * 1024 * 1024));
                    assert_eq!(config.max_batch_bytes, Some(4 * 1024 * 1024));
                }
                _ => panic!("expected Mode::UnixDatagram"),
            }
        }
    }

    #[test]
    fn syslog_ng_network_syslog_protocol() {
        // this should also match rsyslog omfwd with template=RSYSLOG_SyslogProtocol23Format
        let msg = "i am foobar";
        let raw = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {}{} {msg}",
            r#"[meta sequenceId="1" sysUpTime="37" language="EN"]"#,
            r#"[origin ip="192.168.0.1" software="test"]"#
        );

        let mut expected = Event::Log(LogEvent::from(msg));

        {
            let expected = expected.as_mut_log();
            expected.insert(
                (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                Utc.with_ymd_and_hms(2019, 2, 13, 19, 48, 34)
                    .single()
                    .expect("invalid timestamp"),
            );
            expected.insert(
                log_schema().source_type_key_target_path().unwrap(),
                "syslog",
            );
            expected.insert(event_path!("host"), "74794bfb6795");
            expected.insert(event_path!("hostname"), "74794bfb6795");

            expected.insert(event_path!("meta", "sequenceId"), "1");
            expected.insert(event_path!("meta", "sysUpTime"), "37");
            expected.insert(event_path!("meta", "language"), "EN");
            expected.insert(event_path!("origin", "software"), "test");
            expected.insert(event_path!("origin", "ip"), "192.168.0.1");

            expected.insert(event_path!("severity"), "notice");
            expected.insert(event_path!("facility"), "user");
            expected.insert(event_path!("version"), 1);
            expected.insert(event_path!("appname"), "root");
            expected.insert(event_path!("procid"), 8449);
            expected.insert(event_path!("source_ip"), "192.168.0.254");
        }

        assert_event_data_eq!(
            event_from_bytes(
                "host",
                Some(Value::from("192.168.0.254")),
                raw.into(),
                LogNamespace::Legacy
            )
            .unwrap(),
            expected
        );
    }

    #[test]
    fn vector_namespace_prefers_parsed_hostname_over_sender_ip() {
        let event = event_from_bytes(
            "host",
            Some(Value::from("192.0.2.1")),
            Bytes::from_static(b"<13>1 2026-11-10T00:00:00Z parsed-host app - - - message"),
            LogNamespace::Vector,
        )
        .unwrap();
        let metadata = event.as_log().metadata().value();

        assert_eq!(
            metadata.get(path!("syslog", "hostname")),
            Some(&Value::from("parsed-host"))
        );
        assert_eq!(
            metadata.get(path!("syslog", "host")),
            Some(&Value::from("parsed-host"))
        );
        assert_eq!(
            metadata.get(path!("syslog", "source_ip")),
            Some(&Value::from("192.0.2.1"))
        );
    }

    #[test]
    fn namespaced_stream_decoder_preserves_parsed_hostname() {
        let source = SyslogTcpSource {
            max_length: 1024,
            host_key: Some(owned_value_path!("host")),
            log_namespace: LogNamespace::Vector,
        };
        let (mut events, _) = source
            .decoder()
            .deserializer_parse(Bytes::from_static(
                b"<13>1 2026-11-10T00:00:00Z parsed-host app - - - message",
            ))
            .unwrap();

        source.handle_events(&mut events, "192.0.2.1:514".parse().unwrap());
        let metadata = events[0].as_log().metadata().value();

        assert_eq!(
            metadata.get(path!("syslog", "hostname")),
            Some(&Value::from("parsed-host"))
        );
        assert_eq!(
            metadata.get(path!("syslog", "host")),
            Some(&Value::from("parsed-host"))
        );
        assert_eq!(
            metadata.get(path!("syslog", "source_ip")),
            Some(&Value::from("192.0.2.1"))
        );
    }

    #[test]
    fn handles_incorrect_sd_element() {
        let msg = "qwerty";
        let raw = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} {msg}",
            r"[incorrect x]"
        );

        let mut expected = Event::Log(LogEvent::from(msg));
        {
            let expected = expected.as_mut_log();
            expected.insert(
                (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                Utc.with_ymd_and_hms(2019, 2, 13, 19, 48, 34)
                    .single()
                    .expect("invalid timestamp"),
            );
            expected.insert(
                (PathPrefix::Event, log_schema().host_key().unwrap()),
                "74794bfb6795",
            );
            expected.insert(event_path!("hostname"), "74794bfb6795");
            expected.insert(
                log_schema().source_type_key_target_path().unwrap(),
                "syslog",
            );
            expected.insert(event_path!("severity"), "notice");
            expected.insert(event_path!("facility"), "user");
            expected.insert(event_path!("version"), 1);
            expected.insert(event_path!("appname"), "root");
            expected.insert(event_path!("procid"), 8449);
            expected.insert(event_path!("source_ip"), "192.168.0.254");
        }

        let event = event_from_bytes(
            "host",
            Some(Value::from("192.168.0.254")),
            raw.into(),
            LogNamespace::Legacy,
        )
        .unwrap();
        assert_event_data_eq!(event, expected);

        let raw = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} {msg}",
            r"[incorrect x=]"
        );

        let event = event_from_bytes(
            "host",
            Some(Value::from("192.168.0.254")),
            raw.into(),
            LogNamespace::Legacy,
        )
        .unwrap();
        assert_event_data_eq!(event, expected);
    }

    #[test]
    fn handles_empty_sd_element() {
        #[allow(
            clippy::needless_pass_by_value,
            reason = "Changing this source helper signature is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
        )]
        fn there_is_map_called_empty(event: Event) -> bool {
            event
                .as_log()
                .get(event_path!("empty"))
                .expect("empty exists")
                .is_object()
        }

        let msg = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} qwerty",
            r"[empty]"
        );

        let event = event_from_bytes("host", None, msg.into(), LogNamespace::Legacy).unwrap();
        assert!(there_is_map_called_empty(event));

        let msg = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} qwerty",
            r#"[non_empty x="1"][empty]"#
        );

        let event = event_from_bytes("host", None, msg.into(), LogNamespace::Legacy).unwrap();
        assert!(there_is_map_called_empty(event));

        let msg = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} qwerty",
            r#"[empty][non_empty x="1"]"#
        );

        let event = event_from_bytes("host", None, msg.into(), LogNamespace::Legacy).unwrap();
        assert!(there_is_map_called_empty(event));

        let msg = format!(
            r"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - {} qwerty",
            r#"[empty not_really="testing the test"]"#
        );

        let event = event_from_bytes("host", None, msg.into(), LogNamespace::Legacy).unwrap();
        assert!(there_is_map_called_empty(event));
    }

    #[test]
    fn handles_weird_whitespace() {
        // this should also match rsyslog omfwd with template=RSYSLOG_SyslogProtocol23Format
        let raw = r#"
            <13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - [meta sequenceId="1"] i am foobar
            "#;
        let cleaned = r#"<13>1 2019-02-13T19:48:34+00:00 74794bfb6795 root 8449 - [meta sequenceId="1"] i am foobar"#;

        assert_event_data_eq!(
            event_from_bytes("host", None, raw.to_owned().into(), LogNamespace::Legacy).unwrap(),
            event_from_bytes(
                "host",
                None,
                cleaned.to_owned().into(),
                LogNamespace::Legacy
            )
            .unwrap()
        );
    }

    #[test]
    fn handles_dots_in_sdata() {
        let raw =
            r#"<190>Feb 13 21:31:56 74794bfb6795 liblogging-stdlog:  [origin foo.bar="baz"] hello"#;
        let event =
            event_from_bytes("host", None, raw.to_owned().into(), LogNamespace::Legacy).unwrap();
        assert_eq!(
            event.as_log().get(event_path!("origin", "foo.bar")),
            Some(&Value::from("baz"))
        );
    }

    #[test]
    fn syslog_ng_default_network() {
        let msg = "i am foobar";
        let raw = format!(r"<13>Feb 13 20:07:26 74794bfb6795 root[8539]: {msg}");
        let event = event_from_bytes(
            "host",
            Some(Value::from("192.168.0.254")),
            raw.into(),
            LogNamespace::Legacy,
        )
        .unwrap();

        let mut expected = Event::Log(LogEvent::from(msg));
        {
            let value = event.as_log().get(event_path!("timestamp")).unwrap();
            let year = value.as_timestamp().unwrap().naive_local().year();

            let expected = expected.as_mut_log();
            let expected_date: DateTime<Utc> = Local
                .with_ymd_and_hms(year, 2, 13, 20, 7, 26)
                .single()
                .expect("invalid timestamp")
                .into();

            expected.insert(
                (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                expected_date,
            );
            expected.insert(
                (PathPrefix::Event, log_schema().host_key().unwrap()),
                "74794bfb6795",
            );
            expected.insert(
                log_schema().source_type_key_target_path().unwrap(),
                "syslog",
            );
            expected.insert(event_path!("hostname"), "74794bfb6795");
            expected.insert(event_path!("severity"), "notice");
            expected.insert(event_path!("facility"), "user");
            expected.insert(event_path!("appname"), "root");
            expected.insert(event_path!("procid"), 8539);
            expected.insert(event_path!("source_ip"), "192.168.0.254");
        }

        assert_event_data_eq!(event, expected);
    }

    #[test]
    fn rsyslog_omfwd_tcp_default() {
        let msg = "start";
        let raw = format!(
            r#"<190>Feb 13 21:31:56 74794bfb6795 liblogging-stdlog:  [origin software="rsyslogd" swVersion="8.24.0" x-pid="8979" x-info="http://www.rsyslog.com"] {msg}"#
        );
        let event = event_from_bytes(
            "host",
            Some(Value::from("192.168.0.254")),
            raw.into(),
            LogNamespace::Legacy,
        )
        .unwrap();

        let mut expected = Event::Log(LogEvent::from(msg));
        {
            let value = event.as_log().get(event_path!("timestamp")).unwrap();
            let year = value.as_timestamp().unwrap().naive_local().year();

            let expected = expected.as_mut_log();
            let expected_date: DateTime<Utc> = Local
                .with_ymd_and_hms(year, 2, 13, 21, 31, 56)
                .single()
                .expect("invalid timestamp")
                .into();
            expected.insert(
                (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                expected_date,
            );
            expected.insert(
                log_schema().source_type_key_target_path().unwrap(),
                "syslog",
            );
            expected.insert(event_path!("host"), "74794bfb6795");
            expected.insert(event_path!("hostname"), "74794bfb6795");
            expected.insert(event_path!("severity"), "info");
            expected.insert(event_path!("facility"), "local7");
            expected.insert(event_path!("appname"), "liblogging-stdlog");
            expected.insert(event_path!("origin", "software"), "rsyslogd");
            expected.insert(event_path!("origin", "swVersion"), "8.24.0");
            expected.insert(event_path!("source_ip"), "192.168.0.254");
            expected.insert(event_path!("origin", "x-pid"), "8979");
            expected.insert(event_path!("origin", "x-info"), "http://www.rsyslog.com");
        }

        assert_event_data_eq!(event, expected);
    }

    #[test]
    fn rsyslog_omfwd_tcp_forward_format() {
        let msg = "start";
        let raw = format!(
            r#"<190>2019-02-13T21:53:30.605850+00:00 74794bfb6795 liblogging-stdlog:  [origin software="rsyslogd" swVersion="8.24.0" x-pid="9043" x-info="http://www.rsyslog.com"] {msg}"#
        );

        let mut expected = Event::Log(LogEvent::from(msg));
        {
            let expected = expected.as_mut_log();
            expected.insert(
                (PathPrefix::Event, log_schema().timestamp_key().unwrap()),
                Utc.with_ymd_and_hms(2019, 2, 13, 21, 53, 30)
                    .single()
                    .and_then(|t| t.with_nanosecond(605_850 * 1000))
                    .expect("invalid timestamp"),
            );
            expected.insert(
                log_schema().source_type_key_target_path().unwrap(),
                "syslog",
            );
            expected.insert(event_path!("host"), "74794bfb6795");
            expected.insert(event_path!("hostname"), "74794bfb6795");
            expected.insert(event_path!("severity"), "info");
            expected.insert(event_path!("facility"), "local7");
            expected.insert(event_path!("appname"), "liblogging-stdlog");
            expected.insert(event_path!("origin", "software"), "rsyslogd");
            expected.insert(event_path!("origin", "swVersion"), "8.24.0");
            expected.insert(event_path!("origin", "x-pid"), "9043");
            expected.insert(event_path!("origin", "x-info"), "http://www.rsyslog.com");
        }

        assert_event_data_eq!(
            event_from_bytes("host", None, raw.into(), LogNamespace::Legacy).unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn test_tcp_syslog() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let num_messages: usize = 10000;
            let (_guard, in_addr) = next_addr();

            // Create and spawn the source.
            let config = SyslogConfig::from_mode(Mode::Tcp {
                address: in_addr.into(),
                permit_origin: None,
                keepalive: None,
                tls: None,
                receive_buffer_bytes: None,
                connection_limit: None,
                tls_handshake_timeout_secs: None,
            });

            let key = ComponentKey::from("in");
            let (tx, rx) = SourceSender::new_test();
            let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
            let shutdown_complete = shutdown.shutdown_tripwire();

            let source = config
                .build(context)
                .await
                .expect("source should not fail to build");
            tokio::spawn(source);

            // Wait for source to become ready to accept traffic.
            wait_for_tcp(in_addr).await;

            let output_events = CountReceiver::receive_events(rx);

            // Now craft and send syslog messages to the source, and collect them on the other side.
            let input_messages: Vec<SyslogMessageRfc5424> = (0..num_messages)
                .map(|i| SyslogMessageRfc5424::random(i, 30, 4, 3, 3))
                .collect();

            let input_lines: Vec<String> = input_messages.iter().map(ToString::to_string).collect();

            send_lines(in_addr, input_lines).await.unwrap();

            // Wait a short period of time to ensure the messages get sent.
            sleep(Duration::from_secs(2)).await;

            // Shutdown the source, and make sure we've got all the messages we sent in.
            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
                .await;
            shutdown_complete.await;

            let output_events = output_events.await;
            assert_eq!(output_events.len(), num_messages);

            let output_messages: Vec<SyslogMessageRfc5424> = output_events
                .into_iter()
                .map(|mut e| {
                    e.as_mut_log().remove(event_path!("hostname")); // Vector adds this field which will cause a parse error.
                    e.as_mut_log().remove(event_path!("source_ip")); // Vector adds this field which will cause a parse error.
                    e.into()
                })
                .collect();
            assert_eq!(output_messages, input_messages);
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_drains_backpressured_batch() {
        use std::sync::Arc;

        use tokio::sync::Notify;
        use vector_lib::{event::EventContainer, source_sender::PostProcessor};

        struct NotifyOnSend(Notify);

        impl PostProcessor for NotifyOnSend {
            fn process_log(&self, _: &mut LogEvent) {
                self.0.notify_one();
            }
        }

        let (mut out, mut output) = SourceSender::new_test_sender_with_options(1, None);
        out.send_event(crate::event::LogEvent::from("buffered"))
            .await
            .unwrap();
        let sending = Arc::new(NotifyOnSend(Notify::new()));
        out.set_post_processor(&(Arc::clone(&sending) as Arc<dyn PostProcessor>));
        let (stop, shutdown, _done) = ShutdownSignal::new_wired();
        let (_guard, address) = next_addr();
        let config = SyslogConfig::from_mode(Mode::Udp {
            address: address.into(),
            receive_buffer_bytes: None,
        });
        let mut context = SourceContext::new_test(out, None);
        context.shutdown = shutdown;
        let mut source = config.build(context).await.unwrap();
        assert!(futures::poll!(&mut source).is_pending());
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender
            .send_to(
                b"<13>1 2026-11-10T03:00:00Z host app - - - pending",
                address,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut source => panic!("source exited before sending: {result:?}"),
                () = sending.0.notified() => {},
            }
        })
        .await
        .unwrap();

        stop.cancel();
        assert!(futures::poll!(&mut source).is_pending());
        output.next().await.unwrap();
        let (result, events) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(source, async {
                output
                    .into_stream()
                    .flat_map(|item| futures::stream::iter(item.events.into_events()))
                    .collect::<Vec<_>>()
                    .await
            })
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "pending".into()
        );
    }

    #[tokio::test]
    async fn test_udp_syslog_send_error_retains_cause() {
        let (_guard, in_addr) = next_addr();
        let config = SyslogConfig::from_mode(Mode::Udp {
            address: in_addr.into(),
            receive_buffer_bytes: None,
        });

        let key = ComponentKey::from("in");
        let (tx, rx) = SourceSender::new_test();
        drop(rx);
        let (context, _shutdown) = SourceContext::new_shutdown(&key, tx);
        let source = config.build(context).await.unwrap();
        let source = tokio::spawn(source);

        sleep(Duration::from_millis(150)).await;
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let message = SyslogMessageRfc5424::random(0, 30, 4, 3, 3).to_string();
        socket.send_to(message.as_bytes(), in_addr).await.unwrap();

        let error = tokio::time::timeout(Duration::from_secs(5), source)
            .await
            .expect("source error timed out")
            .unwrap()
            .expect_err("source should fail when its output is closed");
        assert_eq!(error.to_string(), "Sender is closed.");
    }

    #[rstest::rstest]
    #[case::omitted(false)]
    #[case::configured(true)]
    #[tokio::test]
    async fn test_udp_syslog_max_length(#[case] enforce_limit: bool) {
        let (_guard, address) = next_addr();
        let at_limit = b"<13>1 2026-11-27T12:00:00Z host app - - - first";
        let over_limit = b"<13>1 2026-11-27T12:00:00Z host app - - - second";
        let after = b"<13>1 2026-11-27T12:00:00Z host app - - - last";
        let mut config = SyslogConfig::from_mode(Mode::Udp {
            address: address.into(),
            receive_buffer_bytes: None,
        });
        config.max_length = enforce_limit.then_some(at_limit.len());

        let (tx, mut events) = SourceSender::new_test();
        let (context, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("in"), tx);
        let mut source = config.build(context).await.unwrap();
        assert!(futures::poll!(&mut source).is_pending());
        let source = tokio::spawn(source);

        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for packet in [at_limit.as_slice(), over_limit.as_slice(), after.as_slice()] {
            socket.send_to(packet, address).await.unwrap();
        }

        let expected: &[&str] = if enforce_limit {
            &["first", "last"]
        } else {
            &["first", "second", "last"]
        };
        let message_key = log_schema().message_key_target_path().unwrap();
        for &message in expected {
            let event = tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .expect("syslog event timed out")
                .expect("source closed before emitting the expected event");
            assert_eq!(event.as_log().get(message_key), Some(&Value::from(message)));
        }

        shutdown
            .shutdown_all(Some(Instant::now() + Duration::from_secs(5)))
            .await;
        source.await.unwrap().unwrap();
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn test_udp_syslog() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let num_messages: usize = 1000;
            let (_guard, in_addr) = next_addr();

            // Create and spawn the source.
            let config = SyslogConfig::from_mode(Mode::Udp {
                address: in_addr.into(),
                receive_buffer_bytes: Some(4 * 1024 * 1024),
            });

            let key = ComponentKey::from("in");
            let (tx, rx) = SourceSender::new_test();
            let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
            let shutdown_complete = shutdown.shutdown_tripwire();

            let source = config
                .build(context)
                .await
                .expect("source should not fail to build");
            tokio::spawn(source);

            // Give UDP a brief moment to start listening.
            sleep(Duration::from_millis(150)).await;

            let output_events = CountReceiver::receive_events(rx);

            // Craft and send syslog messages as individual UDP datagrams.
            let input_messages: Vec<SyslogMessageRfc5424> = (0..num_messages)
                .map(|i| SyslogMessageRfc5424::random(i, 30, 4, 3, 3))
                .collect();

            let input_lines: Vec<String> = input_messages.iter().map(ToString::to_string).collect();

            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            for line in input_lines {
                socket.send_to(line.as_bytes(), in_addr).await.unwrap();
            }

            // Wait a short period of time to ensure the messages get sent.
            sleep(Duration::from_secs(2)).await;

            // Shutdown the source, and make sure we've got all the messages we sent in.
            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
                .await;
            shutdown_complete.await;

            let output_events = output_events.await;
            assert_eq!(output_events.len(), num_messages);

            let output_messages: Vec<SyslogMessageRfc5424> = output_events
                .into_iter()
                .map(|mut e| {
                    e.as_mut_log().remove(event_path!("hostname")); // Vector adds this field which will cause a parse error.
                    e.as_mut_log().remove(event_path!("source_ip")); // Vector adds this field which will cause a parse error.
                    e.into()
                })
                .collect();
            assert_eq!(output_messages, input_messages);
        })
        .await;
    }

    #[tokio::test]
    async fn udp_syslog_preserves_parser_error_metrics() {
        crate::test_util::trace_init();
        let (_guard, address) = next_addr();
        let config = SyslogConfig::from_mode(Mode::Udp {
            address: address.into(),
            receive_buffer_bytes: None,
        });
        let (out, mut output) = SourceSender::new_test();
        let (stop, shutdown, _done) = ShutdownSignal::new_wired();
        let mut context = SourceContext::new_test(out, None);
        context.shutdown = shutdown;
        let mut source = config.build(context).await.unwrap();
        assert!(futures::poll!(&mut source).is_pending());
        let source = tokio::spawn(source);

        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(b"not syslog", address).await.unwrap();
        socket
            .send_to(b"<13>1 2026-11-13T00:00:00Z host app - - - valid", address)
            .await
            .unwrap();

        // The following valid packet synchronizes processing of the malformed one.
        let event = tokio::time::timeout(Duration::from_secs(5), output.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event
                .as_log()
                .get(log_schema().message_key_target_path().unwrap()),
            Some(&Value::Bytes(Bytes::from_static(b"valid")))
        );
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), source)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(output.next().await.is_none());

        let metrics = vector_lib::metrics::Controller::get()
            .unwrap()
            .capture_metrics();
        for (code, error_type, stage) in [
            ("decoder_deserialize", "parser_failed", "processing"),
            ("socket_receive", "reader_failed", "receiving"),
        ] {
            let metric = metrics
                .iter()
                .find(|metric| {
                    metric.name() == "component_errors_total"
                        && metric.tag_value("error_code").as_deref() == Some(code)
                        && metric.tag_value("error_type").as_deref() == Some(error_type)
                        && metric.tag_value("stage").as_deref() == Some(stage)
                })
                .unwrap_or_else(|| panic!("missing {code} error metric"));
            assert_eq!(
                metric.value(),
                &crate::event::MetricValue::Counter { value: 1.0 }
            );
        }
    }

    fn assert_oversized_datagram_count(mode: &str, expected: f64) {
        let metrics = vector_lib::metrics::Controller::get()
            .unwrap()
            .capture_metrics();
        let metric = metrics
            .iter()
            .find(|metric| {
                metric.name() == "component_oversized_datagrams_total"
                    && metric.tag_value("mode").as_deref() == Some(mode)
            })
            .expect("oversized datagram counter must be emitted");
        assert_eq!(
            metric.value(),
            &crate::event::MetricValue::Counter { value: expected }
        );
    }

    #[tokio::test]
    async fn udp_rejects_datagram_one_byte_over_max_length() {
        crate::test_util::trace_init();
        let (_guard, in_addr) = next_addr();
        let exact = b"<13>1 2026-10-12T13:00:00Z host app - - - exact";
        let mut oversized = exact.to_vec();
        oversized.push(b'x');

        let mut config = SyslogConfig::from_mode(Mode::Udp {
            address: in_addr.into(),
            receive_buffer_bytes: None,
        });
        config.max_length = Some(exact.len());

        let key = ComponentKey::from("in");
        let (tx, rx) = SourceSender::new_test();
        let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
        let shutdown_complete = shutdown.shutdown_tripwire();
        let source = config.build(context).await.unwrap();
        tokio::spawn(source);
        sleep(Duration::from_millis(150)).await;

        let output_events = CountReceiver::receive_events(rx);
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(exact, in_addr).await.unwrap();
        for _ in 0..3 {
            socket.send_to(&oversized, in_addr).await.unwrap();
        }
        socket.send_to(exact, in_addr).await.unwrap();
        sleep(Duration::from_millis(150)).await;

        shutdown
            .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
            .await;
        shutdown_complete.await;

        let events = output_events.await;
        assert_eq!(events.len(), 2);
        assert_oversized_datagram_count("udp", 3.0);
        let metrics = vector_lib::metrics::Controller::get()
            .unwrap()
            .capture_metrics();
        let error_metric = metrics
            .iter()
            .find(|metric| {
                metric.name() == "component_errors_total"
                    && metric.tag_value("error_code").as_deref() == Some("decoder_frame_too_long")
                    && metric.tag_value("error_type").as_deref() == Some("parser_failed")
                    && metric.tag_value("stage").as_deref() == Some("processing")
            })
            .expect("oversized UDP datagrams must emit decoder errors");
        assert_eq!(
            error_metric.value(),
            &crate::event::MetricValue::Counter { value: 3.0 }
        );
        assert_eq!(
            events[0]
                .as_log()
                .get(log_schema().message_key_target_path().unwrap()),
            Some(&Value::Bytes(Bytes::from_static(b"exact")))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_counts_oversized_datagrams() {
        use tokio::net::UnixDatagram;

        crate::test_util::trace_init();
        let directory = tempfile::tempdir().unwrap();
        let in_path = directory.path().join("oversized.sock");
        let mut config = SyslogConfig::from_mode(Mode::UnixDatagram(
            UnixDatagramConfig {
                path: in_path.clone(),
                socket_file_mode: None,
                receive_buffer_bytes: None,
                max_batch_bytes: None,
            }
            .into(),
        ));
        let exact = b"<184>Oct 29 18:45:35 access_log: exact";
        config.max_length = Some(exact.len());

        let key = ComponentKey::from("in");
        let (tx, mut output) = SourceSender::new_test();
        let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
        let source = tokio::spawn(config.build(context).await.unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !in_path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let socket = UnixDatagram::unbound().unwrap();
        socket.connect(&in_path).unwrap();
        let mut oversized = exact.to_vec();
        oversized.push(b'x');
        socket.send(exact).await.unwrap();
        for _ in 0..3 {
            socket.send(&oversized).await.unwrap();
        }
        // A much larger packet also counts once, regardless of truncation size.
        socket.send(&exact.repeat(4)).await.unwrap();
        socket.send(exact).await.unwrap();

        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(5), output.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                event
                    .as_log()
                    .get(log_schema().message_key_target_path().unwrap()),
                Some(&Value::Bytes(Bytes::from_static(b"exact")))
            );
        }
        // Receiving the final good packet synchronizes processing of the
        // earlier oversize packets without sleeping or depending on batching.
        assert_oversized_datagram_count("unix", 4.0);
        let discarded = vector_lib::metrics::Controller::get()
            .unwrap()
            .capture_metrics()
            .into_iter()
            .find(|metric| metric.name() == "component_discarded_events_total")
            .unwrap();
        assert_eq!(discarded.tag_value("intentional").as_deref(), Some("false"));
        assert_eq!(
            discarded.value(),
            &crate::event::MetricValue::Counter { value: 4.0 }
        );

        shutdown
            .shutdown_all(Some(Instant::now() + Duration::from_secs(1)))
            .await;
        source.await.unwrap().unwrap();
        assert!(output.next().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unix_stream_syslog() {
        use std::os::unix::net::UnixStream as StdUnixStream;

        use futures_util::{SinkExt, stream};
        use tokio::{io::AsyncWriteExt, net::UnixStream};
        use tokio_util::codec::{FramedWrite, LinesCodec};

        use crate::test_util::components::SOCKET_PUSH_SOURCE_TAGS;

        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let num_messages: usize = 1;
            let in_path = tempfile::tempdir().unwrap().keep().join("stream_test");

            // Create and spawn the source.
            let config = SyslogConfig::from_mode(Mode::Unix(
                UnixConfig {
                    path: in_path.clone(),
                    socket_file_mode: None,
                }
                .into(),
            ));

            let key = ComponentKey::from("in");
            let (tx, rx) = SourceSender::new_test();
            let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
            let shutdown_complete = shutdown.shutdown_tripwire();

            let source = config
                .build(context)
                .await
                .expect("source should not fail to build");
            tokio::spawn(source);

            // Wait for source to become ready to accept traffic.
            while StdUnixStream::connect(&in_path).is_err() {
                tokio::task::yield_now().await;
            }

            let output_events = CountReceiver::receive_events(rx);

            // Now craft and send syslog messages to the source, and collect them on the other side.
            let input_messages: Vec<SyslogMessageRfc5424> = (0..num_messages)
                .map(|i| SyslogMessageRfc5424::random(i, 30, 4, 3, 3))
                .collect();

            let stream = UnixStream::connect(&in_path).await.unwrap();
            let mut sink = FramedWrite::new(stream, LinesCodec::new());

            let lines: Vec<String> = input_messages.iter().map(ToString::to_string).collect();
            let mut lines = stream::iter(lines).map(Ok);
            sink.send_all(&mut lines).await.unwrap();

            let stream = sink.get_mut();
            stream.shutdown().await.unwrap();

            // Wait a short period of time to ensure the messages get sent.
            sleep(Duration::from_secs(1)).await;

            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
                .await;
            shutdown_complete.await;

            let output_events = output_events.await;
            assert_eq!(output_events.len(), num_messages);

            let output_messages: Vec<SyslogMessageRfc5424> = output_events
                .into_iter()
                .map(|mut e| {
                    e.as_mut_log().remove(event_path!("hostname")); // Vector adds this field which will cause a parse error.
                    e.as_mut_log().remove(event_path!("source_ip")); // Vector adds this field which will cause a parse error.
                    e.into()
                })
                .collect();
            assert_eq!(output_messages, input_messages);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_unix_datagram_syslog() {
        use tokio::net::UnixDatagram;

        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let num_messages: usize = 1000;
            let directory = tempfile::tempdir().unwrap();
            let in_path = directory.path().join("syslog.sock");

            let config = SyslogConfig::from_mode(Mode::UnixDatagram(
                UnixDatagramConfig {
                    path: in_path.clone(),
                    socket_file_mode: Some(0o660),
                    receive_buffer_bytes: None,
                    max_batch_bytes: None,
                }
                .into(),
            ));

            let key = ComponentKey::from("in");
            let (tx, rx) = SourceSender::new_test();
            let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
            let shutdown_complete = shutdown.shutdown_tripwire();
            let source = config
                .build(context)
                .await
                .expect("source should not fail to build");
            tokio::spawn(source);

            while !in_path.exists() {
                tokio::task::yield_now().await;
            }

            let output_events = CountReceiver::receive_events(rx);
            let input_messages: Vec<SyslogMessageRfc5424> = (0..num_messages)
                .map(|i| SyslogMessageRfc5424::random(i, 30, 4, 3, 3))
                .collect();
            let socket = UnixDatagram::unbound().unwrap();
            socket.connect(&in_path).unwrap();
            for message in &input_messages {
                socket.send(message.to_string().as_bytes()).await.unwrap();
            }

            sleep(Duration::from_secs(1)).await;
            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
                .await;
            shutdown_complete.await;

            let output_messages: Vec<SyslogMessageRfc5424> = output_events
                .await
                .into_iter()
                .map(|mut event| {
                    event.as_mut_log().remove(event_path!("hostname"));
                    event.as_mut_log().remove(event_path!("source_ip"));
                    event.into()
                })
                .collect();
            assert_eq!(output_messages, input_messages);
            assert!(
                !in_path.exists(),
                "socket path should be removed on shutdown"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn test_octet_counting_syslog() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let num_messages: usize = 10000;
            let (_guard, in_addr) = next_addr();

            // Create and spawn the source.
            let config = SyslogConfig::from_mode(Mode::Tcp {
                address: in_addr.into(),
                permit_origin: None,
                keepalive: None,
                tls: None,
                receive_buffer_bytes: None,
                connection_limit: None,
                tls_handshake_timeout_secs: None,
            });

            let key = ComponentKey::from("in");
            let (tx, rx) = SourceSender::new_test();
            let (context, shutdown) = SourceContext::new_shutdown(&key, tx);
            let shutdown_complete = shutdown.shutdown_tripwire();

            let source = config
                .build(context)
                .await
                .expect("source should not fail to build");
            tokio::spawn(source);

            // Wait for source to become ready to accept traffic.
            wait_for_tcp(in_addr).await;

            let output_events = CountReceiver::receive_events(rx);

            // Now craft and send syslog messages to the source, and collect them on the other side.
            let input_messages: Vec<SyslogMessageRfc5424> = (0..num_messages)
                .map(|i| {
                    let mut msg = SyslogMessageRfc5424::random(i, 30, 4, 3, 3);
                    msg.message.push('\n');
                    msg.message.push_str(&random_string(30));
                    msg
                })
                .collect();

            let codec = BytesCodec::new();
            let input_lines: Vec<Bytes> = input_messages
                .iter()
                .map(|msg| {
                    let s = msg.to_string();
                    format!("{} {s}", s.len()).into()
                })
                .collect();

            send_encodable(in_addr, codec, input_lines).await.unwrap();

            // Wait a short period of time to ensure the messages get sent.
            sleep(Duration::from_secs(2)).await;

            // Shutdown the source, and make sure we've got all the messages we sent in.
            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_millis(100)))
                .await;
            shutdown_complete.await;

            let output_events = output_events.await;
            assert_eq!(output_events.len(), num_messages);

            let output_messages: Vec<SyslogMessageRfc5424> = output_events
                .into_iter()
                .map(|mut e| {
                    e.as_mut_log().remove(event_path!("hostname")); // Vector adds this field which will cause a parse error.
                    e.as_mut_log().remove(event_path!("source_ip")); // Vector adds this field which will cause a parse error.
                    e.into()
                })
                .collect();
            assert_eq!(output_messages, input_messages);
        })
        .await;
    }

    #[derive(Deserialize, PartialEq, Clone, Debug)]
    struct SyslogMessageRfc5424 {
        msgid: String,
        severity: Severity,
        facility: Facility,
        version: u8,
        timestamp: String,
        host: String,
        source_type: String,
        appname: String,
        procid: usize,
        message: String,
        #[serde(flatten)]
        structured_data: StructuredData,
    }

    impl SyslogMessageRfc5424 {
        fn random(
            id: usize,
            msg_len: usize,
            field_len: usize,
            max_map_size: usize,
            max_children: usize,
        ) -> Self {
            let msg = random_string(msg_len);
            let structured_data = random_structured_data(max_map_size, max_children, field_len);

            let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
            //"secfrac" can contain up to 6 digits, but TCP sinks uses `AutoSi`

            Self {
                msgid: format!("test{id}"),
                severity: Severity::LOG_INFO,
                facility: Facility::LOG_USER,
                version: 1,
                timestamp,
                host: "hogwarts".to_owned(),
                source_type: "syslog".to_owned(),
                appname: "harry".to_owned(),
                procid: rng().random_range(0..32768),
                structured_data,
                message: msg,
            }
        }
    }

    impl fmt::Display for SyslogMessageRfc5424 {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(
                f,
                "<{}>{} {} {} {} {} {} {} {}",
                encode_priority(self.severity, self.facility),
                self.version,
                self.timestamp,
                self.host,
                self.appname,
                self.procid,
                self.msgid,
                format_structured_data_rfc5424(&self.structured_data),
                self.message
            )
        }
    }

    impl From<Event> for SyslogMessageRfc5424 {
        fn from(e: Event) -> Self {
            let (value, _) = e.into_log().into_parts();
            let mut fields = value.into_object().unwrap();

            Self {
                msgid: fields.remove("msgid").map(value_to_string).unwrap(),
                severity: fields
                    .remove("severity")
                    .map(value_to_string)
                    .and_then(|s| Severity::from_str(s.as_str()))
                    .unwrap(),
                facility: fields
                    .remove("facility")
                    .map(value_to_string)
                    .and_then(|s| Facility::from_str(s.as_str()))
                    .unwrap(),
                version: fields
                    .remove("version")
                    .map(value_to_string)
                    .map(|s| u8::from_str(s.as_str()).unwrap())
                    .unwrap(),
                timestamp: fields.remove("timestamp").map(value_to_string).unwrap(),
                host: fields.remove("host").map(value_to_string).unwrap(),
                source_type: fields.remove("source_type").map(value_to_string).unwrap(),
                appname: fields.remove("appname").map(value_to_string).unwrap(),
                procid: fields
                    .remove("procid")
                    .map(value_to_string)
                    .map(|s| usize::from_str(s.as_str()).unwrap())
                    .unwrap(),
                message: fields.remove("message").map(value_to_string).unwrap(),
                structured_data: structured_data_from_fields(fields),
            }
        }
    }

    fn structured_data_from_fields(fields: ObjectMap) -> StructuredData {
        let mut structured_data = StructuredData::default();

        for (key, value) in fields {
            let subfields = value
                .into_object()
                .unwrap()
                .into_iter()
                .map(|(k, v)| (k.into(), value_to_string(v)))
                .collect();

            structured_data.insert(key.into(), subfields);
        }

        structured_data
    }

    #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
    #[derive(Copy, Clone, Deserialize, PartialEq, Eq, Debug)]
    pub(super) enum Severity {
        #[serde(rename(deserialize = "emergency"))]
        LOG_EMERG,
        #[serde(rename(deserialize = "alert"))]
        LOG_ALERT,
        #[serde(rename(deserialize = "critical"))]
        LOG_CRIT,
        #[serde(rename(deserialize = "error"))]
        LOG_ERR,
        #[serde(rename(deserialize = "warn"))]
        LOG_WARNING,
        #[serde(rename(deserialize = "notice"))]
        LOG_NOTICE,
        #[serde(rename(deserialize = "info"))]
        LOG_INFO,
        #[serde(rename(deserialize = "debug"))]
        LOG_DEBUG,
    }

    impl Severity {
        fn from_str(s: &str) -> Option<Self> {
            match s {
                "emergency" => Some(Self::LOG_EMERG),
                "alert" => Some(Self::LOG_ALERT),
                "critical" => Some(Self::LOG_CRIT),
                "error" => Some(Self::LOG_ERR),
                "warn" => Some(Self::LOG_WARNING),
                "notice" => Some(Self::LOG_NOTICE),
                "info" => Some(Self::LOG_INFO),
                "debug" => Some(Self::LOG_DEBUG),

                x => {
                    #[allow(clippy::print_stdout)]
                    {
                        println!("converting severity str, got {x}");
                    }
                    None
                }
            }
        }
    }

    #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
    #[derive(Copy, Clone, PartialEq, Eq, Deserialize, Debug)]
    pub(super) enum Facility {
        #[serde(rename(deserialize = "kernel"))]
        LOG_KERN = 0 << 3,
        #[serde(rename(deserialize = "user"))]
        LOG_USER = 1 << 3,
        #[serde(rename(deserialize = "mail"))]
        LOG_MAIL = 2 << 3,
        #[serde(rename(deserialize = "daemon"))]
        LOG_DAEMON = 3 << 3,
        #[serde(rename(deserialize = "auth"))]
        LOG_AUTH = 4 << 3,
        #[serde(rename(deserialize = "syslog"))]
        LOG_SYSLOG = 5 << 3,
    }

    impl Facility {
        fn from_str(s: &str) -> Option<Self> {
            match s {
                "kernel" => Some(Self::LOG_KERN),
                "user" => Some(Self::LOG_USER),
                "mail" => Some(Self::LOG_MAIL),
                "daemon" => Some(Self::LOG_DAEMON),
                "auth" => Some(Self::LOG_AUTH),
                "syslog" => Some(Self::LOG_SYSLOG),
                _ => None,
            }
        }
    }

    type StructuredData = HashMap<String, HashMap<String, String>>;

    fn random_structured_data(
        max_map_size: usize,
        max_children: usize,
        field_len: usize,
    ) -> StructuredData {
        let amount = rng().random_range(0..max_children);

        random_maps(max_map_size, field_len)
            .filter(|m| !m.is_empty()) //syslog_rfc5424 ignores empty maps, tested separately
            .take(amount)
            .enumerate()
            .map(|(i, map)| (format!("id{i}"), map))
            .collect()
    }

    fn format_structured_data_rfc5424(data: &StructuredData) -> String {
        if data.is_empty() {
            "-".to_string()
        } else {
            let mut res = String::new();
            for (id, params) in data {
                res = res + "[" + id;
                for (name, value) in params {
                    res = res + " " + name + "=\"" + value + "\"";
                }
                res += "]";
            }

            res
        }
    }

    const fn encode_priority(severity: Severity, facility: Facility) -> u8 {
        facility as u8 | severity as u8
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "Changing this source helper signature is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn value_to_string(v: Value) -> String {
        if v.is_bytes() {
            let buf = v.as_bytes().unwrap();
            String::from_utf8_lossy(buf).to_string()
        } else if v.is_timestamp() {
            let ts = v.as_timestamp().unwrap();
            ts.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        } else {
            v.to_string()
        }
    }
}
