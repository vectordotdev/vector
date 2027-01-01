use std::{
    collections::HashMap,
    fmt::Debug,
    net::SocketAddr,
    num::NonZeroU64,
    str::FromStr,
    task::{Context, Poll},
    time::Duration,
};
use vector_lib::internal_event::emit;

use http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{InvalidHeaderName, InvalidHeaderValue},
};
use snafu::{ResultExt, Snafu};
use tokio::{net::TcpStream, time};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{
        client::{IntoClientRequest, uri_mode},
        error::{Error as TungsteniteError, ProtocolError, UrlError},
        http::Uri,
        protocol::WebSocketConfig,
        stream::Mode as UriMode,
    },
};
use vector_config_macros::configurable_component;

use crate::{
    common::backoff::ExponentialBackoff,
    dns,
    http::Auth,
    internal_events::{WebSocketConnectionEstablished, WebSocketConnectionFailedError},
    tls::{MaybeTlsSettings, MaybeTlsStream, TlsEnableableConfig, TlsError},
};

#[allow(unreachable_pub)]
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum WebSocketError {
    #[snafu(display("Creating WebSocket client failed: {}", source))]
    CreateFailed { source: TungsteniteError },
    #[snafu(display("Connect error: {}", source))]
    ConnectError { source: TlsError },
    #[snafu(display("Unable to resolve DNS: {}", source))]
    DnsError { source: dns::DnsError },
    #[snafu(display("No addresses returned."))]
    NoAddresses,
    #[snafu(display("Connection attempt timed out"))]
    ConnectionTimedOut,
    #[snafu(display("Invalid extra header value: {}", source))]
    InvalidHeaderValue { source: InvalidHeaderValue },
    #[snafu(display("Invalid extra header name: {}", source))]
    InvalidHeaderName { source: InvalidHeaderName },
}

#[derive(Clone)]
pub(crate) struct WebSocketConnector {
    uri: Uri,
    tls: MaybeTlsSettings,
    auth: Option<Auth>,
    extra_headers: HeaderMap<HeaderValue>,
}

impl WebSocketConnector {
    /// Parse the URI, without any TLS setup.
    ///
    /// This is pure parsing that can run during validation; TLS resolution
    /// happens later when the connector is built.
    pub(crate) fn parse_uri(uri: &str) -> Result<Uri, WebSocketError> {
        let request = uri.into_client_request().context(CreateFailedSnafu)?;
        let uri = request.uri().clone();
        // Validate that the host and port can be extracted (including the scheme),
        // so malformed URIs are rejected during validation rather than at connect time.
        Self::extract_host_and_port(&uri).context(CreateFailedSnafu)?;
        Ok(uri)
    }

    /// Parse the headers.
    pub(crate) fn parse_headers(
        headers: &HashMap<String, Vec<String>>,
    ) -> Result<HeaderMap<HeaderValue>, WebSocketError> {
        let mut result = HeaderMap::with_capacity(headers.values().map(Vec::len).sum());

        for (key, values) in headers {
            for v in values {
                result.append(
                    HeaderName::from_str(key).context(InvalidHeaderNameSnafu)?,
                    v.parse().context(InvalidHeaderValueSnafu)?,
                );
            }
        }
        // Waiting for https://github.com/snapview/tungstenite-rs/pull/583 to get merged
        // To remove this workaround, since multiple protocol headers should be supported
        let protocols = result
            .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .map(HeaderValue::as_bytes)
            .collect::<Vec<_>>();
        if protocols.len() > 1 {
            let protocols = protocols.join(&b", "[..]);
            result.insert(
                http::header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_bytes(&protocols).context(InvalidHeaderValueSnafu)?,
            );
        }
        Ok(result)
    }

    /// Construct a connector from an already-parsed URI.
    ///
    /// Used by callers whose `validate` already parsed the URI, so the parsed
    /// value is plumbed through the validated state rather than re-parsed
    /// here. TLS resolution still happens in this method.
    pub(crate) const fn from_validated(
        uri: Uri,
        tls: MaybeTlsSettings,
        auth: Option<Auth>,
        extra_headers: HeaderMap<HeaderValue>,
    ) -> Self {
        Self {
            uri,
            tls,
            auth,
            extra_headers,
        }
    }

    /// Construct a connector from an existing connector, with a new URI.
    #[cfg(feature = "sources-websocket")]
    pub(crate) fn with_new_uri(self, new_uri: Uri) -> Self {
        Self {
            uri: new_uri,
            ..self
        }
    }

