use vector_lib::{
    codecs::{
        TextSerializerConfig,
        encoding::{Framer, FramingConfig},
    },
    configurable::configurable_component,
};

#[cfg(not(windows))]
use crate::sinks::util::unix::UnixSinkConfig;
use crate::{
    codecs::{Encoder, EncodingConfig, EncodingConfigWithFraming, SinkType, Transformer},
    config::{
        AcknowledgementsConfig, GenerateConfig, Input, SinkConfig, SinkContext, ValidatedSink,
    },
    sinks::util::{tcp::TcpSinkConfig, udp::UdpSinkConfig},
};

/// Configuration for the `socket` sink.
#[configurable_component(sink("socket", "Deliver logs to a remote socket endpoint."))]
#[derive(Clone, Debug)]
pub struct SocketSinkConfig {
    #[serde(flatten)]
    pub mode: Mode,

    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,
}

/// Socket mode.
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

    /// Send over a Unix domain socket (UDS), in datagram mode.
    /// Unavailable on macOS, due to send(2)'s apparent non-blocking behavior,
    /// resulting in ENOBUFS errors which we currently don't handle.
    UnixDatagram(UnixMode),
}

/// TCP configuration.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct TcpMode {
    #[serde(flatten)]
    config: TcpSinkConfig,

    #[serde(flatten)]
    encoding: EncodingConfigWithFraming,
}

/// UDP configuration.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct UdpMode {
    #[serde(flatten)]
    config: UdpSinkConfig,

    encoding: EncodingConfig,
}

/// Unix Domain Socket configuration.
#[configurable_component]
#[derive(Clone, Debug)]
pub struct UnixMode {
    #[serde(flatten)]
    config: UnixSinkConfig,

    #[serde(flatten)]
    encoding: EncodingConfigWithFraming,
}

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

impl GenerateConfig for SocketSinkConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {
            r#"address: "92.12.333.224:5000"
            mode: tcp
            encoding:
              codec: json"#,
        })
        .unwrap()
    }
}

impl SocketSinkConfig {
    #[must_use]
    pub const fn new(mode: Mode, acknowledgements: AcknowledgementsConfig) -> Self {
        SocketSinkConfig {
            mode,
            acknowledgements,
        }
    }

