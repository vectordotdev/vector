use std::{
    net::SocketAddr,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures::{StreamExt, future::BoxFuture};
use snafu::ResultExt;
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    time::{Instant, sleep_until, timeout, timeout_at},
};
use tokio_util::codec::FramedRead;
use tower::Service;
use vector_lib::{
    internal_event::emit,
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};

use super::{
    ConnectSnafu, DnsSnafu, LogstashSinkError, ReadAckSnafu, SendSnafu, protocol::AckDecoder,
};
use crate::{
    Error, dns,
    event::{EventFinalizers, EventStatus, Finalizable},
    internal_events::{EndpointBytesSent, LogstashReceiverStalledError},
    tls::{MaybeTlsSettings, MaybeTlsStream},
};

/// How long a window may wait for its final ACK before a possible receiver stall is logged.
const STALL_WARNING_AFTER: Duration = Duration::from_mins(5);

#[derive(Clone, Debug)]
pub(super) struct LogstashService {
    host: String,
    port: u16,
    tls: MaybeTlsSettings,
    ack_timeout: Duration,
    stall_warning_after: Duration,
    endpoint: String,
}

pub(super) struct LogstashResponse {
    events_byte_size: GroupedCountByteSize,
}

impl DriverResponse for LogstashResponse {
    fn event_status(&self) -> EventStatus {
        EventStatus::Delivered
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }
}

#[derive(Clone)]
pub(super) struct LogstashRequest {
    pub finalizers: EventFinalizers,
    pub metadata: RequestMetadata,
    pub window: Bytes,
    pub last_seq: u32,
}

impl Finalizable for LogstashRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.finalizers.take_finalizers()
    }
}

impl MetaDescriptive for LogstashRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

impl LogstashService {
    pub(super) fn new(
        host: String,
        port: u16,
        tls: MaybeTlsSettings,
        ack_timeout: Duration,
    ) -> Self {
        let endpoint = format!("{host}:{port}");
        Self {
            host,
            port,
            tls,
            ack_timeout,
            stall_warning_after: STALL_WARNING_AFTER,
            endpoint,
        }
    }

    /// Opens a new connection, including the TLS handshake when TLS is enabled.
    pub(super) async fn connect(&self) -> Result<MaybeTlsStream<TcpStream>, LogstashSinkError> {
        let connect = async {
            let ip = dns::Resolver
                .lookup_ip(self.host.clone())
                .await
                .context(DnsSnafu)?
                .next()
                .ok_or(LogstashSinkError::NoAddresses)?;

            self.tls
                .connect(&self.host, &SocketAddr::new(ip, self.port))
                .await
                .context(ConnectSnafu)
        };

        timeout(self.ack_timeout, connect)
            .await
            .map_err(|_| LogstashSinkError::ConnectTimeout)?
    }

    /// Sends a window on a new connection and waits until the receiver ACKs `last_seq`.
    async fn send_window(&self, window: &[u8], last_seq: u32) -> Result<(), LogstashSinkError> {
        let mut stream = self.connect().await?;

        let write = async {
            stream.write_all(window).await?;
            stream.flush().await
        };
        timeout(self.ack_timeout, write)
            .await
            .map_err(|_| LogstashSinkError::SendTimeout)?
            .context(SendSnafu)?;

        let mut acks = FramedRead::new(stream, AckDecoder);
        let stall_at = Instant::now() + self.stall_warning_after;
        let mut stall_logged = false;
        let mut ack_deadline = Instant::now() + self.ack_timeout;

        loop {
            tokio::select! {
                ack = timeout_at(ack_deadline, acks.next()) => {
                    let seq = ack
                        .map_err(|_| LogstashSinkError::AckTimeout)?
                        .ok_or(LogstashSinkError::ConnectionClosed)?
                        .context(ReadAckSnafu)?;

                    if seq == last_seq {
                        return Ok(());
                    }
                    if seq > last_seq {
                        return Err(LogstashSinkError::UnexpectedAck { seq, last_seq });
                    }
                    ack_deadline = Instant::now() + self.ack_timeout;
                }
                () = sleep_until(stall_at), if !stall_logged => {
                    emit(LogstashReceiverStalledError {
                        endpoint: &self.endpoint,
                        waited: self.stall_warning_after,
                    });
                    stall_logged = true;
                }
            }
        }
    }
}