    fn extract_host_and_port(uri: &Uri) -> Result<(String, u16), TungsteniteError> {
        let host = uri
            .host()
            .ok_or(TungsteniteError::Url(UrlError::NoHostName))?
            .to_string();
        let mode = uri_mode(uri)?;
        let port = uri.port_u16().unwrap_or(match mode {
            UriMode::Tls => 443,
            UriMode::Plain => 80,
        });

        Ok((host, port))
    }

    async fn tls_connect(&self) -> Result<MaybeTlsStream<TcpStream>, WebSocketError> {
        let (host, port) = Self::extract_host_and_port(&self.uri).context(CreateFailedSnafu)?;
        let ip = dns::Resolver
            .lookup_ip(host.clone())
            .await
            .context(DnsSnafu)?
            .next()
            .ok_or(WebSocketError::NoAddresses)?;

        let addr = SocketAddr::new(ip, port);
        self.tls.connect(&host, &addr).await.context(ConnectSnafu)
    }

    async fn connect(
        &self,
        ws_config: WebSocketConfig,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, WebSocketError> {
        let mut request = (&self.uri)
            .into_client_request()
            .context(CreateFailedSnafu)?;

        request.headers_mut().extend(self.extra_headers.clone());

        if let Some(auth) = &self.auth {
            auth.apply(&mut request);
        }

        let maybe_tls = self.tls_connect().await?;

        let (ws_stream, _response) = client_async_with_config(request, maybe_tls, Some(ws_config))
            .await
            .context(CreateFailedSnafu)?;

        Ok(ws_stream)
    }

    #[cfg(feature = "sinks-websocket")]
    async fn connect_sink(
        &self,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, WebSocketError> {
        // The sink reads mainly control frames. Keep the larger default for source payloads.
        self.connect(WebSocketConfig::default().read_buffer_size(4096))
            .await
    }

    #[cfg(feature = "sinks-websocket")]
    pub(crate) async fn connect_backoff(&self) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
        let mut backoff = ExponentialBackoff::default();

        loop {
            match self.connect_sink().await {
                Ok(ws_stream) => {
                    emit(WebSocketConnectionEstablished {});
                    return ws_stream;
                }
                Err(error) => {
                    emit(WebSocketConnectionFailedError {
                        error: Box::new(error),
                    });
                    time::sleep(backoff.next().unwrap()).await;
                }
            }
        }
    }

    /// Connects with exponential backoff, applying a timeout to each individual connection attempt.
    /// This will retry forever until a connection is established.
    #[cfg(feature = "sources-websocket")]
    pub(crate) async fn connect_backoff_with_timeout(
        &self,
        timeout_duration: Duration,
    ) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
        let mut backoff = ExponentialBackoff::default();

        loop {
            match time::timeout(timeout_duration, self.connect(WebSocketConfig::default())).await {
                Ok(Ok(ws_stream)) => {
                    emit(WebSocketConnectionEstablished {});
                    return ws_stream;
                }
                Ok(Err(error)) => {
                    emit(WebSocketConnectionFailedError {
                        error: Box::new(error),
                    });
                }
                Err(_) => {
                    emit(WebSocketConnectionFailedError {
                        error: Box::new(WebSocketError::ConnectionTimedOut),
                    });
                }
            }

            time::sleep(
                backoff
                    .next()
                    .expect("backoff iterator always returns some value"),
            )
            .await;
        }
    }

    #[cfg(feature = "sinks-websocket")]
    pub(crate) async fn healthcheck(&self) -> crate::Result<()> {
        self.connect_sink().await.map(|_| ()).map_err(Into::into)
    }
}

pub(crate) const fn is_closed(error: &TungsteniteError) -> bool {
    matches!(
        error,
        TungsteniteError::ConnectionClosed
            | TungsteniteError::AlreadyClosed
            | TungsteniteError::Protocol(ProtocolError::ResetWithoutClosingHandshake)
    )
}

pub(crate) struct PingInterval {
    interval: Option<time::Interval>,
}

impl PingInterval {
    pub(crate) fn new(period: Option<u64>) -> Self {
        Self {
            interval: period.map(|period| time::interval(Duration::from_secs(period))),
        }
    }

    pub(crate) fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<time::Instant> {
        match self.interval.as_mut() {
            Some(interval) => interval.poll_tick(cx),
            None => Poll::Pending,
        }
    }

    pub(crate) async fn tick(&mut self) -> time::Instant {
        std::future::poll_fn(|cx| self.poll_tick(cx)).await
    }
}

