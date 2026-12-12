pub mod tcp;
pub mod udp;
#[cfg(unix)]
mod unix;
mod unix_config;

use unix_config::UnixConfig;

use vector_lib::{
    codecs::decoding::{DeserializerConfig, FramingConfig},
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    lookup::{lookup_v2::OptionalValuePath, owned_value_path},
};
use vrl::value::{Kind, kind::Collection};

use crate::{
    codecs::DecodingConfig,
    config::{GenerateConfig, Resource, SourceConfig, SourceContext, SourceOutput, UnixOnly},
    sources::util::net::TcpSource,
    tls::MaybeTlsSettings,
};
const HOST: &str = "host";
const PORT: &str = "port";
const TLS_CLIENT_METADATA: &str = "tls_client_metadata";

/// Configuration for the `socket` source.
#[configurable_component(source("socket", "Collect logs over a socket."))]
#[derive(Clone, Debug)]
pub struct SocketConfig {
    #[serde(flatten)]
    pub mode: Mode,
}

/// Listening mode for the `socket` source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The type of socket to use."))]
#[allow(clippy::large_enum_variant)] // just used for configuration
pub enum Mode {
    /// Listen on TCP.
    Tcp(tcp::TcpConfig),

    /// Listen on UDP.
    Udp(udp::UdpConfig),

    /// Listen on a Unix domain socket (UDS), in datagram mode.
    UnixDatagram(UnixOnly<UnixConfig>),

    /// Listen on a Unix domain socket (UDS), in stream mode.
    #[serde(alias = "unix")]
    UnixStream(UnixOnly<UnixConfig>),
}

impl SocketConfig {
    #[must_use]
    pub fn new_tcp(tcp_config: tcp::TcpConfig) -> Self {
        tcp_config.into()
    }

    #[must_use]
    pub fn make_basic_tcp_config(addr: std::net::SocketAddr) -> Self {
        tcp::TcpConfig::from_address(addr.into()).into()
    }

    fn decoding(&self) -> DeserializerConfig {
        match &self.mode {
            Mode::Tcp(config) => config.decoding().clone(),
            Mode::Udp(config) => config.decoding().clone(),
            Mode::UnixDatagram(config) | Mode::UnixStream(config) => {
                config.platform_independent().decoding().clone()
            }
        }
    }

    fn log_namespace(&self, global_log_namespace: LogNamespace) -> LogNamespace {
        match &self.mode {
            Mode::Tcp(config) => global_log_namespace.merge(config.log_namespace),
            Mode::Udp(config) => global_log_namespace.merge(config.log_namespace),
            Mode::UnixDatagram(config) | Mode::UnixStream(config) => {
                global_log_namespace.merge(config.platform_independent().log_namespace)
            }
        }
    }
}

impl From<tcp::TcpConfig> for SocketConfig {
    fn from(config: tcp::TcpConfig) -> Self {
        SocketConfig {
            mode: Mode::Tcp(config),
        }
    }
}

impl From<udp::UdpConfig> for SocketConfig {
    fn from(config: udp::UdpConfig) -> Self {
        SocketConfig {
            mode: Mode::Udp(config),
        }
    }
}

impl GenerateConfig for SocketConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {
            r#"mode: tcp
            address: "0.0.0.0:9000""#,
        })
        .unwrap()
    }
}