impl Service<LogstashRequest> for LogstashService {
    type Response = LogstashResponse;
    type Error = Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    // Emission of internal events for errors and dropped events is handled upstream by the caller.
    fn call(&mut self, mut request: LogstashRequest) -> Self::Future {
        let service = self.clone();
        let byte_size = request.window.len();
        let metadata = std::mem::take(request.metadata_mut());
        let events_byte_size = metadata.into_events_estimated_json_encoded_byte_size();

        Box::pin(async move {
            service
                .send_window(&request.window, request.last_seq)
                .await?;

            emit(EndpointBytesSent {
                byte_size,
                protocol: "tcp",
                endpoint: &service.endpoint,
            });

            Ok(LogstashResponse { events_byte_size })
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::{io::AsyncReadExt, net::TcpListener, task::JoinHandle, time::sleep};
    use tower::{ServiceBuilder, ServiceExt};

    use super::*;
    use crate::{
        sinks::{
            logstash::{
                config::{LogstashRetryLogic, LogstashTowerRequestConfigDefaults},
                protocol::encode_window,
                tests::{ack, read_window},
            },
            util::{TowerRequestConfig, service::ServiceBuilderExt},
        },
        test_util::components::{COMPONENT_ERROR_TAGS, assert_sink_error_with_events},
    };

    const ACK_TIMEOUT: Duration = Duration::from_millis(500);

    async fn receiver() -> (TcpListener, LogstashService) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let service = LogstashService::new("127.0.0.1".into(), port, None.into(), ACK_TIMEOUT);
        (listener, service)
    }

    fn request(events: usize) -> LogstashRequest {
        let payloads = vec![&b"{}"[..]; events];
        LogstashRequest {
            finalizers: EventFinalizers::default(),
            metadata: RequestMetadata::default(),
            window: encode_window(payloads, None).unwrap(),
            last_seq: u32::try_from(events).unwrap(),
        }
    }

    fn send(service: &LogstashService, events: usize) -> JoinHandle<Result<(), LogstashSinkError>> {
        let service = service.clone();
        let request = request(events);
        tokio::spawn(async move { service.send_window(&request.window, request.last_seq).await })
    }

    #[tokio::test]
    async fn window_acknowledged() {
        let (listener, service) = receiver().await;
        let sent = send(&service, 3);

        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(read_window(&mut stream).await, [1, 2, 3]);
        ack(&mut stream, 3).await;

        sent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn partial_ack_keeps_window_pending() {
        let (listener, service) = receiver().await;
        let sent = send(&service, 3);

        let (mut stream, _) = listener.accept().await.unwrap();
        read_window(&mut stream).await;
        ack(&mut stream, 2).await;
        sleep(ACK_TIMEOUT / 2).await;
        assert!(!sent.is_finished());

        ack(&mut stream, 3).await;
        sent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn keep_alive_acks_extend_ack_timeout() {
        let (listener, service) = receiver().await;
        let sent = send(&service, 3);

        let (mut stream, _) = listener.accept().await.unwrap();
        read_window(&mut stream).await;
        for _ in 0..6 {
            sleep(ACK_TIMEOUT / 3).await;
            ack(&mut stream, 0).await;
        }
        ack(&mut stream, 3).await;

        sent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ack_timeout_closes_connection() {
        let (listener, service) = receiver().await;
        let sent = send(&service, 3);

        let (mut stream, _) = listener.accept().await.unwrap();
        read_window(&mut stream).await;

        assert!(matches!(
            sent.await.unwrap(),
            Err(LogstashSinkError::AckTimeout)
        ));
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn ack_timeout_retries_window_on_new_connection() {
        let (listener, service) = receiver().await;
        let request_config = TowerRequestConfig::<LogstashTowerRequestConfigDefaults>::default();
        let service = ServiceBuilder::new()
            .settings(request_config.into_settings(), LogstashRetryLogic)
            .service(service);
        let sent = tokio::spawn(service.oneshot(request(3)));

        let (mut first, _) = listener.accept().await.unwrap();
        assert_eq!(read_window(&mut first).await, [1, 2, 3]);
        ack(&mut first, 2).await;

        let (mut second, _) = listener.accept().await.unwrap();
        assert_eq!(read_window(&mut second).await, [1, 2, 3]);
        ack(&mut second, 3).await;

        sent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stalled_receiver_keeps_waiting() {
        let (listener, mut service) = receiver().await;
        service.stall_warning_after = ACK_TIMEOUT;

        assert_sink_error_with_events(
            &["LogstashReceiverStalledError"],
            &COMPONENT_ERROR_TAGS,
            async {
                let sent = send(&service, 3);

                let (mut stream, _) = listener.accept().await.unwrap();
                read_window(&mut stream).await;
                for _ in 0..6 {
                    sleep(ACK_TIMEOUT / 3).await;
                    ack(&mut stream, 0).await;
                }
                assert!(!sent.is_finished());

                ack(&mut stream, 3).await;
                sent.await.unwrap().unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn sequence_numbers_restart_per_window() {
        let (listener, service) = receiver().await;

        let first = send(&service, 3);
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(read_window(&mut stream).await, [1, 2, 3]);
        ack(&mut stream, 3).await;
        first.await.unwrap().unwrap();

        let second = send(&service, 2);
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(read_window(&mut stream).await, [1, 2]);
        ack(&mut stream, 2).await;
        second.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rejects_ack_beyond_window() {
        let (listener, service) = receiver().await;
        let sent = send(&service, 3);

        let (mut stream, _) = listener.accept().await.unwrap();
        read_window(&mut stream).await;
        ack(&mut stream, 4).await;

        assert!(matches!(
            sent.await.unwrap(),
            Err(LogstashSinkError::UnexpectedAck {
                seq: 4,
                last_seq: 3
            })
        ));
    }
}