/// Shared websocket configuration for sources and sinks.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct WebSocketCommonConfig {
    /// The WebSocket URI to connect to.
    ///
    /// This should include the protocol and host, but can also include the port, path, and any other valid part of a URI.
    ///  **Note**: Using the `wss://` protocol requires enabling `tls`.
    #[configurable(metadata(docs::examples = "ws://localhost:8080"))]
    #[configurable(metadata(docs::examples = "wss://example.com/socket"))]
    pub uri: String,

    /// Headers to apply to the connection request.
    ///
    /// One or more values for the same header can be provided.
    #[serde(default)]
    #[configurable(metadata(
        docs::additional_props_description = "An HTTP request header and its value(s)."
    ))]
    pub headers: HashMap<String, Vec<String>>,

    /// The interval, in seconds, between sending [Ping][ping]s to the remote peer.
    ///
    /// If this option is not configured, pings are not sent on an interval.
    ///
    /// If the `ping_timeout` is not set, pings are still sent but there is no expectation of pong
    /// response times.
    ///
    /// [ping]: https://www.rfc-editor.org/rfc/rfc6455#section-5.5.2
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::examples = 30))]
    pub ping_interval: Option<NonZeroU64>,

    /// The number of seconds to wait for a [Pong][pong] response from the remote peer.
    ///
    /// If a response is not received within this time, the connection is re-established.
    ///
    /// [pong]: https://www.rfc-editor.org/rfc/rfc6455#section-5.5.3
    // NOTE: this option is not relevant if the `ping_interval` is not configured.
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::examples = 5))]
    pub ping_timeout: Option<NonZeroU64>,

    /// TLS configuration.
    pub tls: Option<TlsEnableableConfig>,

    /// HTTP Authentication.
    pub auth: Option<Auth>,
}

impl Default for WebSocketCommonConfig {
    fn default() -> Self {
        Self {
            uri: "ws://127.0.0.1:8080".to_owned(),
            headers: HashMap::default(),
            ping_interval: None,
            ping_timeout: None,
            tls: None,
            auth: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_stream::StreamExt;
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };
    use vector_lib::tls::MaybeTls;

    use crate::test_util::addr::next_addr;

    use super::*;

    #[test]
    fn connector_parse_headers_invalid_header() {
        // Empty header name is invalid
        assert!(matches!(
            WebSocketConnector::parse_headers(&HashMap::from_iter([(
                String::default(),
                Vec::from_iter(["test-header-with-empty-name".to_string()])
            )]))
            .expect_err("parsing invalid header name should fail"),
            WebSocketError::InvalidHeaderName { .. }
        ));
        assert!(matches!(
            WebSocketConnector::parse_headers(&HashMap::from_iter([(
                "test-header".to_string(),
                Vec::from_iter(["invalid header value \x02".to_string()])
            )]))
            .expect_err("parsing invalid header value should fail"),
            WebSocketError::InvalidHeaderValue { .. }
        ));
    }

    #[cfg(feature = "sinks-websocket")]
    #[tokio::test]
    async fn sink_uses_a_small_read_buffer_without_limiting_frames() {
        use futures::SinkExt;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}", listener.local_addr().unwrap());
        let connector = WebSocketConnector::from_validated(
            WebSocketConnector::parse_uri(&uri).unwrap(),
            MaybeTls::Raw(()),
            None,
            HeaderMap::new(),
        );
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ws.send(Message::binary(vec![42; 8192])).await.unwrap();
        });

        let mut client = time::timeout(Duration::from_secs(5), connector.connect_backoff())
            .await
            .unwrap();
        assert_eq!(client.get_config().read_buffer_size, 4096);
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::binary(vec![42; 8192])
        );
        server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connector_sends_custom_headers_in_connection_request() {
        // Start server
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        let header_callback = |req: &Request, response: Response| {
            assert_eq!(
                req.headers().get("test-header").expect(
                    "test-header should be present in
            connection request"
                ),
                "test-header-value"
            );
            Ok(response)
        };

        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                // Accept the connection to establish the WebSocket.
                let mut websocket = accept_hdr_async(stream, header_callback)
                    .await
                    .expect("Failed to accept");
                // Simply wait forever without responding to pings.
                while websocket.next().await.is_some() {
                    // Do nothing
                }
            }
        });

        WebSocketConnector::from_validated(
            WebSocketConnector::parse_uri(&server_addr).unwrap(),
            MaybeTls::Raw(()),
            None,
            WebSocketConnector::parse_headers(&HashMap::from_iter([(
                "test-header".to_string(),
                Vec::from_iter(["test-header-value".to_string()]),
            )]))
            .unwrap(),
        )
        .connect(WebSocketConfig::default())
        .await
        .expect("connection should succeed");
    }
}
