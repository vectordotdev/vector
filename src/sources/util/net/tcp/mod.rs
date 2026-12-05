pub(super) mod request_limiter;

use std::{io, mem::drop, net::SocketAddr, num::NonZeroU64, time::Duration};

use bytes::Bytes;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use futures_util::future::OptionFuture;
use ipnet::IpNet;
use listenfd::ListenFd;
use smallvec::SmallVec;
use socket2::SockRef;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::sleep,
};
use tokio_util::codec::Decoder;
use tracing::Instrument;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::{ReadyFrames, StreamDecodingError},
    config::{LegacyKey, LogNamespace, SourceAcknowledgementsConfig},
    event::{BatchNotifier, BatchStatus, Event},
    finalization::AddBatchNotifier,
    internal_event::emit,
    lookup::{OwnedValuePath, path},
    shutdown::ShutdownSignal,
    source_sender::SourceSender,
    tcp::TcpKeepaliveConfig,
    tls::{
        CertificateMetadata, MaybeTlsIncomingStream, MaybeTlsListener, MaybeTlsSettings,
        TlsAcceptorReloader,
    },
};
use vrl::value::ObjectMap;

use self::request_limiter::RequestLimiter;
use super::SocketListenAddr;
use crate::{
    config::SourceContext,
    internal_events::{
        ConnectionOpen, OpenGauge, SocketBindError, SocketEventsReceived, SocketMode,
        SocketReceiveError, StreamClosedError, TcpBytesReceived, TcpSendAckError,
        TcpSocketTlsConnectionError, TcpSocketTlsHandshakeTimeout, TcpSourceConnectionClosed,
        TcpSourceFramingError,
    },
    net::is_graceful_tls_shutdown,
    sources::SourceError,
    sources::util::{AfterReadExt, LenientFramedRead},
};

pub const MAX_IN_FLIGHT_EVENTS_TARGET: usize = 100_000;