    #[must_use]
    pub fn make_basic_tcp_config(
        address: String,
        acknowledgements: AcknowledgementsConfig,
    ) -> Self {
        Self::new(
            Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address(address),
                encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            }),
            acknowledgements,
        )
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "socket")]
impl SinkConfig for SocketSinkConfig {
    fn input(&self) -> Input {
        let encoder_input_type = match &self.mode {
            Mode::Tcp(TcpMode { encoding, .. })
            | Mode::UnixStream(UnixMode { encoding, .. })
            | Mode::UnixDatagram(UnixMode { encoding, .. }) => encoding.config().1.input_type(),
            Mode::Udp(UdpMode { encoding, .. }) => encoding.config().input_type(),
        };
        Input::new(encoder_input_type)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub enum ValidatedSocket {
    Tcp {
        host: String,
        port: u16,
        transformer: Transformer,
    },
    Udp {
        transformer: Transformer,
    },
    #[cfg(unix)]
    UnixStream {
        transformer: Transformer,
    },
    #[cfg(unix)]
    UnixDatagram {
        transformer: Transformer,
    },
}

#[async_trait::async_trait]
impl ValidatedSink for SocketSinkConfig {
    type Validated = ValidatedSocket;

    fn validate(&self) -> crate::Result<ValidatedSocket> {
        match &self.mode {
            Mode::Tcp(TcpMode { config, encoding }) => {
                let (host, port) = config.parse_address()?;
                encoding.validate()?;
                let transformer = encoding.transformer();
                Ok(ValidatedSocket::Tcp {
                    host,
                    port,
                    transformer,
                })
            }
            Mode::Udp(UdpMode { config, encoding }) => {
                // Mirror the pure host/port check from `UdpSinkConfig::build`
                // so malformed addresses are rejected here instead.
                config.parse_address()?;
                encoding.validate()?;
                let transformer = encoding.transformer();
                Ok(ValidatedSocket::Udp { transformer })
            }
            #[cfg(unix)]
            Mode::UnixStream(UnixMode { encoding, .. }) => {
                encoding.validate()?;
                let transformer = encoding.transformer();
                Ok(ValidatedSocket::UnixStream { transformer })
            }
            #[allow(unused)]
            #[cfg(unix)]
            Mode::UnixDatagram(UnixMode { encoding, .. }) => {
                cfg_if! {
                    if #[cfg(not(target_os = "macos"))] {
                        encoding.validate()?;
                        let transformer = encoding.transformer();
                        Ok(ValidatedSocket::UnixDatagram { transformer })
                    }
                    else {
                        Err("UnixDatagram is not available on macOS platforms.".into())
                    }
                }
            }
            #[cfg(not(unix))]
            Mode::UnixStream(_) | Mode::UnixDatagram(_) => {
                Err("Unix modes are supported only on Unix platforms.".into())
            }
        }
    }

    async fn build(
        &self,
        validated: &ValidatedSocket,
        cx: SinkContext,
    ) -> crate::Result<(super::VectorSink, super::Healthcheck)> {
        match (validated, &self.mode) {
            (
                ValidatedSocket::Tcp {
                    host,
                    port,
                    transformer,
                },
                Mode::Tcp(TcpMode { config, encoding }),
            ) => {
                let (framer, serializer) = encoding.build(SinkType::StreamBased)?;
                let encoder = Encoder::<Framer>::new(framer, serializer);
                config.build_with_address(
                    host.clone(),
                    *port,
                    transformer.clone(),
                    encoder,
                    cx.input_detach,
                )
            }
            (ValidatedSocket::Udp { transformer }, Mode::Udp(UdpMode { config, encoding })) => {
                let serializer = encoding.build()?;
                let encoder = Encoder::<()>::new(serializer.clone());
                let chunker = serializer.chunker();
                config.build(transformer.clone(), encoder, chunker)
            }
            #[cfg(unix)]
            (
                ValidatedSocket::UnixStream { transformer },
                Mode::UnixStream(UnixMode { config, encoding }),
            ) => {
                let (framer, serializer) = encoding.build(SinkType::StreamBased)?;
                let encoder = Encoder::<Framer>::new(framer, serializer);
                config.build(
                    transformer.clone(),
                    encoder,
                    super::util::service::net::UnixMode::Stream,
                    cx.input_detach,
                )
            }
            #[allow(unused)]
            #[cfg(unix)]
            (
                ValidatedSocket::UnixDatagram { transformer },
                Mode::UnixDatagram(UnixMode { config, encoding }),
            ) => {
                cfg_if! {
                    if #[cfg(not(target_os = "macos"))] {
                        let (framer, serializer) = encoding.build(SinkType::StreamBased)?;
                        let encoder = Encoder::<Framer>::new(framer, serializer);
                        config.build(
                            transformer.clone(),
                            encoder,
                            super::util::service::net::UnixMode::Datagram,
                            cx.input_detach,
                        )
                    }
                    else {
                        Err("UnixDatagram is not available on macOS platforms.".into())
                    }
                }
            }
            #[cfg(not(unix))]
            (_, Mode::UnixStream(_)) | (_, Mode::UnixDatagram(_)) => {
                Err("Unix modes are supported only on Unix platforms.".into())
            }
            _ => unreachable!("validated state does not match config mode"),
        }
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashSet,
        future::ready,
        net::{SocketAddr, UdpSocket},
    };

    #[cfg(target_os = "windows")]
    use cfg_if::cfg_if;
    use futures::stream::StreamExt;
    use futures_util::stream;
    use serde_json::Value;
    #[cfg(unix)]
    use tokio::net::UnixListener;
    use tokio::{
        net::TcpListener,
        time::{Duration, sleep, timeout},
    };
    use tokio_stream::wrappers::TcpListenerStream;
    use tokio_util::codec::{FramedRead, LinesCodec};
    use vector_lib::codecs::JsonSerializerConfig;