/// Resolve the framing for a stream socket. `message_pack` has no default stream framing, since
/// the default `bytes` framing would only emit an event once the connection closes.
fn stream_framing(
    framing: Option<FramingConfig>,
    decoding: &DeserializerConfig,
) -> crate::Result<FramingConfig> {
    match framing {
        Some(framing) => Ok(framing),
        None if matches!(decoding, DeserializerConfig::MessagePack) => Err(
            "`message_pack` decoding on a stream socket requires an explicit `framing` method, \
             such as `length_delimited`."
                .into(),
        ),
        None => Ok(decoding.default_stream_framing()),
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "socket")]
impl SourceConfig for SocketConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        match self.mode.clone() {
            Mode::Tcp(config) => {
                let log_namespace = cx.log_namespace(config.log_namespace);

                let decoding = config.decoding().clone();
                let framing = stream_framing(config.framing.clone(), &decoding)?;
                let decoder = DecodingConfig::new(framing, decoding, log_namespace).build()?;

                let tcp = tcp::RawTcpSource::new(config.clone(), decoder, log_namespace);
                let tls_config = config.tls().as_ref().map(|tls| tls.tls_config.clone());
                let tls_client_metadata_key = config
                    .tls()
                    .as_ref()
                    .and_then(|tls| tls.client_metadata_key.clone())
                    .and_then(|k| k.path);
                let tls = MaybeTlsSettings::from_config(tls_config.as_ref(), true)?;
                tcp.run(
                    config.address(),
                    config.keepalive(),
                    config.shutdown_timeout_secs(),
                    tls,
                    None, // tls_reloader: not wired for this source
                    tls_client_metadata_key,
                    config.receive_buffer_bytes(),
                    config.max_connection_duration_secs(),
                    config.tls_handshake_timeout_secs(),
                    false,
                    cx,
                    config.connection_limit,
                    config.permit_origin.map(Into::into),
                    SocketConfig::NAME,
                    log_namespace,
                )
            }
            Mode::Udp(config) => {
                if config.receive_concurrency() == 0 {
                    return Err("receive_concurrency must be at least 1".into());
                }

                let log_namespace = cx.log_namespace(config.log_namespace);
                let decoding = config.decoding().clone();
                let framing = config
                    .framing()
                    .cloned()
                    .unwrap_or_else(|| decoding.default_message_based_framing());
                let decoder = DecodingConfig::new(framing, decoding, log_namespace).build()?;
                Ok(udp::udp(
                    config,
                    decoder,
                    cx.shutdown,
                    cx.out,
                    log_namespace,
                ))
            }
            Mode::UnixDatagram(config) => config.on_unix(
                cx,
                #[cfg(unix)]
                |config, cx| {
                    let log_namespace = cx.log_namespace(config.log_namespace);
                    let decoding = config.decoding.clone();
                    let framing = config
                        .framing
                        .clone()
                        .unwrap_or_else(|| decoding.default_message_based_framing());
                    let decoder = DecodingConfig::new(framing, decoding, log_namespace).build()?;

                    unix::unix_datagram(config, decoder, cx.shutdown, cx.out, log_namespace)
                },
            ),
            Mode::UnixStream(config) => config.on_unix(
                cx,
                #[cfg(unix)]
                |config, cx| {
                    let log_namespace = cx.log_namespace(config.log_namespace);

                    let decoding = config.decoding.clone();
                    let framing = stream_framing(config.framing.clone(), &decoding)?;
                    let decoder = DecodingConfig::new(framing, decoding, log_namespace).build()?;

                    unix::unix_stream(config, decoder, cx.shutdown, cx.out, log_namespace)
                },
            ),
        }
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = self.log_namespace(global_log_namespace);

        let schema_definition = self
            .decoding()
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata();

        let schema_definition = match &self.mode {
            Mode::Tcp(config) => {
                let legacy_host_key = config.host_key().path.map(LegacyKey::InsertIfEmpty);

                let legacy_port_key = config.port_key().clone().path.map(LegacyKey::InsertIfEmpty);

                let tls_client_metadata_path = config
                    .tls()
                    .as_ref()
                    .and_then(|tls| tls.client_metadata_key.as_ref())
                    .and_then(|k| k.path.clone())
                    .map(LegacyKey::Overwrite);

                schema_definition
                    .with_source_metadata(
                        Self::NAME,
                        legacy_host_key,
                        &owned_value_path!(HOST),
                        Kind::bytes(),
                        Some("host"),
                    )
                    .with_source_metadata(
                        Self::NAME,
                        legacy_port_key,
                        &owned_value_path!(PORT),
                        Kind::integer(),
                        None,
                    )
                    .with_source_metadata(
                        Self::NAME,
                        tls_client_metadata_path,
                        &owned_value_path!(TLS_CLIENT_METADATA),
                        Kind::object(Collection::empty().with_unknown(Kind::bytes()))
                            .or_undefined(),
                        None,
                    )
            }
            Mode::Udp(config) => {
                let legacy_host_key = config.host_key().path.map(LegacyKey::InsertIfEmpty);

                let legacy_port_key = config.port_key().clone().path.map(LegacyKey::InsertIfEmpty);

                schema_definition
                    .with_source_metadata(
                        Self::NAME,
                        legacy_host_key,
                        &owned_value_path!(HOST),
                        Kind::bytes(),
                        None,
                    )
                    .with_source_metadata(
                        Self::NAME,
                        legacy_port_key,
                        &owned_value_path!("port"),
                        Kind::integer(),
                        None,
                    )
            }
            Mode::UnixDatagram(config) | Mode::UnixStream(config) => {
                let legacy_host_key = config
                    .platform_independent()
                    .host_key()
                    .clone()
                    .path
                    .map(LegacyKey::InsertIfEmpty);

                schema_definition.with_source_metadata(
                    Self::NAME,
                    legacy_host_key,
                    &owned_value_path!(HOST),
                    Kind::bytes(),
                    None,
                )
            }
        };

        vec![SourceOutput::new_maybe_logs(
            self.decoding().output_type(),
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        match self.mode.clone() {
            Mode::Tcp(tcp) => vec![tcp.address().as_tcp_resource()],
            Mode::Udp(udp) => vec![udp.address().as_udp_resource()],
            Mode::UnixDatagram(_) | Mode::UnixStream(_) => vec![],
        }
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

pub(crate) fn default_host_key() -> OptionalValuePath {
    log_schema().host_key().cloned().into()
}

#[cfg(test)]
mod test {
    use crate::config::ProxyConfig;
    use crate::config::schema::Options;
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
        num::NonZeroU64,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };
    use vector_lib::extra_context::ExtraContext;
    use vector_lib::{codecs::Transformer, enrichment::TableRegistry};
    use vector_vrl_metrics::MetricsStorage;

    use approx::assert_relative_eq;
    use bytes::{BufMut, Bytes, BytesMut};
    use futures::{StreamExt, stream};
    use rand::{SeedableRng, rngs::SmallRng, seq::SliceRandom};
    use serde_json::json;
    use tokio::{
        io::AsyncReadExt,
        net::TcpStream,
        task::JoinHandle,
        time::{Duration, Instant, timeout},
    };
    #[cfg(unix)]
    use vector_lib::codecs::{
        CharacterDelimitedDecoderConfig, decoding::CharacterDelimitedDecoderOptions,
    };
    use vector_lib::{
        codecs::{
            GelfDeserializerConfig, LengthDelimitedDecoderConfig, NewlineDelimitedDecoderConfig,
            decoding::DeserializerConfig,
        },
        event::EventContainer,
        lookup::{lookup_v2::OptionalValuePath, owned_value_path, path},
    };
    use vrl::{objectmap, value};
    #[cfg(unix)]
    use {
        super::UnixConfig,
        crate::sources::util::unix::UNNAMED_SOCKET_HOST,
        crate::test_util::wait_for,
        futures::{SinkExt, Stream},
        std::future::ready,
        std::os::unix::fs::PermissionsExt,
        std::path::PathBuf,
        tokio::{
            io::AsyncWriteExt,
            net::{UnixDatagram, UnixStream},
            task::yield_now,
        },
        tokio_util::codec::{FramedWrite, LinesCodec},
    };

    use super::{Mode, SocketConfig, tcp::TcpConfig, udp::UdpConfig};
    use crate::{
        SourceSender,
        config::{ComponentKey, GlobalOptions, SourceConfig, SourceContext, log_schema},
        event::{Event, LogEvent},
        shutdown::{ShutdownSignal, SourceShutdownCoordinator},
        sinks::util::tcp::TcpSinkConfig,
        sources::util::net::SocketListenAddr,
        test_util::{
            addr::{PortGuard, next_addr, next_addr_any},
            collect_n, collect_n_limited,
            components::{
                COMPONENT_ERROR_TAGS, SOCKET_PUSH_SOURCE_TAGS, assert_source_compliance,
                assert_source_error,
            },
            random_string, send_lines, send_lines_tls, wait_for_tcp,
        },
        tls::{self, TlsConfig, TlsEnableableConfig, TlsSourceConfig},
    };

    async fn wait_for_tcp_and_release(guard: PortGuard, addr: SocketAddr) {
        wait_for_tcp(addr).await;
        drop(guard); // Now we're sure the socket was bound by the server and we can release the guard
    }

    fn bind_unused_udp() -> UdpSocket {
        // Bind to port 0 to let the OS assign an available port
        UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("Failed to bind UDP socket to OS-assigned port")
    }

    /// Bind a UDP socket suitable for sending multicast packets through the loopback interface.
    /// Sets `IP_MULTICAST_IF` to loopback so packets route through `lo` regardless of the
    /// system's default multicast route, necessary for reliable local testing on macOS.
    fn bind_unused_udp_multicast() -> UdpSocket {
        let socket = UdpSocket::bind((IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
            .expect("Failed to bind UDP socket to OS-assigned port");
        socket2::SockRef::from(&socket)
            .set_multicast_if_v4(&Ipv4Addr::LOCALHOST)
            .expect("Failed to set multicast interface to loopback");
        socket
    }

    fn get_gelf_payload(message: &str) -> String {
        serde_json::to_string(&json!({
            "version": "1.1",
            "host": "example.org",
            "short_message": message,
            "timestamp": 1_234_567_890.123,
            "level": 6,
            "_foo": "bar",
        }))
        .unwrap()
    }

    fn create_gelf_chunk(
        message_id: u64,
        sequence_number: u8,
        total_chunks: u8,
        payload: &[u8],
    ) -> Bytes {
        const GELF_MAGIC: [u8; 2] = [0x1e, 0x0f];
        let mut chunk = BytesMut::new();
        chunk.put_slice(&GELF_MAGIC);
        chunk.put_u64(message_id);
        chunk.put_u8(sequence_number);
        chunk.put_u8(total_chunks);
        chunk.put(payload);
        chunk.freeze()
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn get_gelf_chunks(short_message: &str, max_size: usize, rng: &mut SmallRng) -> Vec<Bytes> {
        let message_id = rand::random();
        let payload = get_gelf_payload(short_message);
        let payload_chunks = payload.as_bytes().chunks(max_size).collect::<Vec<_>>();
        let total_chunks = payload_chunks.len();
        assert!(total_chunks <= 128, "too many gelf chunks");

        let mut chunks = payload_chunks
            .into_iter()
            .enumerate()
            .map(|(i, payload_chunk)| {
                create_gelf_chunk(message_id, i as u8, total_chunks as u8, payload_chunk)
            })
            .collect::<Vec<_>>();
        // Shuffle the chunks to simulate out-of-order delivery
        chunks.shuffle(rng);
        chunks
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SocketConfig>();
    }

    #[test]
    fn unix_modes_deserialize_on_all_platforms() {
        for input in [
            indoc::indoc! {r"
                mode: unix_datagram
                path: /tmp/vector-socket.sock
            "},
            indoc::indoc! {r"
                mode: unix_stream
                path: /tmp/vector-socket.sock
            "},
        ] {
            let config: SocketConfig = serde_yaml::from_str(input).unwrap();

            assert!(matches!(
                config.mode,
                Mode::UnixDatagram(_) | Mode::UnixStream(_)
            ));
        }
    }

    //////// TCP TESTS ////////
    #[tokio::test]
    async fn tcp_it_includes_host() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let server = SocketConfig::from(TcpConfig::from_address(addr.into()))
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            wait_for_tcp_and_release(guard, addr).await;

            let addr = send_lines(addr, vec!["test".to_owned()].into_iter())
                .await
                .unwrap();

            let event = rx.next().await.unwrap();

            assert_eq!(event.as_log()["host"], addr.ip().to_string().into());
            assert_eq!(event.as_log()["port"], addr.port().into());
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_it_includes_vector_namespaced_fields() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();
            let mut conf = TcpConfig::from_address(addr.into());
            conf.set_log_namespace(Some(true));

            let server = SocketConfig::from(conf)
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            wait_for_tcp_and_release(guard, addr).await;

            let addr = send_lines(addr, vec!["test".to_owned()].into_iter())
                .await
                .unwrap();

            let event = rx.next().await.unwrap();
            let log = event.as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"test".into());
            assert_eq!(
                event_meta.get(path!("vector", "source_type")).unwrap(),
                &value!(SocketConfig::NAME)
            );
            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "host")).unwrap(),
                &value!(addr.ip().to_string())
            );
            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "port")).unwrap(),
                &value!(addr.port())
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_splits_on_newline() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let server = SocketConfig::from(TcpConfig::from_address(addr.into()))
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            wait_for_tcp_and_release(guard, addr).await;

            send_lines(addr, vec!["foo\nbar".to_owned()].into_iter())
                .await
                .unwrap();

            let events = collect_n(rx, 2).await;

            assert_eq!(events.len(), 2);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "foo".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                "bar".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_message_pack_requires_framing() {
        let (tx, _rx) = SourceSender::new_test();
        let (_guard, addr) = next_addr();

        let mut config = TcpConfig::from_address(addr.into());
        config.set_decoding(DeserializerConfig::MessagePack);

        assert!(
            SocketConfig::from(config)
                .build(SourceContext::new_test(tx, None))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn tcp_message_pack_length_delimited() {
        use tokio::io::AsyncWriteExt;

        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let mut config = TcpConfig::from_address(addr.into());
            config
                .set_framing(Some(LengthDelimitedDecoderConfig::default().into()))
                .set_decoding(DeserializerConfig::MessagePack);

            let server = SocketConfig::from(config)
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            wait_for_tcp_and_release(guard, addr).await;

            // {"foo": 123} with a 4-byte big-endian length prefix.
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"\x00\x00\x00\x06\x81\xA3foo\x7B")
                .await
                .unwrap();

            // The event arrives while the connection is still open.
            let event = timeout(Duration::from_secs(5), rx.next())
                .await
                .expect("event not received while connection open")
                .unwrap();
            assert_eq!(event.as_log()["foo"], 123.into());

            drop(stream);
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_it_includes_source_type() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let server = SocketConfig::from(TcpConfig::from_address(addr.into()))
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            wait_for_tcp_and_release(guard, addr).await;
            send_lines(addr, vec!["test".to_owned()].into_iter())
                .await
                .unwrap();

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_continue_after_long_line() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let mut config = TcpConfig::from_address(addr.into());
            config.set_framing(Some(
                NewlineDelimitedDecoderConfig::new_with_max_length(10).into(),
            ));

            let server = SocketConfig::from(config)
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            let lines = vec![
                "short".to_owned(),
                "this is too long".to_owned(),
                "more short".to_owned(),
            ];

            wait_for_tcp_and_release(guard, addr).await;
            send_lines(addr, lines.into_iter()).await.unwrap();

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "short".into()
            );

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "more short".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_with_tls() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let mut config = TcpConfig::from_address(addr.into());
            config.set_tls(Some(TlsSourceConfig {
                tls_config: TlsEnableableConfig {
                    enabled: Some(true),
                    options: TlsConfig {
                        verify_certificate: Some(true),
                        crt_file: Some(tls::TEST_PEM_CRT_PATH.into()),
                        key_file: Some(tls::TEST_PEM_KEY_PATH.into()),
                        ca_file: Some(tls::TEST_PEM_CA_PATH.into()),
                        ..Default::default()
                    },
                },
                client_metadata_key: Some(OptionalValuePath::from(owned_value_path!("tls_peer"))),
            }));

            let server = SocketConfig::from(config)
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            let lines = vec!["one line".to_owned(), "another line".to_owned()];

            wait_for_tcp_and_release(guard, addr).await;
            send_lines_tls(
                addr,
                "localhost".into(),
                lines.into_iter(),
                std::path::Path::new(tls::TEST_PEM_CA_PATH),
                std::path::Path::new(tls::TEST_PEM_CLIENT_CRT_PATH),
                std::path::Path::new(tls::TEST_PEM_CLIENT_KEY_PATH),
            )
            .await
            .unwrap();

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "one line".into()
            );

            let tls_meta = objectmap!(
                "subject" => "CN=localhost,OU=Vector,O=Datadog,L=New York,ST=New York,C=US"
            );

            assert_eq!(event.as_log()["tls_peer"], tls_meta.clone().into(),);

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "another line".into()
            );

            assert_eq!(event.as_log()["tls_peer"], tls_meta.clone().into(),);
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_with_tls_vector_namespace() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();

            let mut config = TcpConfig::from_address(addr.into());
            config.set_tls(Some(TlsSourceConfig {
                tls_config: TlsEnableableConfig {
                    enabled: Some(true),
                    options: TlsConfig {
                        verify_certificate: Some(true),
                        crt_file: Some(tls::TEST_PEM_CRT_PATH.into()),
                        key_file: Some(tls::TEST_PEM_KEY_PATH.into()),
                        ca_file: Some(tls::TEST_PEM_CA_PATH.into()),
                        ..Default::default()
                    },
                },
                client_metadata_key: None,
            }));
            config.log_namespace = Some(true);

            let server = SocketConfig::from(config)
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(server);

            let lines = vec!["one line".to_owned(), "another line".to_owned()];

            wait_for_tcp_and_release(guard, addr).await;
            send_lines_tls(
                addr,
                "localhost".into(),
                lines.into_iter(),
                std::path::Path::new(tls::TEST_PEM_CA_PATH),
                std::path::Path::new(tls::TEST_PEM_CLIENT_CRT_PATH),
                std::path::Path::new(tls::TEST_PEM_CLIENT_KEY_PATH),
            )
            .await
            .unwrap();

            let event = rx.next().await.unwrap();
            let log = event.as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"one line".into());

            let tls_meta = objectmap!(
                "subject" => "CN=localhost,OU=Vector,O=Datadog,L=New York,ST=New York,C=US"
            );

            assert_eq!(
                event_meta
                    .get(path!(SocketConfig::NAME, "tls_client_metadata"))
                    .unwrap(),
                &value!(tls_meta.clone())
            );

            let event = rx.next().await.unwrap();
            let log = event.as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"another line".into());

            assert_eq!(
                event_meta
                    .get(path!(SocketConfig::NAME, "tls_client_metadata"))
                    .unwrap(),
                &value!(tls_meta.clone())
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tcp_shutdown_simple() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let source_id = ComponentKey::from("tcp_shutdown_simple");
            let (tx, mut rx) = SourceSender::new_test();
            let (guard, addr) = next_addr();
            let (cx, mut shutdown) = SourceContext::new_shutdown(&source_id, tx);

            // Start TCP Source
            let server = SocketConfig::from(TcpConfig::from_address(addr.into()))
                .build(cx)
                .await
                .unwrap();
            let source_handle = tokio::spawn(server);

            // Send data to Source.
            wait_for_tcp_and_release(guard, addr).await;
            send_lines(addr, vec!["test".to_owned()].into_iter())
                .await
                .unwrap();

            let event = rx.next().await.unwrap();
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );

            // Now signal to the Source to shut down.
            let deadline = Instant::now() + Duration::from_secs(10);
            let shutdown_complete = shutdown.shutdown_source(&source_id, deadline);
            let shutdown_success = shutdown_complete.await;
            assert!(shutdown_success);

            // Ensure source actually shut down successfully.
            _ = source_handle.await.unwrap();
        })
        .await;
    }

    // Intentionally not using assert_source_compliance here because this is a round-trip test which
    // means source and sink will both emit `EventsSent` , triggering multi-emission check.
    #[tokio::test]
    async fn tcp_shutdown_infinite_stream() {
        #[derive(Clone, Debug)]
        struct Serializer {
            bytes: Bytes,
        }
        impl tokio_util::codec::Encoder<Event> for Serializer {
            type Error = vector_lib::codecs::encoding::Error;

            fn encode(&mut self, _: Event, buffer: &mut BytesMut) -> Result<(), Self::Error> {
                buffer.put(self.bytes.as_ref());
                buffer.put_u8(b'\n');
                Ok(())
            }
        }

        // We create our TCP source with a larger-than-normal send buffer, which helps ensure that
        // the source doesn't block on sending the events downstream, otherwise if it was blocked on
        // doing so, it wouldn't be able to wake up and loop to see that it had been signalled to
        // shutdown.
        let (guard, addr) = next_addr();

        let (source_tx, source_rx) = SourceSender::new_test_sender_with_options(10_000, None);
        let source_key = ComponentKey::from("tcp_shutdown_infinite_stream");
        let (source_context, mut shutdown) = SourceContext::new_shutdown(&source_key, source_tx);

        let mut source_config = TcpConfig::from_address(addr.into());
        source_config.set_shutdown_timeout_secs(1);
        let source_task = SocketConfig::from(source_config)
            .build(source_context)
            .await
            .unwrap();

        // Spawn the source task and wait until we're sure it's listening:
        let source_handle = tokio::spawn(source_task);
        wait_for_tcp_and_release(guard, addr).await;

        // Now we create a TCP _sink_ which we'll feed with an infinite stream of events to ship to
        // our TCP source.  This will ensure that our TCP source is fully-loaded as we try to shut
        // it down, exercising the logic we have to ensure timely shutdown even under load:
        let message = random_string(512);
        let message_bytes = Bytes::from(message.clone());

        let sink_config = TcpSinkConfig::from_address(format!("localhost:{}", addr.port()));
        let encoder = Serializer {
            bytes: message_bytes,
        };
        let (sink, _healthcheck) = sink_config
            .build(Transformer::default(), encoder, None)
            .unwrap();

        tokio::spawn(async move {
            let input = stream::repeat_with(|| LogEvent::default().into()).boxed();
            sink.run(input).await.unwrap();
        });

        // Now with our sink running, feeding events to the source, collect 100 event arrays from
        // the source and make sure each event within them matches the single message we repeatedly
        // sent via the sink:
        let events = collect_n_limited(source_rx, 100)
            .await
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(100, events.len());

        let message_key = log_schema().message_key().unwrap().to_string();
        let expected_message = message.clone().into();
        for event in events.into_iter().flat_map(EventContainer::into_events) {
            assert_eq!(event.as_log()[message_key.as_str()], expected_message);
        }

        // Now trigger shutdown on the source and ensure that it shuts down before or at the
        // deadline, and make sure the source task actually finished as well:
        let shutdown_timeout_limit = Duration::from_secs(10);
        let deadline = Instant::now() + shutdown_timeout_limit;
        let shutdown_complete = shutdown.shutdown_source(&source_key, deadline);

        let shutdown_result = timeout(shutdown_timeout_limit, shutdown_complete).await;
        assert_eq!(shutdown_result, Ok(true));

        let source_result = source_handle.await.expect("source task should not panic");
        assert!(source_result.is_ok());
    }

    #[tokio::test]
    async fn tcp_connection_close_after_max_duration() {
        let (tx, _) = SourceSender::new_test();
        let (guard, addr) = next_addr();

        let mut source_config = TcpConfig::from_address(addr.into());
        source_config.set_max_connection_duration_secs(Some(1));
        let source_task = SocketConfig::from(source_config)
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();

        // Spawn the source task and wait until we're sure it's listening:
        drop(tokio::spawn(source_task));
        wait_for_tcp_and_release(guard, addr).await;

        let mut stream: TcpStream = TcpStream::connect(addr)
            .await
            .expect("stream should be able to connect");
        let start = Instant::now();

        let timeout = tokio::time::sleep(Duration::from_millis(1200));
        let mut buffer = [0u8; 10];

        tokio::select! {
             () = timeout => {
                 panic!("timed out waiting for stream to close")
             },
             read_result = stream.read(&mut buffer) => {
                 match read_result {
                    // read resulting with 0 bytes -> the connection was closed
                    Ok(0) => assert_relative_eq!(start.elapsed().as_secs_f64(), 1.0, epsilon = 0.3),
                    Ok(_) => panic!("unexpectedly read data from stream"),
                    Err(e) => panic!("{e:}")
                 }
             }
        }
    }

    #[tokio::test]
    async fn tcp_tls_handshake_timeout() {
        let (tx, _) = SourceSender::new_test();
        let (guard, addr) = next_addr();

        let mut config = TcpConfig::from_address(addr.into());
        config.set_tls(Some(TlsSourceConfig {
            tls_config: TlsEnableableConfig::test_config(),
            client_metadata_key: None,
        }));
        config.set_tls_handshake_timeout_secs(Some(NonZeroU64::new(1).unwrap()));

        let source_task = SocketConfig::from(config)
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();

        // Spawn the source task and wait until we're sure it's listening:
        drop(tokio::spawn(source_task));
        wait_for_tcp_and_release(guard, addr).await;

        // Open a plain TCP connection but deliberately never send a TLS
        // ClientHello, so the server's handshake never completes on its own.
        let mut stream: TcpStream = TcpStream::connect(addr)
            .await
            .expect("stream should be able to connect");
        let start = Instant::now();

        let bytes_read = timeout(Duration::from_secs(2), stream.read(&mut [0]))
            .await
            .expect("timed out waiting for stream to close")
            .expect("failed to read from stream");

        assert_eq!(bytes_read, 0, "unexpectedly read data from stream");
        assert_relative_eq!(start.elapsed().as_secs_f64(), 1.0, epsilon = 0.5);
    }

    //////// UDP TESTS ////////
    fn send_lines_udp(to: SocketAddr, lines: impl IntoIterator<Item = String>) -> UdpSocket {
        send_lines_udp_from(bind_unused_udp(), to, lines)
    }

    fn send_lines_udp_from(
        from: UdpSocket,
        to: SocketAddr,
        lines: impl IntoIterator<Item = String>,
    ) -> UdpSocket {
        send_packets_udp_from(from, to, lines.into_iter().map(Into::into))
    }

    fn send_packets_udp(to: SocketAddr, packets: impl IntoIterator<Item = Bytes>) -> UdpSocket {
        send_packets_udp_from(bind_unused_udp(), to, packets)
    }

    fn send_packets_udp_from(
        from: UdpSocket,
        to: SocketAddr,
        packets: impl IntoIterator<Item = Bytes>,
    ) -> UdpSocket {
        for packet in packets {
            assert_eq!(
                from.send_to(&packet, to)
                    .map_err(|error| panic!("{error:}"))
                    .ok()
                    .unwrap(),
                packet.len()
            );
            // Space things out slightly to try to avoid dropped packets
            thread::sleep(Duration::from_millis(1));
        }

        // Give packets some time to flow through
        thread::sleep(Duration::from_millis(10));

        // Done
        from
    }

    async fn init_udp_with_shutdown(
        sender: SourceSender,
        source_id: &ComponentKey,
        shutdown: &mut SourceShutdownCoordinator,
    ) -> (
        SocketAddr,
        JoinHandle<Result<(), crate::sources::SourceError>>,
    ) {
        let (shutdown_signal, _) = shutdown.register_source(source_id, false);
        init_udp_inner(sender, source_id, shutdown_signal, None, false).await
    }

    async fn init_udp(sender: SourceSender, use_log_namespace: bool) -> SocketAddr {
        init_udp_inner(
            sender,
            &ComponentKey::from("default"),
            ShutdownSignal::noop(),
            None,
            use_log_namespace,
        )
        .await
        .0
    }

    async fn init_udp_with_config(sender: SourceSender, config: UdpConfig) -> SocketAddr {
        init_udp_inner(
            sender,
            &ComponentKey::from("default"),
            ShutdownSignal::noop(),
            Some(config),
            false,
        )
        .await
        .0
    }

    async fn init_udp_inner(
        sender: SourceSender,
        source_key: &ComponentKey,
        shutdown_signal: ShutdownSignal,
        config: Option<UdpConfig>,
        use_vector_namespace: bool,
    ) -> (
        SocketAddr,
        JoinHandle<Result<(), crate::sources::SourceError>>,
    ) {
        let (guard, address, mut config) = if let Some(config) = config {
            match config.address() {
                SocketListenAddr::SocketAddr(addr) => (None, addr, config),
                SocketListenAddr::SystemdFd(_) => {
                    panic!("listen address should not be systemd FD offset in tests")
                }
            }
        } else {
            let (guard, address) = next_addr();
            (
                Some(guard),
                address,
                UdpConfig::from_address(address.into()),
            )
        };

        let config = if use_vector_namespace {
            config.set_log_namespace(Some(true));
            config
        } else {
            config
        };

        let server = build_udp_source(sender, source_key, shutdown_signal, config)
            .await
            .unwrap();
        let source_handle = tokio::spawn(server);

        // Wait for UDP to start listening
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        if let Some(guard) = guard {
            drop(guard);
        }

        (address, source_handle)
    }

    async fn build_udp_source(
        sender: SourceSender,
        source_key: &ComponentKey,
        shutdown_signal: ShutdownSignal,
        config: UdpConfig,
    ) -> crate::Result<crate::sources::Source> {
        SocketConfig::from(config)
            .build(SourceContext {
                key: source_key.clone(),
                globals: GlobalOptions::default(),
                enrichment_tables: TableRegistry::default(),
                shutdown: shutdown_signal,
                out: sender,
                proxy: ProxyConfig::default(),
                acknowledgements: false,
                schema: Options::default(),
                schema_definitions: HashMap::default(),
                extra_context: ExtraContext::default(),
                metrics_storage: MetricsStorage::default(),
            })
            .await
    }

    async fn init_udp_with_config_and_shutdown(
        sender: SourceSender,
        source_id: &ComponentKey,
        shutdown: &mut SourceShutdownCoordinator,
        config: UdpConfig,
    ) -> (
        SocketAddr,
        JoinHandle<Result<(), crate::sources::SourceError>>,
    ) {
        let (shutdown_signal, _) = shutdown.register_source(source_id, false);
        init_udp_inner(sender, source_id, shutdown_signal, Some(config), false).await
    }

    fn udp_config_with_receive_concurrency(
        address: SocketAddr,
        receive_concurrency: u64,
    ) -> UdpConfig {
        serde_json::from_value(json!({
            "address": address.to_string(),
            "receive_concurrency": receive_concurrency,
        }))
        .unwrap()
    }

    fn messages_of(events: &[Event]) -> Vec<String> {
        let mut messages: Vec<String> = events
            .iter()
            .map(|event| {
                // `Display` for `Value` quotes strings; this returns the bare text.
                event.as_log()[log_schema().message_key().unwrap().to_string()]
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        messages.sort_unstable();
        messages
    }

    #[tokio::test]
    async fn udp_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, false).await;

            send_lines_udp(address, vec!["test".to_string()]);
            let events = collect_n(rx, 1).await;

            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_message_preserves_newline() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, false).await;

            send_lines_udp(address, vec!["foo\nbar".to_string()]);
            let events = collect_n(rx, 1).await;

            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "foo\nbar".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_multiple_packets() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, false).await;

            send_lines_udp(address, vec!["test".to_string(), "test2".to_string()]);
            let events = collect_n(rx, 2).await;

            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                "test2".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_max_length() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let (_, address) = next_addr();
            let mut config = UdpConfig::from_address(address.into());
            config.max_length = 11;
            let address = init_udp_with_config(tx, config).await;

            send_lines_udp(
                address,
                vec![
                    "short line".to_string(),
                    "test with a long line".to_string(),
                    "a short un".to_string(),
                ],
            );

            let events = collect_n(rx, 2).await;
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "short line".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                "a short un".into()
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    /// This test only works on Unix.
    /// Unix truncates at `max_length` giving us the bytes to get the first n delimited messages.
    /// Windows will drop the entire packet if we exceed the `max_length` so we are unable to
    /// extract anything.
    async fn udp_max_length_delimited() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let (_, address) = next_addr();
            let mut config = UdpConfig::from_address(address.into());
            config.max_length = 10;
            config.framing = Some(
                CharacterDelimitedDecoderConfig {
                    character_delimited: CharacterDelimitedDecoderOptions::new(
                        vector_lib::serde::AsciiChar::new(','),
                        None,
                    ),
                }
                .into(),
            );
            let address = init_udp_with_config(tx, config).await;

            send_lines_udp(
                address,
                vec!["test with, long line".to_string(), "short one".to_string()],
            );

            let events = collect_n(rx, 2).await;
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test with".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                "short one".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_decodes_chunked_gelf_messages() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let (_, address) = next_addr();
            let mut config = UdpConfig::from_address(address.into());
            config.decoding = GelfDeserializerConfig::default().into();
            let address = init_udp_with_config(tx, config).await;
            let seed = 42;
            let mut rng = SmallRng::seed_from_u64(seed);
            let max_size = 300;
            let big_message = "This is a very large message".repeat(500);
            let another_big_message = "This is another very large message".repeat(500);
            let mut chunks = get_gelf_chunks(big_message.as_str(), max_size, &mut rng);
            let mut another_chunks =
                get_gelf_chunks(another_big_message.as_str(), max_size, &mut rng);
            chunks.append(&mut another_chunks);
            chunks.shuffle(&mut rng);

            send_packets_udp(address, chunks);

            let events = collect_n(rx, 2).await;
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                big_message.into()
            );
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                another_big_message.into()
            );
        })
        .await;
    }

    #[test]
    fn udp_receive_concurrency_defaults_to_one() {
        let address = "127.0.0.1:1234";
        let default: UdpConfig = serde_json::from_value(json!({ "address": address })).unwrap();
        let explicit: UdpConfig =
            serde_json::from_value(json!({ "address": address, "receive_concurrency": 4 }))
                .unwrap();

        assert_eq!(
            serde_json::to_value(default).unwrap()["receive_concurrency"],
            json!(1)
        );
        assert_eq!(
            serde_json::to_value(explicit).unwrap()["receive_concurrency"],
            json!(4)
        );
    }

    // `assert_source_compliance` relies on a thread-local recorder, which cannot see events
    // emitted by reader tasks on other runtime threads, so the multi-thread tests skip it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn udp_receive_concurrency_delivers_all_datagrams() {
        let (tx, rx) = SourceSender::new_test();
        let (_, address) = next_addr();
        let address =
            init_udp_with_config(tx, udp_config_with_receive_concurrency(address, 4)).await;

        let mut expected: Vec<String> = (0..64).map(|i| format!("message-{i}")).collect();
        send_lines_udp(address, expected.iter().cloned());
        expected.sort_unstable();

        let events = timeout(Duration::from_secs(10), collect_n(rx, expected.len()))
            .await
            .expect("timed out waiting for datagrams");
        assert_eq!(messages_of(&events), expected);
    }

    #[tokio::test]
    async fn udp_receive_concurrency_zero_is_rejected() {
        let (tx, _rx) = SourceSender::new_test();
        let (_, address) = next_addr();

        let error = build_udp_source(
            tx,
            &ComponentKey::from("default"),
            ShutdownSignal::noop(),
            udp_config_with_receive_concurrency(address, 0),
        )
        .await
        .err()
        .expect("receive_concurrency = 0 must be rejected");

        assert!(
            error
                .to_string()
                .contains("receive_concurrency must be at least 1"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn udp_receive_concurrency_decodes_chunked_gelf_messages() {
        let (tx, rx) = SourceSender::new_test();
        let (_, address) = next_addr();
        let mut config = udp_config_with_receive_concurrency(address, 4);
        config.decoding = GelfDeserializerConfig::default().into();
        let address = init_udp_with_config(tx, config).await;

        let mut rng = SmallRng::seed_from_u64(42);
        let mut chunks: Vec<Bytes> = Vec::new();
        let mut expected: Vec<String> = Vec::new();
        for i in 0..8 {
            let message = format!("chunked message {i} ").repeat(100);
            chunks.append(&mut get_gelf_chunks(&message, 300, &mut rng));
            expected.push(message);
        }
        chunks.shuffle(&mut rng);
        expected.sort_unstable();

        send_packets_udp(address, chunks);

        let events = timeout(Duration::from_secs(10), collect_n(rx, expected.len()))
            .await
            .expect("timed out waiting for chunked GELF messages");
        assert_eq!(messages_of(&events), expected);
    }

    #[tokio::test]
    async fn udp_receive_concurrency_shutdown() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let source_id = ComponentKey::from("udp_receive_concurrency_shutdown");
            let (_, address) = next_addr();

            let mut shutdown = SourceShutdownCoordinator::default();
            let (address, source_handle) = init_udp_with_config_and_shutdown(
                tx,
                &source_id,
                &mut shutdown,
                udp_config_with_receive_concurrency(address, 4),
            )
            .await;

            send_lines_udp(address, vec!["test".to_string()]);
            let events = timeout(Duration::from_secs(10), collect_n(rx, 1))
                .await
                .expect("timed out waiting for datagram");
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );

            let deadline = Instant::now() + Duration::from_secs(10);
            assert!(shutdown.shutdown_source(&source_id, deadline).await);
            source_handle.await.unwrap().unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn udp_it_includes_host() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, false).await;

            let from = send_lines_udp(address, vec!["test".to_string()]);
            let events = collect_n(rx, 1).await;

            assert_eq!(
                events[0].as_log()["host"],
                from.local_addr().unwrap().ip().to_string().into()
            );
            assert_eq!(
                events[0].as_log()["port"],
                from.local_addr().unwrap().port().into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_it_includes_vector_namespaced_fields() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, true).await;

            let from = send_lines_udp(address, vec!["test".to_string()]);
            let events = collect_n(rx, 1).await;
            let log = events[0].as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"test".into());
            assert_eq!(
                event_meta.get(path!("vector", "source_type")).unwrap(),
                &value!(SocketConfig::NAME)
            );
            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "host")).unwrap(),
                &value!(from.local_addr().unwrap().ip().to_string())
            );
            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "port")).unwrap(),
                &value!(from.local_addr().unwrap().port())
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_it_includes_source_type() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let address = init_udp(tx, false).await;

            _ = send_lines_udp(address, vec!["test".to_string()]);
            let events = collect_n(rx, 1).await;

            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_shutdown_simple() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let source_id = ComponentKey::from("udp_shutdown_simple");

            let mut shutdown = SourceShutdownCoordinator::default();
            let (address, source_handle) =
                init_udp_with_shutdown(tx, &source_id, &mut shutdown).await;

            send_lines_udp(address, vec!["test".to_string()]);
            let events = collect_n(rx, 1).await;

            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );

            // Now signal to the Source to shut down.
            let deadline = Instant::now() + Duration::from_secs(10);
            let shutdown_complete = shutdown.shutdown_source(&source_id, deadline);
            let shutdown_success = shutdown_complete.await;
            assert!(shutdown_success);

            // Ensure source actually shut down successfully.
            _ = source_handle.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn udp_shutdown_infinite_stream() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let source_id = ComponentKey::from("udp_shutdown_infinite_stream");

            let mut shutdown = SourceShutdownCoordinator::default();
            let (address, source_handle) =
                init_udp_with_shutdown(tx, &source_id, &mut shutdown).await;

            // Stream that keeps sending lines to the UDP source forever.
            let run_pump_atomic_sender = Arc::new(AtomicBool::new(true));
            let run_pump_atomic_receiver = Arc::clone(&run_pump_atomic_sender);
            let pump_handle = tokio::task::spawn_blocking(move || {
                send_lines_udp(
                    address,
                    std::iter::repeat("test".to_string())
                        .take_while(move |_| run_pump_atomic_receiver.load(Ordering::Relaxed)),
                );
            });

            // Important that 'rx' doesn't get dropped until the pump has finished sending items to it.
            let events = collect_n(rx, 100).await;
            assert_eq!(100, events.len());
            for event in events {
                assert_eq!(
                    event.as_log()[log_schema().message_key().unwrap().to_string()],
                    "test".into()
                );
            }

            let deadline = Instant::now() + Duration::from_secs(10);
            let shutdown_complete = shutdown.shutdown_source(&source_id, deadline);
            let shutdown_success = shutdown_complete.await;
            assert!(shutdown_success);

            // Ensure that the source has actually shut down.
            _ = source_handle.await.unwrap();

            // Stop the pump from sending lines forever.
            run_pump_atomic_sender.store(false, Ordering::Relaxed);
            assert!(pump_handle.await.is_ok());
        })
        .await;
    }

    #[tokio::test]
    async fn multicast_udp_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            // The socket address must be `IPADDR_ANY` (0.0.0.0) in order to receive multicast packets
            let (_guard, socket_address) = next_addr_any();
            let multicast_ip_address: Ipv4Addr = "224.0.0.2".parse().unwrap();
            let multicast_socket_address =
                SocketAddr::new(IpAddr::V4(multicast_ip_address), socket_address.port());
            let mut config = UdpConfig::from_address(socket_address.into());
            config.multicast_groups = vec![multicast_ip_address];
            // Use loopback as the multicast interface so local test packets are delivered
            // on all platforms. Without this, macOS joins on the default network interface
            // (e.g. en0) instead of loopback, and the sender's packets never arrive.
            config.multicast_interface = Some(Ipv4Addr::LOCALHOST);
            init_udp_with_config(tx, config).await;

            // Bind sender with loopback as the outgoing multicast interface so packets
            // route through lo, matching the interface the receiver joined on.
            send_lines_udp_from(
                bind_unused_udp_multicast(),
                multicast_socket_address,
                ["test".to_string()],
            );

            let event = rx.next().await.expect("must receive an event");
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn multiple_multicast_addresses_udp_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (_guard, socket_address) = next_addr_any();
            let multicast_ip_addresses = (2..12)
                .map(|i| format!("224.0.0.{i}").parse().unwrap())
                .collect::<Vec<Ipv4Addr>>();
            let multicast_ip_socket_addresses = multicast_ip_addresses
                .iter()
                .map(|ip_address| SocketAddr::new(IpAddr::V4(*ip_address), socket_address.port()))
                .collect::<Vec<SocketAddr>>();
            let mut config = UdpConfig::from_address(socket_address.into());
            config.multicast_groups = multicast_ip_addresses;
            config.multicast_interface = Some(Ipv4Addr::LOCALHOST);
            init_udp_with_config(tx, config).await;

            let mut from = bind_unused_udp_multicast();
            for multicast_ip_socket_address in multicast_ip_socket_addresses {
                from = send_lines_udp_from(
                    from,
                    multicast_ip_socket_address,
                    [multicast_ip_socket_address.to_string()],
                );

                let event = rx.next().await.expect("must receive an event");
                assert_eq!(
                    event.as_log()[log_schema().message_key().unwrap().to_string()],
                    multicast_ip_socket_address.to_string().into()
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn multicast_and_unicast_udp_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, mut rx) = SourceSender::new_test();
            let (_guard, socket_address) = next_addr_any();
            let multicast_ip_address: Ipv4Addr = "224.0.0.2".parse().unwrap();
            let multicast_socket_address =
                SocketAddr::new(IpAddr::V4(multicast_ip_address), socket_address.port());
            let mut config = UdpConfig::from_address(socket_address.into());
            config.multicast_groups = vec![multicast_ip_address];
            config.multicast_interface = Some(Ipv4Addr::LOCALHOST);
            init_udp_with_config(tx, config).await;

            // Send packet to multicast address using loopback as the outgoing interface
            // so it routes through lo, matching the interface the receiver joined on.
            let _ = send_lines_udp_from(
                bind_unused_udp_multicast(),
                multicast_socket_address,
                ["test".to_string()],
            );
            let event = rx.next().await.expect("must receive an event");
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );

            // Windows does not support connecting to `0.0.0.0`,
            // therefore we connect to `127.0.0.1` instead (the socket is listening at `0.0.0.0`)
            let to = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), socket_address.port());
            // Send packet to unicast address
            // Use a fresh socket - on macOS, a socket bound to 0.0.0.0 that sends to multicast
            // cannot subsequently send unicast packets that the listener receives
            send_lines_udp_from(bind_unused_udp(), to, ["test".to_string()]);
            let event = rx.next().await.expect("must receive an event");
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn udp_invalid_multicast_group() {
        assert_source_error(&COMPONENT_ERROR_TAGS, async {
            let (tx, _rx) = SourceSender::new_test();
            let (_, socket_address) = next_addr_any();
            let invalid_multicast_ip_address: Ipv4Addr = "192.168.0.3".parse().unwrap();
            let mut config = UdpConfig::from_address(socket_address.into());
            config.multicast_groups = vec![invalid_multicast_ip_address];
            init_udp_with_config(tx, config).await;
        })
        .await;
    }

    ////////////// UNIX TEST LIBS //////////////

    #[cfg(unix)]
    async fn init_unix(sender: SourceSender, stream: bool, use_vector_namespace: bool) -> PathBuf {
        init_unix_inner(sender, stream, use_vector_namespace, None).await
    }

    #[cfg(unix)]
    async fn init_unix_with_config(
        sender: SourceSender,
        stream: bool,
        use_vector_namespace: bool,
        config: UnixConfig,
    ) -> PathBuf {
        init_unix_inner(sender, stream, use_vector_namespace, Some(config)).await
    }

    #[cfg(unix)]
    async fn init_unix_inner(
        sender: SourceSender,
        stream: bool,
        use_vector_namespace: bool,
        config: Option<UnixConfig>,
    ) -> PathBuf {
        let mut config = config.unwrap_or_else(|| {
            UnixConfig::new(tempfile::tempdir().unwrap().keep().join("unix_test"))
        });

        let in_path = config.path.clone();

        if use_vector_namespace {
            config.log_namespace = Some(true);
        }

        let mode = if stream {
            Mode::UnixStream(config.into())
        } else {
            Mode::UnixDatagram(config.into())
        };

        let server = SocketConfig { mode }
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap();
        tokio::spawn(server);

        // Wait for server to accept traffic
        while if stream {
            std::os::unix::net::UnixStream::connect(&in_path).is_err()
        } else {
            let socket = std::os::unix::net::UnixDatagram::unbound().unwrap();
            socket.connect(&in_path).is_err()
        } {
            yield_now().await;
        }

        in_path
    }

    #[cfg(unix)]
    async fn unix_send_lines(stream: bool, path: PathBuf, lines: &[&str]) {
        if stream {
            send_lines_unix_stream(path, lines).await;
        } else {
            send_lines_unix_datagram(path, lines).await;
        }
    }

    #[cfg(unix)]
    async fn unix_message(
        message: &str,
        stream: bool,
        use_vector_namespace: bool,
    ) -> (PathBuf, impl Stream<Item = Event> + use<>) {
        let (tx, rx) = SourceSender::new_test();
        let path = init_unix(tx, stream, use_vector_namespace).await;
        let path_clone = path.clone();

        unix_send_lines(stream, path, &[message]).await;

        (path_clone, rx)
    }

    #[cfg(unix)]
    async fn unix_multiple_packets(stream: bool) {
        let (tx, rx) = SourceSender::new_test();
        let path = init_unix(tx, stream, false).await;

        unix_send_lines(stream, path, &["test", "test2"]).await;
        let events = collect_n(rx, 2).await;

        assert_eq!(2, events.len());
        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "test".into()
        );
        assert_eq!(
            events[1].as_log()[log_schema().message_key().unwrap().to_string()],
            "test2".into()
        );
    }

    #[cfg(unix)]
    fn parses_unix_config(mode: &str) -> SocketConfig {
        serde_yaml::from_str::<SocketConfig>(&format!(
            "mode: \"{mode}\"\npath: \"/does/not/exist\""
        ))
        .unwrap()
    }

    #[cfg(unix)]
    fn parses_unix_config_file_mode(mode: &str) -> SocketConfig {
        serde_yaml::from_str::<SocketConfig>(&format!(
            "mode: \"{mode}\"\npath: \"/does/not/exist\"\nsocket_file_mode: 511"
        ))
        .unwrap()
    }

    ////////////// UNIX DATAGRAM TESTS //////////////
    #[cfg(unix)]
    async fn send_lines_unix_datagram(path: PathBuf, lines: &[&str]) {
        let packets = lines.iter().map(|line| Bytes::from(line.to_string()));
        send_packets_unix_datagram(path, packets).await;
    }

    #[cfg(unix)]
    async fn send_packets_unix_datagram(path: PathBuf, packets: impl IntoIterator<Item = Bytes>) {
        let socket = UnixDatagram::unbound().unwrap();
        socket.connect(path).unwrap();

        for packet in packets {
            socket.send(&packet).await.unwrap();
        }
        socket.shutdown(std::net::Shutdown::Both).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("test", false, false).await;
            let events = collect_n(rx, 1).await;

            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
            assert_eq!(events[0].as_log()["host"], UNNAMED_SOCKET_HOST.into());
        })
        .await;
    }

    #[ignore = "Manual fixture for comparing bound and unbound Unix datagram sockets"]
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_socket_test() {
        // This test is useful for testing the behavior of datagram
        // sockets.

        use tempfile::tempdir;
        use tokio::net::UnixDatagram;

        let tmp = tempdir().unwrap();

        let tx_path = tmp.path().join("tx");

        // Switch this var between "bound" and "unbound" to test
        // different types of socket behavior.
        let tx_type = "bound";

        let tx = if tx_type == "bound" {
            UnixDatagram::bind(&tx_path).unwrap()
        } else {
            UnixDatagram::unbound().unwrap()
        };

        // The following debug statements showcase some useful info:
        // dbg!(tx.local_addr().unwrap());
        // dbg!(std::os::unix::prelude::AsRawFd::as_raw_fd(&tx));

        // Create another, bound socket
        let rx_path = tmp.path().join("rx");
        let rx = UnixDatagram::bind(&rx_path).unwrap();

        // Connect to the bound socket
        tx.connect(&rx_path).unwrap();

        // Send to the bound socket
        let bytes = b"hello world";
        tx.send(bytes).await.unwrap();

        let mut buf = vec![0u8; 24];
        let (size, _) = rx.recv_from(&mut buf).await.unwrap();

        let dgram = &buf[..size];
        assert_eq!(dgram, bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_chunked_gelf_messages() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (tx, rx) = SourceSender::new_test();
            let in_path = tempfile::tempdir().unwrap().keep().join("unix_test");
            let mut config = UnixConfig::new(in_path.clone());
            config.decoding = GelfDeserializerConfig::default().into();
            let path = init_unix_with_config(tx, false, false, config).await;
            let seed = 42;
            let mut rng = SmallRng::seed_from_u64(seed);
            let max_size = 20;
            let big_message = "This is a very large message".repeat(5);
            let another_big_message = "This is another very large message".repeat(5);
            let mut chunks = get_gelf_chunks(big_message.as_str(), max_size, &mut rng);
            let mut another_chunks =
                get_gelf_chunks(another_big_message.as_str(), max_size, &mut rng);
            chunks.append(&mut another_chunks);
            chunks.shuffle(&mut rng);

            send_packets_unix_datagram(path, chunks).await;

            let events = collect_n(rx, 2).await;
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                big_message.into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                another_big_message.into()
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_message_with_vector_namespace() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("test", false, true).await;
            let events = collect_n(rx, 1).await;
            let log = events[0].as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"test".into());
            assert_eq!(events.len(), 1);

            assert_eq!(
                event_meta.get(path!("vector", "source_type")).unwrap(),
                &value!(SocketConfig::NAME)
            );

            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "host")).unwrap(),
                &value!(UNNAMED_SOCKET_HOST)
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_message_preserves_newline() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("foo\nbar", false, false).await;
            let events = collect_n(rx, 1).await;

            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "foo\nbar".into()
            );
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_multiple_packets() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            unix_multiple_packets(false).await;
        })
        .await;
    }

    #[cfg(unix)]
    #[test]
    fn parses_unix_datagram_config() {
        let config = parses_unix_config("unix_datagram");
        assert!(matches!(config.mode, Mode::UnixDatagram { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn parses_unix_datagram_perms() {
        let config = parses_unix_config_file_mode("unix_datagram");
        assert!(matches!(config.mode, Mode::UnixDatagram { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_datagram_permissions() {
        let in_path = tempfile::tempdir().unwrap().keep().join("unix_test");
        let (tx, _) = SourceSender::new_test();

        let mut config = UnixConfig::new(in_path.clone());
        config.socket_file_mode = Some(0o555);
        let mode = Mode::UnixDatagram(config.into());
        let server = SocketConfig { mode }
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);

        wait_for(|| {
            match std::fs::metadata(&in_path) {
                Ok(meta) => {
                    match meta.permissions().mode() {
                        // S_IFSOCK   0140000   socket
                        0o140_555 => ready(true),
                        _ => ready(false),
                    }
                }
                Err(_) => ready(false),
            }
        })
        .await;
    }

    ////////////// UNIX STREAM TESTS //////////////
    #[cfg(unix)]
    async fn send_lines_unix_stream(path: PathBuf, lines: &[&str]) {
        let socket = UnixStream::connect(path).await.unwrap();
        let mut sink = FramedWrite::new(socket, LinesCodec::new());

        let lines = lines.iter().map(|s| Ok(s.to_string()));
        let lines = lines.collect::<Vec<_>>();
        sink.send_all(&mut stream::iter(lines)).await.unwrap();

        let mut socket = sink.into_inner();
        socket.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_message() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("test", true, false).await;
            let events = collect_n(rx, 1).await;

            assert_eq!(1, events.len());
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "test".into()
            );
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_message_with_vector_namespace() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("test", true, true).await;
            let events = collect_n(rx, 1).await;
            let log = events[0].as_log();
            let event_meta = log.metadata().value();

            assert_eq!(log.value(), &"test".into());
            assert_eq!(1, events.len());
            assert_eq!(
                event_meta.get(path!("vector", "source_type")).unwrap(),
                &value!(SocketConfig::NAME)
            );
            assert_eq!(
                event_meta.get(path!(SocketConfig::NAME, "host")).unwrap(),
                &value!(UNNAMED_SOCKET_HOST)
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_message_splits_on_newline() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            let (_, rx) = unix_message("foo\nbar", true, false).await;
            let events = collect_n(rx, 2).await;

            assert_eq!(events.len(), 2);
            assert_eq!(
                events[0].as_log()[log_schema().message_key().unwrap().to_string()],
                "foo".into()
            );
            assert_eq!(
                events[0].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().message_key().unwrap().to_string()],
                "bar".into()
            );
            assert_eq!(
                events[1].as_log()[log_schema().source_type_key().unwrap().to_string()],
                "socket".into()
            );
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_multiple_packets() {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
            unix_multiple_packets(true).await;
        })
        .await;
    }

    #[cfg(unix)]
    #[test]
    fn parses_new_unix_stream_config() {
        let config = parses_unix_config("unix_stream");
        assert!(matches!(config.mode, Mode::UnixStream { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn parses_new_unix_datagram_perms() {
        let config = parses_unix_config_file_mode("unix_stream");
        assert!(matches!(config.mode, Mode::UnixStream { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn parses_old_unix_stream_config() {
        let config = parses_unix_config("unix");
        assert!(matches!(config.mode, Mode::UnixStream { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stream_permissions() {
        let in_path = tempfile::tempdir().unwrap().keep().join("unix_test");
        let (tx, _) = SourceSender::new_test();

        let mut config = UnixConfig::new(in_path.clone());
        config.socket_file_mode = Some(0o421);
        let mode = Mode::UnixStream(config.into());
        let server = SocketConfig { mode }
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(server);

        wait_for(|| {
            match std::fs::metadata(&in_path) {
                Ok(meta) => {
                    match meta.permissions().mode() {
                        // S_IFSOCK   0140000   socket
                        0o140_421 => ready(true),
                        _ => ready(false),
                    }
                }
                Err(_) => ready(false),
            }
        })
        .await;
    }
}
