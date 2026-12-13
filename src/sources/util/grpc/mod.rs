use std::{
    convert::Infallible,
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use vector_lib::internal_event::emit;

use futures::{FutureExt, StreamExt};
use http::{Request, Response};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{Sleep, sleep},
};
use tonic::{
    body::Body as TonicBody,
    server::NamedService,
    service::Routes,
    transport::server::{Connected, Server},
};
use tower::{Layer, Service};
use tower_http::{
    classify::{GrpcErrorsAsFailures, SharedClassifier},
    trace::TraceLayer,
};
use tracing::Span;

use crate::{
    internal_events::{GrpcServerRequestReceived, GrpcServerResponseSent},
    shutdown::{ShutdownSignal, ShutdownSignalToken},
    tls::{MaybeTlsIncomingStream, MaybeTlsSettings, TlsAcceptorReloader},
};
use vector_lib::configurable::configurable_component;

mod decompression;
mod health;
pub use self::decompression::{DecompressionAndMetrics, DecompressionAndMetricsLayer};
pub(crate) use self::health::{health_routes, is_health_check};

/// Configuration of gRPC server keepalive parameters.
#[configurable_component]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GrpcKeepaliveConfig {
    /// The maximum amount of time a connection may exist before the server closes it gracefully.
    ///
    /// The server sends an HTTP/2 GOAWAY frame, lets in-flight requests finish, and then closes
    /// the connection. Clients open a new connection for later requests.
    ///
    /// When unset, connections are not closed based on age.
    #[serde(default)]
    #[configurable(metadata(docs::examples = 300))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Maximum Connection Age"))]
    pub max_connection_age_secs: Option<u64>,

    /// How long in-flight requests may continue after the GOAWAY before the server closes the
    /// connection.
    ///
    /// Defaults to 30 seconds. This setting only applies when `max_connection_age_secs` is set.
    #[serde(default)]
    #[configurable(metadata(docs::examples = 30))]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Maximum Connection Age Grace"))]
    pub max_connection_age_grace_secs: Option<u64>,
}

impl GrpcKeepaliveConfig {
    fn server_builder(&self) -> Server {
        let server = Server::builder()
            .http2_max_header_list_size(vector_common::constants::HTTP2_MAX_HEADER_LIST_SIZE);
        match self.max_connection_age_secs {
            Some(age) => server.max_connection_age(Duration::from_secs(age)),
            None => server,
        }
    }

    fn close_after(&self) -> Option<Duration> {
        let age = Duration::from_secs(self.max_connection_age_secs?);
        let grace = Duration::from_secs(
            self.max_connection_age_grace_secs
                .unwrap_or(DEFAULT_MAX_CONNECTION_AGE_GRACE_SECS),
        );
        Some(age.saturating_add(grace))
    }
}

const DEFAULT_MAX_CONNECTION_AGE_GRACE_SECS: u64 = 30;

/// Closes the connection at age + grace, even if a stream such as a health `Watch` is still open
/// after the GOAWAY, or the client never completed the handshake (hyper sends the GOAWAY only
/// after it).
// ponytail: tonic's own `max_connection_age_grace` drops the connection without sending the
// GOAWAY (grpc/grpc-rust#2905). Remove this and pass the grace to tonic once that is fixed.
struct CloseAfterIo {
    inner: MaybeTlsIncomingStream<TcpStream>,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl CloseAfterIo {
    fn new(inner: MaybeTlsIncomingStream<TcpStream>, close_after: Option<Duration>) -> Self {
        Self {
            inner,
            deadline: close_after.map(|after| Box::pin(sleep(after))),
        }
    }

    fn is_expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.deadline
            .as_mut()
            .is_some_and(|deadline| deadline.as_mut().poll(cx).is_ready())
    }
}

impl AsyncRead for CloseAfterIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.is_expired(cx) {
            // EOF makes hyper drop the connection.
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for CloseAfterIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // Also checked on writes: h2 stops reading while a write to a stalled peer is pending.
        let this = self.get_mut();
        if this.is_expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.is_expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Also checked on shutdown: the TLS `close_notify` write can stall on a peer that stopped
        // reading if the send buffer is full. Giving up drops the stream, which closes the socket.
        let this = self.get_mut();
        if this.is_expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl Connected for CloseAfterIo {
    type ConnectInfo = <MaybeTlsIncomingStream<TcpStream> as Connected>::ConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.inner.connect_info()
    }
}