///
/// # Errors
///
/// Returns an error if the address cannot be bound or the inherited listener cannot be configured.
pub async fn try_bind_tcp_listener(
    addr: SocketListenAddr,
    mut listenfd: ListenFd,
    tls: &MaybeTlsSettings,
    tls_reloader: Option<TlsAcceptorReloader>,
    allowlist: Option<Vec<IpNet>>,
) -> crate::Result<MaybeTlsListener> {
    match addr {
        SocketListenAddr::SocketAddr(addr) => tls
            .bind_reloadable(&addr, tls_reloader)
            .await
            .map_err(Into::into),
        SocketListenAddr::SystemdFd(offset) => match listenfd.take_tcp_listener(offset)? {
            Some(listener) => {
                listener.set_nonblocking(true)?;
                TcpListener::from_std(listener)
                    .map(Into::into)
                    .map_err(Into::into)
            }
            None => {
                Err(io::Error::new(io::ErrorKind::AddrInUse, "systemd fd already consumed").into())
            }
        },
    }
    .map(|listener| listener.with_allowlist(allowlist))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum TcpSourceAck {
    Ack,
    Error,
    Reject,
}

pub trait TcpSourceAcker {
    fn build_ack(self, ack: TcpSourceAck) -> Option<Bytes>;
}

pub struct TcpNullAcker;

impl TcpSourceAcker for TcpNullAcker {
    // This function builds an acknowledgement from the source data in
    // the acker and the given acknowledgement code.
    fn build_ack(self, _ack: TcpSourceAck) -> Option<Bytes> {
        None
    }
}

pub trait TcpSource: Clone + Send + Sync + 'static
where
    <<Self as TcpSource>::Decoder as tokio_util::codec::Decoder>::Item: std::marker::Send,
{
    // Should be default: `std::io::Error`.
    // Right now this is unstable: https://github.com/rust-lang/rust/issues/29661
    type Error: From<io::Error>
        + StreamDecodingError
        + std::fmt::Debug
        + std::fmt::Display
        + Send
        + Unpin;
    type Item: Into<SmallVec<[Event; 1]>> + Send + Unpin;
    type Decoder: Decoder<Item = (Self::Item, usize), Error = Self::Error> + Send + 'static;
    type Acker: TcpSourceAcker + Send;

    fn decoder(&self) -> Self::Decoder;

    fn handle_events(&self, _events: &mut [Event], _host: std::net::SocketAddr) {}

    fn on_connect<'a>(
        &'a self,
        _stream: &'a mut MaybeTlsIncomingStream<TcpStream>,
    ) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn build_acker(&self, item: &[Self::Item]) -> Self::Acker;

    ///
    /// # Errors
    ///
    /// Returns an error if TLS or the source decoder cannot be configured.
    #[allow(clippy::too_many_arguments)]
    fn run(
        self,
        addr: SocketListenAddr,
        keepalive: Option<TcpKeepaliveConfig>,
        shutdown_timeout_secs: Duration,
        tls: MaybeTlsSettings,
        tls_reloader: Option<TlsAcceptorReloader>,
        tls_client_metadata_key: Option<OwnedValuePath>,
        receive_buffer_bytes: Option<usize>,
        max_connection_duration_secs: Option<u64>,
        tls_handshake_timeout_secs: Option<NonZeroU64>,
        cx: SourceContext,
        acknowledgements: SourceAcknowledgementsConfig,
        max_connections: Option<u32>,
        allowlist: Option<Vec<IpNet>>,
        source_name: &'static str,
        log_namespace: LogNamespace,
    ) -> crate::Result<crate::sources::Source> {
        let acknowledgements = cx.do_acknowledgements(acknowledgements);

        Ok(Box::pin(async move {
            let listenfd = ListenFd::from_env();
            let listener = try_bind_tcp_listener(addr, listenfd, &tls, tls_reloader, allowlist)
                .await
                .map_err(|error| {
                    emit(SocketBindError {
                        mode: SocketMode::Tcp,
                        error: &error,
                    });
                    SourceError::from(error)
                })?;

            info!(
                message = "Listening.",
                addr = %listener
                    .local_addr()
                    .map_or(addr, SocketListenAddr::SocketAddr)
            );

            let tripwire = cx.shutdown.clone();
            let tripwire = async move {
                _ = tripwire.await;
                sleep(shutdown_timeout_secs).await;
            }
            .shared();

            let connection_gauge = OpenGauge::new();
            let shutdown_clone = cx.shutdown.clone();

            let request_limiter =
                RequestLimiter::new(MAX_IN_FLIGHT_EVENTS_TARGET, vector_lib::num_threads());

            listener
                .accept_stream_limited(max_connections)
                .take_until(shutdown_clone)
                .for_each(move |(connection, tcp_connection_permit)| {
                    let shutdown_signal = cx.shutdown.clone();
                    let tripwire = tripwire.clone();
                    let source = self.clone();
                    let out = cx.out.clone();
                    let connection_gauge = connection_gauge.clone();
                    let request_limiter = request_limiter.clone();
                    let tls_client_metadata_key = tls_client_metadata_key.clone();

                    async move {
                        let socket = match connection {
                            Ok(socket) => socket,
                            Err(error) => {
                                emit(SocketReceiveError {
                                    mode: SocketMode::Tcp,
                                    error: &error,
                                });
                                return;
                            }
                        };

                        let peer_addr = socket.peer_addr();
                        let span = info_span!("connection", %peer_addr);

                        let tripwire = tripwire
                            .map(move |()| {
                                info!(
                                    message = "Resetting connection (still open after seconds).",
                                    seconds = ?shutdown_timeout_secs
                                );
                            })
                            .boxed();

                        span.clone().in_scope(|| {
                            debug!(message = "Accepted a new connection.", peer_addr = %peer_addr);

                            let open_token =
                                connection_gauge.open(|count| emit(ConnectionOpen { count }));

                            let fut = handle_stream(
                                shutdown_signal,
                                socket,
                                keepalive,
                                receive_buffer_bytes,
                                max_connection_duration_secs,
                                tls_handshake_timeout_secs,
                                source,
                                tripwire,
                                peer_addr,
                                out,
                                acknowledgements,
                                request_limiter,
                                tls_client_metadata_key.clone(),
                                source_name,
                                log_namespace,
                            );

                            tokio::spawn(
                                fut.map(move |()| {
                                    drop(open_token);
                                    // Paired with the ConnectionOpen emit above:
                                    // fires exactly once per accepted connection,
                                    // including paths that return early from
                                    // handle_stream (TLS handshake failure,
                                    // shutdown during handshake).
                                    emit(TcpSourceConnectionClosed);
                                    drop(tcp_connection_permit);
                                })
                                .instrument(span.or_current()),
                            );
                        });
                    }
                })
                .map(Ok)
                .await
        }))
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
)]
#[allow(clippy::too_many_arguments)]
async fn handle_stream<T>(
    mut shutdown_signal: ShutdownSignal,
    mut socket: MaybeTlsIncomingStream<TcpStream>,
    keepalive: Option<TcpKeepaliveConfig>,
    receive_buffer_bytes: Option<usize>,
    max_connection_duration_secs: Option<u64>,
    tls_handshake_timeout_secs: Option<NonZeroU64>,
    source: T,
    mut tripwire: BoxFuture<'static, ()>,
    peer_addr: SocketAddr,
    mut out: SourceSender,
    acknowledgements: bool,
    request_limiter: RequestLimiter,
    tls_client_metadata_key: Option<OwnedValuePath>,
    source_name: &'static str,
    log_namespace: LogNamespace,
) where
    <<T as TcpSource>::Decoder as tokio_util::codec::Decoder>::Item: std::marker::Send,
    T: TcpSource,
{
    let handshake_timeout = OptionFuture::from(
        tls_handshake_timeout_secs.map(|secs| tokio::time::sleep(Duration::from_secs(secs.get()))),
    );
    tokio::pin!(handshake_timeout);

    tokio::select! {
        result = socket.handshake() => {
            if let Err(error) = result {
                emit(TcpSocketTlsConnectionError { error, peer_addr });
                return;
            }
        },
        Some(()) = &mut handshake_timeout => {
            emit(TcpSocketTlsHandshakeTimeout {
                peer_addr,
                timeout: Duration::from_secs(
                    tls_handshake_timeout_secs.map_or(0, NonZeroU64::get),
                ),
            });
            return;
        },
        _ = &mut shutdown_signal => {
            return;
        }
    };

    if let Err(error) = source.on_connect(&mut socket).await {
        warn!(message = "Error in on_connect hook.", %error);
        return;
    }

    if let Some(keepalive) = keepalive
        && let Err(error) = socket.set_keepalive(keepalive)
    {
        warn!(message = "Failed configuring TCP keepalive.", %error);
    }

    if let Some(receive_buffer_bytes) = receive_buffer_bytes
        && let Err(error) = socket.set_receive_buffer_bytes(receive_buffer_bytes)
    {
        warn!(message = "Failed configuring receive buffer size on TCP socket.", %error);
    }

    let socket = socket.after_read(move |byte_size| {
        emit(TcpBytesReceived {
            byte_size,
            peer_addr,
        });
    });

    let certificate_metadata = socket
        .get_ref()
        .ssl_stream()
        .and_then(|stream| stream.ssl().peer_certificate())
        .map(CertificateMetadata::from);

    let reader = LenientFramedRead::new(socket, source.decoder());

    let mut reader = ReadyFrames::new(reader);

    let connection_close_timeout = OptionFuture::from(
        max_connection_duration_secs
            .map(|timeout_secs| tokio::time::sleep(Duration::from_secs(timeout_secs))),
    );

    tokio::pin!(connection_close_timeout);

    loop {
        let mut permit = tokio::select! {
            () = &mut tripwire => break,
            Some(()) = &mut connection_close_timeout  => {
                if close_socket(reader.get_ref().get_ref().get_ref()) {
                    break;
                }
                None
            },
            _ = &mut shutdown_signal => {
                if close_socket(reader.get_ref().get_ref().get_ref()) {
                    break;
                }
                None
            },
            permit = request_limiter.acquire() => {
                Some(permit)
            }
            else => break,
        };

        let timeout = tokio::time::sleep(Duration::from_millis(10));
        tokio::pin!(timeout);

        tokio::select! {
            () = &mut tripwire => break,
            _ = &mut shutdown_signal => {
                if close_socket(reader.get_ref().get_ref().get_ref()) {
                    break;
                }
            },
            () = &mut timeout => {
                // This connection is currently holding a permit, but has not received data for some time. Release
                // the permit to let another connection try
                continue;
            }
            res = reader.next() => {
                match res {
                    Some(Ok((frames, _byte_size))) => {
                        let _num_frames = frames.len();
                        let acker = source.build_acker(&frames);
                        let (batch, receiver) = BatchNotifier::maybe_new_with_receiver(acknowledgements);

                        let mut events = frames.into_iter().flat_map(Into::into).collect::<Vec<Event>>();
                        let count = events.len();

                        emit(SocketEventsReceived {
                            mode: SocketMode::Tcp,
                            byte_size: events.estimated_json_encoded_size_of(),
                            count,
                        });

                        if let Some(permit) = &mut permit {
                            // Note that this is intentionally not the "number of events in a single request", but rather
                            // the "number of events currently available". This may contain events from multiple events,
                            // but it should always contain all events from each request.
                            permit.decoding_finished(events.len());
                        }

                        if let Some(batch) = batch {
                            for event in &mut events {
                                event.add_batch_notifier(batch.clone());
                            }
                        }


                        if let Some(certificate_metadata) = &certificate_metadata {
                            let metadata = build_tls_client_metadata(certificate_metadata);
                            for event in &mut events {
                                let log = event.as_mut_log();

                                log_namespace.insert_source_metadata(
                                    source_name,
                                    log,
                                    tls_client_metadata_key.as_ref().map(LegacyKey::Overwrite),
                                    path!("tls_client_metadata"),
                                    metadata.clone()
                                );
                            }
                        }

                        source.handle_events(&mut events, peer_addr);
                        if out.send_batch(events).await.is_ok() {
                            let ack = match receiver {
                                None => TcpSourceAck::Ack,
                                Some(receiver) =>
                                    match receiver.await {
                                        BatchStatus::Delivered => TcpSourceAck::Ack,
                                        BatchStatus::Errored => {TcpSourceAck::Error},
                                        BatchStatus::Rejected => {
                                            // Sinks are responsible for emitting ComponentEventsDropped.
                                            TcpSourceAck::Reject
                                        }
                                    }
                            };
                            if let Some(ack_bytes) = acker.build_ack(ack){
                                let stream = reader.get_mut().get_mut();
                                if let Err(error) = stream.write_all(&ack_bytes).await {
                                    // Per spec, `*Error` events MUST only be
                                    // emitted on real errors. A peer-initiated
                                    // graceful TLS shutdown during the ack
                                    // write is a lifecycle event, not an error
                                    // — log at warn and skip the emit.
                                    if is_graceful_tls_shutdown(&error) {
                                        warn!(
                                            message = "Connection closed by peer before acknowledgement could be sent.",
                                            error = %error,
                                        );
                                    } else {
                                        emit(TcpSendAckError { error, peer_addr });
                                    }
                                    break;
                                }
                            }
                            if ack != TcpSourceAck::Ack {
                                break;
                            }
                        } else {
                            emit(StreamClosedError { count });
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        if !<<T as TcpSource>::Error as StreamDecodingError>::can_continue(&error) {
                            emit(TcpSourceFramingError { error, peer_addr });
                            break;
                        }
                    }
                    None => {
                        debug!("Connection closed.");
                        break
                    },
                }
            }
            else => break,
        }

        drop(permit);
    }
}

fn close_socket(socket: &MaybeTlsIncomingStream<TcpStream>) -> bool {
    debug!("Start graceful shutdown.");
    // Close our write part of TCP socket to signal the other side
    // that it should stop writing and close the channel.
    if let Some(stream) = socket.get_ref() {
        if let Err(error) = SockRef::from(stream).shutdown(std::net::Shutdown::Write) {
            warn!(
                message = "Failed in signalling to the other side to close the TCP channel.",
                %error,
                peer_addr = %socket.peer_addr(),
            );
        }
        false
    } else {
        // Connection hasn't yet been established so we are done here.
        debug!("Closing connection that hasn't yet been fully established.");
        true
    }
}

const TLS_CLIENT_METADATA_SUBJECT_KEY: &str = "subject";
const TLS_CLIENT_METADATA_SUBJECT_ALTNAMES_KEY: &str = "subject_altnames";

#[must_use]
pub fn build_tls_client_metadata(certificate_metadata: &CertificateMetadata) -> ObjectMap {
    let mut metadata = ObjectMap::new();
    metadata.insert(
        TLS_CLIENT_METADATA_SUBJECT_KEY.into(),
        certificate_metadata.subject().into(),
    );
    let subject_altnames = certificate_metadata.subject_altnames();
    if !subject_altnames.is_empty() {
        metadata.insert(
            TLS_CLIENT_METADATA_SUBJECT_ALTNAMES_KEY.into(),
            subject_altnames.into(),
        );
    }
    metadata
}

#[cfg(test)]
mod test {
    use super::*;
    use vrl::value::Value;

    fn metadata_with_subject_altnames(subject_altnames: Vec<String>) -> CertificateMetadata {
        CertificateMetadata {
            country_name: None,
            state_or_province_name: None,
            locality_name: None,
            organization_name: None,
            organizational_unit_name: None,
            common_name: Some("common".to_owned()),
            subject_altnames,
        }
    }

    #[test]
    fn tls_client_metadata_with_subject_altnames() {
        let metadata = build_tls_client_metadata(&metadata_with_subject_altnames(vec![
            "DNS:example.com".to_owned(),
            "IP Address:1.2.3.4".to_owned(),
        ]));

        assert_eq!(metadata.get("subject"), Some(&Value::from("CN=common")));
        assert_eq!(
            metadata.get("subject_altnames"),
            Some(&Value::from("DNS:example.com,IP Address:1.2.3.4"))
        );
    }

    #[test]
    fn tls_client_metadata_without_subject_altnames() {
        let metadata = build_tls_client_metadata(&metadata_with_subject_altnames(vec![]));

        assert_eq!(metadata.get("subject"), Some(&Value::from("CN=common")));
        assert!(!metadata.contains_key("subject_altnames"));
    }
}