    use super::*;
    cfg_if! { if #[cfg(unix)] {
        use vector_lib::codecs::NativeJsonSerializerConfig;
        use crate::test_util::random_metrics_with_stream;
        use std::path::PathBuf;
    } }
    #[cfg(all(unix, not(target_os = "macos")))]
    use std::os::unix::net::UnixDatagram;

    use crate::{
        config::{SinkContext, ValidatedSink},
        event::{Event, LogEvent},
        test_util::{
            CountReceiver,
            addr::{next_addr, next_addr_v6},
            components::{SINK_TAGS, assert_sink_compliance, run_and_assert_sink_compliance},
            generate_lines_with_stream, random_lines_with_stream, trace_init,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SocketSinkConfig>();
    }

    #[test]
    fn validate_produces_usable_state() {
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address("127.0.0.1:5000".to_string()),
                encoding: (None::<FramingConfig>, JsonSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let validated = config.validate().expect("validation should succeed");
        assert!(matches!(validated, ValidatedSocket::Tcp { .. }));
    }

    #[test]
    fn validate_rejects_invalid_tcp_address() {
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address("not a valid address".to_string()),
                encoding: (None::<FramingConfig>, JsonSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        assert!(
            config.validate().is_err(),
            "a malformed TCP address should fail validation"
        );
    }

    #[test]
    fn validate_rejects_tcp_address_without_port() {
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address("127.0.0.1".to_string()),
                encoding: (None::<FramingConfig>, JsonSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        assert!(
            config.validate().is_err(),
            "a TCP address without a port should fail validation"
        );
    }

    #[test]
    fn validate_rejects_invalid_udp_address() {
        let config = SocketSinkConfig {
            mode: Mode::Udp(UdpMode {
                config: UdpSinkConfig::from_address("not a valid address".to_string()),
                encoding: JsonSerializerConfig::default().into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        assert!(
            config.validate().is_err(),
            "a malformed UDP address should fail validation"
        );
    }

    #[test]
    fn validate_rejects_udp_address_without_port() {
        let config = SocketSinkConfig {
            mode: Mode::Udp(UdpMode {
                config: UdpSinkConfig::from_address("127.0.0.1".to_string()),
                encoding: JsonSerializerConfig::default().into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        assert!(
            config.validate().is_err(),
            "a UDP address without a port should fail validation"
        );
    }

    #[test]
    fn validate_accepts_valid_udp_address() {
        let config = SocketSinkConfig {
            mode: Mode::Udp(UdpMode {
                config: UdpSinkConfig::from_address("127.0.0.1:5000".to_string()),
                encoding: JsonSerializerConfig::default().into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        config
            .validate()
            .expect("a valid UDP address should validate");
    }

    enum DatagramSocket {
        Udp(UdpSocket),
        #[cfg(all(unix, not(target_os = "macos")))]
        Unix(UnixDatagram),
    }

    enum DatagramSocketAddr {
        Udp(SocketAddr),
        #[cfg(all(unix, not(target_os = "macos")))]
        Unix(PathBuf),
    }

    async fn test_datagram(datagram_addr: DatagramSocketAddr) {
        let receiver = match &datagram_addr {
            DatagramSocketAddr::Udp(addr) => DatagramSocket::Udp(UdpSocket::bind(addr).unwrap()),
            #[cfg(all(unix, not(target_os = "macos")))]
            DatagramSocketAddr::Unix(path) => {
                DatagramSocket::Unix(UnixDatagram::bind(path).unwrap())
            }
        };

        let config = SocketSinkConfig {
            mode: match &datagram_addr {
                DatagramSocketAddr::Udp(addr) => Mode::Udp(UdpMode {
                    config: UdpSinkConfig::from_address(addr.to_string()),
                    encoding: JsonSerializerConfig::default().into(),
                }),
                #[cfg(all(unix, not(target_os = "macos")))]
                DatagramSocketAddr::Unix(path) => Mode::UnixDatagram(UnixMode {
                    config: UnixSinkConfig::new(path.clone()),
                    encoding: (None::<FramingConfig>, JsonSerializerConfig::default()).into(),
                }),
            },
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let context = SinkContext::default();
        assert_sink_compliance(&SINK_TAGS, async move {
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

            let event = Event::Log(LogEvent::from("raw log line"));
            sink.run(stream::once(ready(event.into()))).await
        })
        .await
        .expect("Running sink failed");

        let mut buf = [0; 256];
        let size = match &receiver {
            DatagramSocket::Udp(sock) => {
                sock.recv_from(&mut buf).expect("Did not receive message").0
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            DatagramSocket::Unix(sock) => sock.recv(&mut buf).expect("Did not receive message"),
        };

        let packet = String::from_utf8(buf[..size].to_vec()).expect("Invalid data received");
        let data = serde_json::from_str::<Value>(&packet).expect("Invalid JSON received");
        let data = data.as_object().expect("Not a JSON object");
        assert!(data.get("timestamp").is_some());
        let message = data.get("message").expect("No message in JSON");
        assert_eq!(message, &Value::String("raw log line".into()));
    }

    #[tokio::test]
    async fn udp_ipv4() {
        trace_init();

        let (_guard, addr) = next_addr();
        test_datagram(DatagramSocketAddr::Udp(addr)).await;
    }

    #[tokio::test]
    async fn udp_ipv6() {
        trace_init();

        let (_guard, addr) = next_addr_v6();
        test_datagram(DatagramSocketAddr::Udp(addr)).await;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn unix_datagram() {
        trace_init();

        test_datagram(DatagramSocketAddr::Unix(temp_uds_path(
            "unix_datagram_socket_test",
        )))
        .await;
    }

    #[tokio::test]
    async fn tcp_stream() {
        trace_init();

        let (_guard, addr) = next_addr();
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::from_address(addr.to_string()),
                encoding: (None::<FramingConfig>, JsonSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let mut receiver = CountReceiver::receive_lines(addr);

        let (lines, events) = random_lines_with_stream(10, 100, None);

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

            sink.run(events).await
        })
        .await
        .expect("Running sink failed");

        // Wait for output to connect
        receiver.connected().await;

        let output = receiver.await;
        assert_eq!(lines.len(), output.len());
        for (source, received) in lines.iter().zip(output) {
            let json = serde_json::from_str::<Value>(&received).expect("Invalid JSON");
            let message = json.get("message").unwrap().as_str().unwrap();
            assert_eq!(source, message);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metrics_socket() {
        trace_init();

        let out_path = temp_uds_path("unix_socket_test");
        let mut receiver = CountReceiver::receive_lines_unix(out_path.clone());

        let config = SocketSinkConfig {
            mode: Mode::UnixStream(UnixMode {
                config: UnixSinkConfig::new(out_path),
                encoding: (None::<FramingConfig>, NativeJsonSerializerConfig).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let (expected, events) = random_metrics_with_stream(10, None, None);

        assert_sink_compliance(&SINK_TAGS, async move {
            let context = SinkContext::default();
            let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

            sink.run(events).await
        })
        .await
        .expect("Running sink failed");

        // Wait for output to connect
        receiver.connected().await;

        let output = receiver.await;
        assert_eq!(expected.len(), output.len());
        for (source, received) in expected.iter().zip(output) {
            let json = serde_json::from_str::<Value>(&received).expect("Invalid JSON");
            let metric = json.pointer("/event/metric").unwrap();
            let metric_name = metric.get("name").unwrap().as_str().unwrap();
            assert_eq!(source.as_metric().name(), metric_name);
        }
    }

    // This is a test that checks that we properly receive all events in the
    // case of a proper server side write side shutdown.
    //
    // This test basically sends 10 events, shuts down the server and forces a
    // reconnect. It then forces another 10 events through and we should get a
    // total of 20 events.
    //
    // If this test hangs that means somewhere we are not collecting the correct
    // events.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "Shortening this reconnect test is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn tcp_stream_detects_disconnect() {
        use std::{
            pin::Pin,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            task::Poll,
        };

        use futures::{FutureExt, SinkExt, StreamExt, channel::mpsc};
        use tokio::{
            io::{AsyncRead, AsyncWriteExt, ReadBuf},
            net::TcpStream,
            task::yield_now,
            time::{Duration, interval},
        };
        use tokio_stream::wrappers::IntervalStream;

        use crate::{
            event::EventArray,
            tls::{self, MaybeTlsIncomingStream, MaybeTlsSettings, TlsConfig, TlsEnableableConfig},
        };

        trace_init();

        let (_guard, addr) = next_addr();
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                config: TcpSinkConfig::new(
                    addr.to_string(),
                    None,
                    Some(TlsEnableableConfig {
                        enabled: Some(true),
                        options: TlsConfig {
                            verify_certificate: Some(false),
                            verify_hostname: Some(false),
                            ca_file: Some(tls::TEST_PEM_CRT_PATH.into()),
                            ..Default::default()
                        },
                    }),
                    None,
                ),
                encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };
        let context = SinkContext::default();
        let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();
        let (mut sender, receiver) = mpsc::channel::<Option<EventArray>>(0);
        let jh1 = tokio::spawn(async move {
            let stream = receiver
                .take_while(|event| ready(event.is_some()))
                .map(|event| event.unwrap())
                .boxed();
            run_and_assert_sink_compliance(sink, stream, &SINK_TAGS).await;
        });

        let msg_counter = Arc::new(AtomicUsize::new(0));
        let msg_counter1 = Arc::clone(&msg_counter);
        let conn_counter = Arc::new(AtomicUsize::new(0));
        let conn_counter1 = Arc::clone(&conn_counter);

        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let mut close_rx = Some(close_rx.map(|x| x.unwrap()));

        let config = Some(TlsEnableableConfig::test_config());

        // Only accept two connections.
        let jh2 = tokio::spawn(async move {
            let tls = MaybeTlsSettings::from_config(config.as_ref(), true).unwrap();
            let listener = tls.bind(&addr).await.unwrap();
            listener
                .accept_stream()
                .take(2)
                .for_each(|connection| {
                    let mut close_rx = close_rx.take();

                    conn_counter1.fetch_add(1, Ordering::SeqCst);
                    let msg_counter1 = Arc::clone(&msg_counter1);

                    let mut stream: MaybeTlsIncomingStream<TcpStream> = connection.unwrap();

                    std::future::poll_fn(move |cx| {
                        loop {
                            if let Some(fut) = close_rx.as_mut()
                                && let Poll::Ready(()) = fut.poll_unpin(cx)
                            {
                                stream
                                    .get_mut()
                                    .unwrap()
                                    .shutdown()
                                    .now_or_never()
                                    .unwrap()
                                    .unwrap();
                                close_rx = None;
                            }

                            // Count newlines per read so coalesced TLS/TCP reads still match one
                            // increment per text line.
                            let mut buf = [0u8; 256];
                            let mut buf = ReadBuf::new(&mut buf);
                            return match Pin::new(&mut stream).poll_read(cx, &mut buf) {
                                Poll::Ready(Ok(())) => {
                                    if buf.filled().is_empty() {
                                        Poll::Ready(())
                                    } else {
                                        #[allow(
                                            clippy::naive_bytecount,
                                            reason = "Test reads are small; not worth a dependency."
                                        )]
                                        let lines =
                                            buf.filled().iter().filter(|&&b| b == b'\n').count();
                                        msg_counter1.fetch_add(lines, Ordering::SeqCst);
                                        continue;
                                    }
                                }
                                Poll::Ready(Err(error)) => panic!("{error}"),
                                Poll::Pending => Poll::Pending,
                            };
                        }
                    })
                })
                .await;
        });

        let (_, mut events) = random_lines_with_stream(10, 10, None);
        while let Some(event) = events.next().await {
            sender.send(Some(event)).await.unwrap();
        }

        // Loop and check for 10 events, we should always get 10 events. Once,
        // we have 10 events we can tell the server to shutdown to simulate the
        // remote shutting down on an idle connection.
        IntervalStream::new(interval(Duration::from_millis(100)))
            .take(500)
            .take_while(|_| ready(msg_counter.load(Ordering::SeqCst) != 10))
            .for_each(|_| ready(()))
            .await;
        close_tx.send(()).unwrap();

        // Close connection in spawned future
        yield_now().await;

        assert_eq!(msg_counter.load(Ordering::SeqCst), 10);
        assert_eq!(conn_counter.load(Ordering::SeqCst), 1);

        // Send another 10 events
        let (_, mut events) = random_lines_with_stream(10, 10, None);
        while let Some(event) = events.next().await {
            sender.send(Some(event)).await.unwrap();
        }

        // Wait for server task to be complete.
        sender.send(None).await.unwrap();
        jh1.await.unwrap();
        jh2.await.unwrap();

        // Check that there are exactly 20 events.
        assert_eq!(msg_counter.load(Ordering::SeqCst), 20);
        assert_eq!(conn_counter.load(Ordering::SeqCst), 2);
    }

    /// Tests whether socket recovers from a hard disconnect.
    #[tokio::test]
    async fn reconnect() {
        trace_init();

        let (_guard, addr) = next_addr();
        let config = SocketSinkConfig {
            mode: Mode::Tcp(TcpMode {
                // A small send buffer keeps the first batch in flight until the first listener
                // disconnects. With kernel-autotuned buffers the whole batch can be flushed into
                // the local socket before the disconnect, and a reset then loses it with nothing
                // left to retry (see `tcp::test::flush_does_not_wait_for_peer_to_read`).
                config: TcpSinkConfig::new(addr.to_string(), None, None, Some(16 * 1_024)),
                encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let context = SinkContext::default();
        let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

        // Exceed stream sink pending batch cap to exercise split-batch retry path.
        let (lines, events) =
            generate_lines_with_stream(|i| format!("{i:05} {}", "x".repeat(1_994)), 10_000, None);
        let sink_handle = tokio::spawn(run_and_assert_sink_compliance(sink, events, &SINK_TAGS));

        // First listener
        let first_batch = TcpListenerStream::new(TcpListener::bind(addr).await.unwrap())
            .next()
            .await
            .unwrap()
            .map(|socket| FramedRead::new(socket, LinesCodec::new()))
            .unwrap()
            .map(|x| x.unwrap())
            .take(20)
            .collect::<Vec<_>>()
            .await;

        // Disconnect
        if cfg!(windows) {
            // Gives Windows time to release the addr port.
            sleep(Duration::from_secs(1)).await;
        }

        // Second listener
        // If this doesn't succeed then the sink hanged.
        let mut receiver = CountReceiver::receive_lines(addr);
        timeout(Duration::from_secs(5), receiver.connected())
            .await
            .unwrap();

        sink_handle.await.unwrap();
        assert_no_missing_lines(&lines, first_batch.into_iter().chain(receiver.await));
    }

    /// Tests whether Unix stream socket recovers from a hard disconnect.
    #[cfg(unix)]
    #[tokio::test]
    async fn reconnect_unix_stream() {
        trace_init();

        let out_path = temp_uds_path("unix_stream_reconnect");
        let config = SocketSinkConfig {
            mode: Mode::UnixStream(UnixMode {
                config: UnixSinkConfig::new(out_path.clone()),
                encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            }),
            acknowledgements: AcknowledgementsConfig::default(),
        };

        let context = SinkContext::default();
        let (sink, _healthcheck) = SinkConfig::build(&config, context).await.unwrap();

        // Exceed stream sink pending batch cap to exercise split-batch retry path.
        let (lines, events) =
            generate_lines_with_stream(|i| format!("{i:05} {}", "x".repeat(1_994)), 10_000, None);
        let sink_handle = tokio::spawn(run_and_assert_sink_compliance(sink, events, &SINK_TAGS));

        // First listener.
        let listener = UnixListener::bind(&out_path).unwrap();
        let socket = listener.accept().await.unwrap().0;
        let first_batch = FramedRead::new(socket, LinesCodec::new())
            .map(|x| x.unwrap())
            .take(20)
            .collect::<Vec<_>>()
            .await;
        drop(listener);
        std::fs::remove_file(&out_path).unwrap();

        // Second listener. If this doesn't succeed then the sink hanged.
        let mut receiver = CountReceiver::receive_lines_unix(out_path.clone());
        assert!(
            timeout(Duration::from_secs(5), receiver.connected())
                .await
                .is_ok()
        );

        sink_handle.await.unwrap();
        assert_no_missing_lines(&lines, first_batch.into_iter().chain(receiver.await));
    }

    fn assert_no_missing_lines(expected: &[String], received: impl IntoIterator<Item = String>) {
        // Replayed records must not compensate for a different record missing after reconnect.
        let received = received.into_iter().collect::<HashSet<_>>();
        let missing = expected
            .iter()
            .enumerate()
            .filter(|(_, line)| !received.contains(*line))
            .map(|(index, _)| index)
            .take(10)
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "missing expected records at indices (up to 10 shown): {missing:?}"
        );
    }

    #[test]
    #[should_panic(expected = "missing expected records")]
    fn reconnect_assertion_rejects_duplicates_masking_loss() {
        let expected = vec!["record-1".to_owned(), "record-2".to_owned()];
        let received = vec!["record-1".to_owned(), "record-1".to_owned()];
        // This is accepted by the old count-only assertion despite losing record-2.
        assert!(received.len() >= expected.len());
        assert_no_missing_lines(&expected, received);
    }

    #[cfg(unix)]
    fn temp_uds_path(name: &str) -> PathBuf {
        tempfile::tempdir().unwrap().keep().join(name)
    }
}