///
/// # Errors
///
/// Returns an error if the listener cannot be bound or the gRPC server fails.
///
/// # Panics
///
/// Panics if the shutdown token receiver is dropped before shutdown.
pub async fn run_grpc_server<S>(
    address: SocketAddr,
    tls_settings: MaybeTlsSettings,
    tls_reloader: Option<TlsAcceptorReloader>,
    service: S,
    keepalive: GrpcKeepaliveConfig,
    shutdown: ShutdownSignal,
) -> crate::Result<()>
where
    S: Service<Request<TonicBody>, Response = Response<TonicBody>, Error = Infallible>
        + NamedService
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    let span = Span::current();
    let (tx, rx) = tokio::sync::oneshot::channel::<ShutdownSignalToken>();
    let listener = tls_settings.bind_reloadable(&address, tls_reloader).await?;
    let close_after = keepalive.close_after();
    let stream = listener
        .accept_stream()
        .map(move |stream| stream.map(|io| CloseAfterIo::new(io, close_after)));

    info!(%address, "Building gRPC server.");

    keepalive
        .server_builder()
        .layer(build_grpc_trace_layer(span.clone()))
        // This layer explicitly decompresses payloads, if compressed, and reports the number of message bytes we've
        // received if the message is processed successfully, aka `BytesReceived`. We do this because otherwise the only
        // access we have is either the event-specific bytes (the in-memory representation) or the raw bytes over the
        // wire prior to decompression... and if that case, any bytes at all, not just the ones we successfully process.
        //
        // The weaving of `tonic`, `axum`, `tower`, and `hyper` is fairly complex and there currently exists no way to
        // use independent `tower` layers when the request body itself (the body type, not the actual bytes) must be
        // modified or wrapped.. so instead of a cleaner design, we're opting here to bake it all together until the
        // crates are sufficiently flexible for us to craft a better design.
        .layer(DecompressionAndMetricsLayer)
        .add_service(service)
        .serve_with_incoming_shutdown(stream, shutdown.map(|token| tx.send(token).unwrap()))
        .await?;

    drop(rx.await);

    Ok(())
}

// This is a bit of a ugly hack to allow us to run two services on the same port.
// I just don't know how to convert the generic type with associated types into a Vec<Box<trait object>>.
///
/// # Errors
///
/// Returns an error if the listener cannot be bound or the gRPC server fails.
///
/// # Panics
///
/// Panics if the shutdown token receiver is dropped before shutdown.
pub async fn run_grpc_server_with_routes<L>(
    address: SocketAddr,
    tls_settings: MaybeTlsSettings,
    tls_reloader: Option<TlsAcceptorReloader>,
    routes: Routes,
    keepalive: GrpcKeepaliveConfig,
    shutdown: ShutdownSignal,
    request_layer: L,
) -> crate::Result<()>
where
    L: Layer<DecompressionAndMetrics<Routes>> + Clone + Send + 'static,
    L::Service:
        Service<Request<TonicBody>, Response = Response<TonicBody>> + Clone + Send + 'static,
    <L::Service as Service<Request<TonicBody>>>::Future: Send + 'static,
    <L::Service as Service<Request<TonicBody>>>::Error:
        Into<tower::BoxError> + std::fmt::Display + Send + 'static,
{
    let span = Span::current();
    let (tx, rx) = tokio::sync::oneshot::channel::<ShutdownSignalToken>();
    let listener = tls_settings.bind_reloadable(&address, tls_reloader).await?;
    let close_after = keepalive.close_after();
    let stream = listener
        .accept_stream()
        .map(move |stream| stream.map(|io| CloseAfterIo::new(io, close_after)));

    info!(%address, "Building gRPC server.");

    keepalive
        .server_builder()
        .layer(build_grpc_trace_layer(span.clone()))
        // Request admission must see each HTTP/2 stream before its body is decompressed.
        .layer(request_layer)
        .layer(DecompressionAndMetricsLayer)
        .add_routes(routes)
        .serve_with_incoming_shutdown(stream, shutdown.map(|token| tx.send(token).unwrap()))
        .await?;

    drop(rx.await);

    Ok(())
}

/// Builds a [`TraceLayer`] configured for a gRPC server.
///
/// This layer emits gPRC specific telemetry for messages received/sent and handler duration.
#[must_use]
#[expect(
    clippy::type_complexity,
    reason = "The closure types are `impl Fn` and cannot be named in a type alias."
)]
pub fn build_grpc_trace_layer(
    span: Span,
) -> TraceLayer<
    SharedClassifier<GrpcErrorsAsFailures>,
    impl Fn(&Request<TonicBody>) -> Span + Clone,
    impl Fn(&Request<TonicBody>, &Span) + Clone,
    impl Fn(&Response<TonicBody>, Duration, &Span) + Clone,
    (),
    (),
    (),
> {
    TraceLayer::new_for_grpc()
        .make_span_with(move |request: &Request<TonicBody>| {
            // The path is defined as “/” {service name} “/” {method name}.
            let mut path = request.uri().path().split('/');
            let service = path.nth(1).unwrap_or("_unknown");
            let method = path.next().unwrap_or("_unknown");

            // This is an error span so that the labels are always present for metrics.
            error_span!(
               parent: &span,
               "grpc-request",
               grpc_service = service,
               grpc_method = method,
            )
        })
        .on_request(Box::new(|_request: &Request<TonicBody>, _span: &Span| {
            emit(GrpcServerRequestReceived);
        }))
        .on_response(
            |response: &Response<TonicBody>, latency: Duration, _span: &Span| {
                emit(GrpcServerResponseSent { response, latency });
            },
        )
        .on_failure(())
        .on_body_chunk(())
        .on_eos(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::GrpcKeepaliveConfig;

    #[test]
    fn close_after_defaults_grace() {
        let age_only = GrpcKeepaliveConfig {
            max_connection_age_secs: Some(60),
            ..Default::default()
        };
        assert_eq!(age_only.close_after(), Some(Duration::from_secs(90)));
        assert_eq!(GrpcKeepaliveConfig::default().close_after(), None);
    }
}
