use std::pin::Pin;
use vector_lib::internal_event::{emit, register};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{Sink, Stream, StreamExt, future::OptionFuture, pin_mut, sink::SinkExt};
use snafu::Snafu;
use tokio::time::{self, Duration, Instant};
use tokio_tungstenite::tungstenite::{
    Message, error::Error as TungsteniteError, protocol::CloseFrame,
};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::DecoderFramedRead,
    config::LogNamespace,
    event::{Event, LogEvent},
    internal_event::{CountByteSize, EventsReceived, InternalEventHandle as _},
};

use crate::{
    SourceSender,
    codecs::Decoder,
    common::websocket::{PingInterval, WebSocketConnector, is_closed},
    config::SourceContext,
    internal_events::{
        ConnectionOpen, OpenGauge, PROTOCOL, WebSocketBytesReceived,
        WebSocketConnectionFailedError, WebSocketConnectionShutdown, WebSocketKind,
        WebSocketMessageReceived, WebSocketReceiveError, WebSocketSendError,
    },
    sources::websocket::config::WebSocketConfig,
    vector_lib::codecs::StreamDecodingError,
};

macro_rules! fail_with_event {
    ($context:expr_2021) => {{
        emit(WebSocketConnectionFailedError {
            error: Box::new($context.build()),
        });
        return $context.fail();
    }};
}

type WebSocketSink = Pin<Box<dyn Sink<Message, Error = TungsteniteError> + Send>>;
type WebSocketStream = Pin<Box<dyn Stream<Item = Result<Message, TungsteniteError>> + Send>>;

pub(crate) struct WebSocketSourceParams {
    pub connector: WebSocketConnector,
    pub decoder: Decoder,
    pub log_namespace: LogNamespace,
}

pub(crate) struct WebSocketSource {
    config: WebSocketConfig,
    params: WebSocketSourceParams,
}

#[derive(Debug, Snafu)]
pub enum WebSocketSourceError {
    #[snafu(display("Connection attempt timed out"))]
    ConnectTimeout,

    #[snafu(display("Server did not respond to the initial message in time"))]
    InitialMessageTimeout,

    #[snafu(display(
        "The connection was closed after sending the initial message, but before a response."
    ))]
    ConnectionClosedPrematurely,

    #[snafu(display("Connection closed by server with code '{}' and reason: '{}'", frame.code, frame.reason))]
    RemoteClosed { frame: CloseFrame },

    #[snafu(display("Connection closed by server without a close frame"))]
    RemoteClosedEmpty,

    #[snafu(display("Connection timed out while waiting for a pong response"))]
    PongTimeout,

    #[snafu(display("A WebSocket error occurred: {}", source))]
    Tungstenite { source: TungsteniteError },
}

impl WebSocketSource {
    pub(crate) const fn new(config: WebSocketConfig, params: WebSocketSourceParams) -> Self {
        Self { config, params }
    }

    pub(crate) async fn run(self, cx: SourceContext) -> Result<(), WebSocketSourceError> {
        let _open_token = OpenGauge::new().open(|count| emit(ConnectionOpen { count }));
        let mut ping_manager = PingManager::new(&self.config);

        let mut out = cx.out;

        let (ws_sink, ws_source) = self.connect(&mut out).await?;

        pin_mut!(ws_sink, ws_source);

        loop {
            let result = tokio::select! {
                _ = cx.shutdown.clone() => {
                    info!("Received shutdown signal.");
                    break;
                },

                res = ping_manager.tick(&mut ws_sink) => res,

                Some(msg_result) = ws_source.next() => {
                    match msg_result {
                        Ok(msg) => self.handle_message(msg, &mut ping_manager, &mut out).await,
                        Err(error) => {
                            emit(WebSocketReceiveError { error: &error });
                            Err(WebSocketSourceError::Tungstenite { source: error })
                        }
                    }
                }
            };

            if let Err(error) = result {
                match error {
                    WebSocketSourceError::RemoteClosed { frame } => {
                        warn!(
                            message = "Connection closed by server.",
                            code = %frame.code,
                            reason = %frame.reason
                        );
                        emit(WebSocketConnectionShutdown);
                    }
                    WebSocketSourceError::RemoteClosedEmpty => {
                        warn!("Connection closed by server without a close frame.");
                        emit(WebSocketConnectionShutdown);
                    }
                    WebSocketSourceError::PongTimeout => {
                        error!("Disconnecting due to pong timeout.");
                        emit(WebSocketReceiveError {
                            error: &TungsteniteError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "Pong timeout",
                            )),
                        });
                        emit(WebSocketConnectionShutdown);
                    }
                    WebSocketSourceError::Tungstenite { source: ws_err } => {
                        if is_closed(&ws_err) {
                            emit(WebSocketConnectionShutdown);
                        }
                        error!(message = "WebSocket connection error.", error = %ws_err);
                    }
                    // These errors should only happen during `connect` or `reconnect`,
                    // not in the main loop's result.
                    WebSocketSourceError::ConnectTimeout
                    | WebSocketSourceError::InitialMessageTimeout
                    | WebSocketSourceError::ConnectionClosedPrematurely => {
                        unreachable!(
                            "Encountered a connection-time error during runtime: {error:?}"
                        );
                    }
                }

                tokio::select! {
                    _ = cx.shutdown.clone() => {
                        info!("Received shutdown signal.");
                        break;
                    },

                    res = self.reconnect(&mut out, &mut ws_sink, &mut ws_source) => {
                        if res.is_err() {
                            break;
                        }
                    }
                }

                ping_manager = PingManager::new(&self.config);
            }
        }
        Ok(())
    }

    async fn handle_message(
        &self,
        msg: Message,
        ping_manager: &mut PingManager,
        out: &mut SourceSender,
    ) -> Result<(), WebSocketSourceError> {
        match msg {
            Message::Pong(_) => {
                ping_manager.record_pong();
                Ok(())
            }
            Message::Text(msg_txt) => {
                if self.is_custom_pong(&msg_txt) {
                    ping_manager.record_pong();
                    debug!("Received custom pong response.");
                } else {
                    let processing_start = Instant::now();
                    self.process_message(&msg_txt, WebSocketKind::Text, out)
                        .await;
                    ping_manager.extend_pong_timeout_by(processing_start.elapsed());
                }
                Ok(())
            }
            Message::Binary(msg_bytes) => {
                let processing_start = Instant::now();
                self.process_message(&msg_bytes, WebSocketKind::Binary, out)
                    .await;
                ping_manager.extend_pong_timeout_by(processing_start.elapsed());
                Ok(())
            }
            Message::Ping(_) => Ok(()),
            Message::Close(frame) => Self::handle_close_frame(frame),
            Message::Frame(_) => {
                warn!("Unsupported message type received: frame.");
                Ok(())
            }
        }
    }

    async fn process_message<T>(&self, payload: &T, kind: WebSocketKind, out: &mut SourceSender)
    where
        T: AsRef<[u8]> + ?Sized,
    {
        let payload_bytes = payload.as_ref();

        emit(WebSocketBytesReceived {
            byte_size: payload_bytes.len(),
            url: &self.config.common.uri,
            protocol: PROTOCOL,
            kind,
        });
        let mut stream = DecoderFramedRead::new(payload_bytes, self.params.decoder.clone());

        while let Some(result) = stream.next().await {
            match result {
                Ok((events, _)) => {
                    if events.is_empty() {
                        continue;
                    }

                    let event_count = events.len();
                    let byte_size = events.estimated_json_encoded_size_of();

                    register(EventsReceived).emit(CountByteSize(event_count, byte_size));
                    emit(WebSocketMessageReceived {
                        count: event_count,
                        byte_size,
                        url: &self.config.common.uri,
                        protocol: PROTOCOL,
                        kind,
                    });

                    let now = Utc::now();
                    let events_with_meta = events.into_iter().map(|mut event| {
                        if let Event::Log(event) = &mut event {
                            self.add_metadata(event, now);
                        }
                        event
                    });

                    if let Err(error) = out.send_batch(events_with_meta).await {
                        error!(message = "Error sending events.", %error);
                    }
                }
                Err(error) => {
                    if !error.can_continue() {
                        break;
                    }
                }
            }
        }
    }

    fn add_metadata(&self, event: &mut LogEvent, now: DateTime<Utc>) {
        self.params
            .log_namespace
            .insert_standard_vector_source_metadata(event, WebSocketConfig::NAME, now);
    }

    async fn reconnect(
        &self,
        out: &mut SourceSender,
        ws_sink: &mut WebSocketSink,
        ws_source: &mut WebSocketStream,
    ) -> Result<(), WebSocketSourceError> {
        info!("Reconnecting to WebSocket...");

        _ = time::timeout(self.config.connect_timeout_secs, ws_sink.close()).await;
        let (new_sink, new_source) = self.connect(out).await?;

        *ws_sink = new_sink;
        *ws_source = new_source;

        info!("Reconnected to Websocket.");

        Ok(())
    }

    async fn connect(
        &self,
        out: &mut SourceSender,
    ) -> Result<(WebSocketSink, WebSocketStream), WebSocketSourceError> {
        let (mut ws_sink, mut ws_source) = self.try_create_sink_and_stream().await?;

        if self.config.initial_message.is_some() {
            self.send_initial_message(&mut ws_sink, &mut ws_source, out)
                .await?;
        }

        Ok((ws_sink, ws_source))
    }

    async fn try_create_sink_and_stream(
        &self,
    ) -> Result<(WebSocketSink, WebSocketStream), WebSocketSourceError> {
        let ws_stream = self
            .params
            .connector
            .connect_backoff_with_timeout(self.config.connect_timeout_secs)
            .await;

        let (sink, stream) = ws_stream.split();

        Ok((Box::pin(sink), Box::pin(stream)))
    }

    async fn send_initial_message(
        &self,
        ws_sink: &mut WebSocketSink,
        ws_source: &mut WebSocketStream,
        out: &mut SourceSender,
    ) -> Result<(), WebSocketSourceError> {
        let initial_message = self.config.initial_message.as_ref().unwrap();
        ws_sink
            .send(Message::text(initial_message.clone()))
            .await
            .map_err(|error| {
                emit(WebSocketSendError { error: &error });
                WebSocketSourceError::Tungstenite { source: error }
            })?;

        debug!("Sent initial message, awaiting response from server.");

        let response =
            match time::timeout(self.config.initial_message_timeout_secs, ws_source.next()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => fail_with_event!(ConnectionClosedPrematurelySnafu),
                Err(_) => fail_with_event!(InitialMessageTimeoutSnafu),
            };

        let message = response.map_err(|source| {
            emit(WebSocketReceiveError { error: &source });
            WebSocketSourceError::Tungstenite { source }
        })?;

        match message {
            Message::Text(txt) => {
                self.process_message(&txt, WebSocketKind::Text, out).await;
                Ok(())
            }
            Message::Binary(bin) => {
                self.process_message(&bin, WebSocketKind::Binary, out).await;
                Ok(())
            }
            Message::Close(frame) => Self::handle_close_frame(frame),
            _ => Ok(()),
        }
    }

    fn handle_close_frame(frame: Option<CloseFrame>) -> Result<(), WebSocketSourceError> {
        let (error_message, specific_error) = match frame {
            Some(frame) => {
                let msg = format!(
                    "Connection closed by server with code '{}' and reason: '{}'",
                    frame.code, frame.reason
                );
                let err = WebSocketSourceError::RemoteClosed { frame };
                (msg, err)
            }
            None => (
                "Connection closed by server without a close frame".to_string(),
                WebSocketSourceError::RemoteClosedEmpty,
            ),
        };

        let error = TungsteniteError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            error_message,
        ));
        emit(WebSocketReceiveError { error: &error });

        Err(specific_error)
    }

    fn is_custom_pong(&self, msg_txt: &str) -> bool {
        match self.config.pong_message.as_ref() {
            Some(config) => config.matches(msg_txt),
            None => false,
        }
    }
}

struct PingManager {
    interval: PingInterval,
    ping_timeout: Option<Duration>,
    pong_deadline: Option<Instant>,
    message: Message,
}

impl PingManager {
    fn new(config: &WebSocketConfig) -> Self {
        let ping_message = if let Some(ping_msg) = &config.ping_message {
            Message::text(ping_msg.clone())
        } else {
            Message::Ping(Bytes::new())
        };

        Self {
            interval: PingInterval::new(config.common.ping_interval.map(u64::from)),
            ping_timeout: config
                .common
                .ping_timeout
                .map(u64::from)
                .map(Duration::from_secs),
            pong_deadline: None,
            message: ping_message,
        }
    }

    const fn record_pong(&mut self) {
        self.pong_deadline = None;
    }

    fn extend_pong_timeout_by(&mut self, extension: Duration) {
        if let Some(deadline) = self.pong_deadline {
            self.pong_deadline = Some(deadline + extension);
        }
    }

    async fn tick(&mut self, ws_sink: &mut WebSocketSink) -> Result<(), WebSocketSourceError> {
        tokio::select! {
            _ = self.interval.tick() => {}

            Some(()) = OptionFuture::from(self.pong_deadline.map(tokio::time::sleep_until)), if self.pong_deadline.is_some() => {
                return Err(WebSocketSourceError::PongTimeout);
            }
        }

        tokio::select! {
            res = ws_sink.send(self.message.clone()) => {
                if let Err(error) = res {
                    emit(WebSocketSendError { error: &error });
                    return Err(WebSocketSourceError::Tungstenite { source: error });
                }
            }

            _ = OptionFuture::from(self.pong_deadline.map(tokio::time::sleep_until)), if self.pong_deadline.is_some() => {
                return Err(WebSocketSourceError::PongTimeout);
            }
        }

        if self.pong_deadline.is_none()
            && let Some(ping_timeout) = self.ping_timeout
        {
            self.pong_deadline = Some(Instant::now() + ping_timeout);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use std::num::NonZeroU64;
    use tokio_stream::wrappers::IntervalStream;
    use vector_lib::{
        codecs::decoding::JsonDeserializerConfig, event::EventContainer, event_test_util,
    };

    use futures::{StreamExt, sink::SinkExt, stream::FusedStream};
    use tokio::{
        net::TcpListener,
        pin,
        time::{Duration, sleep},
    };
    use tokio_tungstenite::{
        accept_async, accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response},
            protocol::frame::{CloseFrame, coding::CloseCode},
        },
    };
    use url::Url;
    use vector_lib::{codecs::decoding::DeserializerConfig, source_sender::SourceSender};

    use crate::{
        common::websocket::WebSocketCommonConfig,
        config::{SourceConfig, SourceContext},
        sources::websocket::config::{PongMessage, WebSocketConfig},
        test_util::{
            self,
            addr::next_addr,
            components::{
                SOURCE_TAGS, run_and_assert_source_compliance, run_and_assert_source_error,
            },
        },
    };

    fn make_config(uri: &str) -> WebSocketConfig {
        WebSocketConfig {
            common: WebSocketCommonConfig {
                uri: Url::parse(uri).unwrap().to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Starts a WebSocket server that pushes a binary message to the first client.
    async fn start_binary_push_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");

            let binary_payload = br#"{"message": "binary data"}"#.as_slice();
            websocket
                .send(Message::binary(binary_payload))
                .await
                .unwrap();
        });

        server_addr
    }

    /// Starts a WebSocket server that pushes a message to the first client that connects.
    async fn start_push_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            // Accept one connection
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");

            // Immediately send a message to the connected client (which will be our source)
            websocket
                .send(Message::text("message from server"))
                .await
                .unwrap();
        });

        server_addr
    }

    /// Starts a WebSocket server that waits for an initial message from the client,
    /// and upon receiving it, sends a confirmation message back.
    async fn start_subscribe_server(initial_message: String, response_message: String) -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");

            // Wait for the initial message from the client
            if let Some(Ok(Message::Text(msg))) = websocket.next().await
                && msg == initial_message
            {
                // Received correct initial message, send response
                websocket
                    .send(Message::text(response_message))
                    .await
                    .unwrap();
            }
        });

        server_addr
    }

    async fn start_reconnect_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            // First connection
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");
            websocket
                .send(Message::text("first message"))
                .await
                .unwrap();
            // Close the connection to force a reconnect from the client
            websocket.close(None).await.unwrap();

            // Second connection
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");
            websocket
                .send(Message::text("second message"))
                .await
                .unwrap();
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_reconnects_after_disconnect() {
        let server_addr = start_reconnect_server().await;
        let config = make_config(&server_addr);

        // Run for a longer duration to allow for reconnection
        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(5), &SOURCE_TAGS).await;

        assert_eq!(
            events.len(),
            2,
            "Should have received messages from both connections"
        );

        let event = events[0].as_log();
        assert_eq!(event["message"], "first message".into());

        let event = events[1].as_log();
        assert_eq!(event["message"], "second message".into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_consume_binary_event() {
        let server_addr = start_binary_push_server().await;
        let mut config = make_config(&server_addr);
        let decoding = DeserializerConfig::Json(JsonDeserializerConfig::default());
        config.decoding = decoding;

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        let event = events[0].as_log();
        assert_eq!(event["message"], "binary data".into());
        assert_eq!(*event.get_source_type().unwrap(), "websocket".into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_consume_event() {
        let server_addr = start_push_server().await;
        let config = make_config(&server_addr);

        // Run the source, which will connect to the server and receive the pushed message.
        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        // Now assert that the event was received and is correct.
        assert!(!events.is_empty(), "No events received from source");
        let event = events[0].as_log();
        assert_eq!(event["message"], "message from server".into());
        assert_eq!(*event.get_source_type().unwrap(), "websocket".into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_sends_initial_message() {
        let initial_msg = "{\"action\":\"subscribe\",\"topic\":\"test\"}".to_string();
        let response_msg = "{\"status\":\"subscribed\",\"topic\":\"test\"}".to_string();
        let server_addr = start_subscribe_server(initial_msg.clone(), response_msg.clone()).await;

        let mut config = make_config(&server_addr);
        config.initial_message = Some(initial_msg);

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        let event = events[0].as_log();
        assert_eq!(event["message"], response_msg.into());
        assert_eq!(*event.get_source_type().unwrap(), "websocket".into());
    }

    async fn start_reject_initial_message_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");

            if websocket.next().await.is_some() {
                let close_frame = CloseFrame {
                    code: CloseCode::Error,
                    reason: "Simulated Internal Server Error".into(),
                };
                websocket.close(Some(close_frame)).await.ok(); // connection may already be gone
            }
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_exits_on_rejected_initial_message() {
        let server_addr = start_reject_initial_message_server().await;

        let mut config = make_config(&server_addr);
        config.initial_message = Some("hello, server!".to_string());
        config.initial_message_timeout_secs = Duration::from_secs(1);

        run_and_assert_source_error(config, Duration::from_secs(5), &SOURCE_TAGS).await;
    }

    async fn start_unresponsive_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    // Accept the connection to establish the WebSocket.
                    let mut websocket = accept_async(stream).await.expect("Failed to accept");
                    // Simply wait forever without responding to pings.
                    while websocket.next().await.is_some() {
                        // Do nothing
                    }
                }
            }
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_exits_on_pong_timeout() {
        let server_addr = start_unresponsive_server().await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(5);
        config.common.ping_timeout = NonZeroU64::new(1);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // The source should fail because the server never sends a pong.
        run_and_assert_source_error(config, Duration::from_secs(3), &SOURCE_TAGS).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_doesnt_exit_before_ping_timeout_with_multiple_pings() {
        let server_addr = start_unresponsive_server().await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(1);
        config.common.ping_timeout = NonZeroU64::new(3);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        test_util::components::init_test();
        let (tx, _) = SourceSender::new_test();
        let context = SourceContext::new_test(tx, None);

        let mut source = config
            .build(context)
            .await
            .expect("source should not fail to build");

        // When running for shorter than ping_timeout, we should not get pong timeout
        // Even though multiple pings were sent
        let source_timeout = tokio::time::sleep(Duration::from_secs(2));
        pin!(source_timeout);

        tokio::select! {
            () = &mut source_timeout => {}

            _ = &mut source => {
                panic!("Timeout should have occurred before source shut down")
            }
        }

        drop(source);

        assert_eq!(
            event_test_util::contains_name_count("Error"),
            0,
            "Unexpected component error"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_exits_on_pong_timeout_with_a_short_interval() {
        let server_addr = start_unresponsive_server().await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(1);
        config.common.ping_timeout = NonZeroU64::new(3);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // The source should fail because the server never sends a pong.
        run_and_assert_source_error(config, Duration::from_secs(5), &SOURCE_TAGS).await;
    }

    async fn start_responsive_on_reconnect_server(
        single_session: bool,
        extra_message_before_pong: bool,
    ) -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");
            websocket
                .send(Message::text("first message".to_string()))
                .await
                .unwrap();
            // Wait for first message
            _ = websocket.next().await.unwrap();
            // Wait a bit and then close the connection to force a reconnect
            tokio::time::sleep(Duration::from_millis(600)).await;
            if single_session {
                loop {
                    if websocket.next().await.is_none() && websocket.is_terminated() {
                        break;
                    }
                }
            } else {
                let close_frame = CloseFrame {
                    code: CloseCode::Error,
                    reason: "Reconnect please".into(),
                };
                websocket.close(Some(close_frame)).await.ok(); // connection may already be gone
            }

            // Wait for reconnect
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_async(stream).await.expect("Failed to accept");
            // Wait for first message
            _ = websocket.next().await.unwrap();
            // Wait a bit before sending back pong
            tokio::time::sleep(Duration::from_millis(600)).await;
            if extra_message_before_pong {
                websocket
                    .send(Message::text("extra message".to_string()))
                    .await
                    .unwrap();
            }
            websocket
                .send(Message::text("pong".to_string()))
                .await
                .unwrap();
            // And only then send the second message
            websocket
                .send(Message::text("second message".to_string()))
                .await
                .unwrap();
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_restarts_ping_timeout_on_reconnect() {
        let server_addr = start_responsive_on_reconnect_server(false, false).await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(6);
        config.common.ping_timeout = NonZeroU64::new(1);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // The source should work because the server sends back pong after reconnect
        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(3), &SOURCE_TAGS).await;

        assert_eq!(
            events.len(),
            2,
            "Should have received messages from both connections"
        );

        let event = events[0].as_log();
        assert_eq!(event["message"], "first message".into());

        let event = events[1].as_log();
        assert_eq!(event["message"], "second message".into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_restarts_ping_timeout_on_reconnect_when_servers_acceps_only_one_session()
     {
        let server_addr = start_responsive_on_reconnect_server(true, false).await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(6);
        config.common.ping_timeout = NonZeroU64::new(1);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // The source should work because the server sends back pong after reconnect
        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(3), &SOURCE_TAGS).await;

        assert_eq!(
            events.len(),
            2,
            "Should have received messages from both connections"
        );

        let event = events[0].as_log();
        assert_eq!(event["message"], "first message".into());

        let event = events[1].as_log();
        assert_eq!(event["message"], "second message".into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_extends_ping_timeout_by_time_lost_on_sending_events() {
        let server_addr = start_responsive_on_reconnect_server(false, true).await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(6);
        config.common.ping_timeout = NonZeroU64::new(1);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // Limited buffer size, to waste some time on sends
        let (tx, mut rx) = SourceSender::new_test_sender_with_options(1, None);
        let context = SourceContext::new_test(tx, None);

        let mut source = config
            .build(context)
            .await
            .expect("source should not fail to build");

        let source_timeout = sleep(Duration::from_secs(5));
        pin!(source_timeout);

        // We reconnect at ~0.6 secs, giving us another 1 sec for the pong to arrive
        // This gives some additional buffer, where source would definitely cause pong timeout, but
        // since the server is not the issue (it sends pong right after 2nd message), the pong
        // timeout deadline should be extended by these 2 seconds and the connection should stay
        // open
        let mut read_interval = IntervalStream::new(tokio::time::interval(Duration::from_secs(2)));
        read_interval.next().await;

        let mut events = Vec::new();

        loop {
            tokio::select! {
                () = &mut source_timeout => break,
                event = async {
                    read_interval.next().await;
                    rx.next().await
                } => {
                    if let Some(event) = event {
                        for ev in event.into_events() {
                            events.push(ev);
                        }
                    }
                },
                _ = &mut source => break,
            }
        }

        drop(source);

        // Drain any remaining events that we didn't get to before our timeout.
        while let Some(event) = rx.next().await {
            for ev in event.into_events() {
                events.push(ev);
            }
        }

        assert_eq!(
            events.len(),
            3,
            "Should have received messages from both connections"
        );

        let event = events[0].as_log();
        assert_eq!(event["message"], "first message".into());

        let event = events[1].as_log();
        assert_eq!(event["message"], "extra message".into());

        let event = events[2].as_log();
        assert_eq!(event["message"], "second message".into());
    }

    async fn start_blackhole_server() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (mut _socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_exits_on_connection_timeout() {
        let server_addr = start_blackhole_server().await;
        let mut config = make_config(&server_addr);
        config.connect_timeout_secs = Duration::from_secs(1);

        run_and_assert_source_error(config, Duration::from_secs(5), &SOURCE_TAGS).await;
    }

    /// Starts a WebSocket server that accepts a single subprotocol, sends a single message and disconnects.
    async fn start_subprotocol_server(subprotocol: String) -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}", listener.local_addr().unwrap());

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let protocol_callback = |_req: &Request, mut res: Response| {
                res.headers_mut().insert(
                    http::header::SEC_WEBSOCKET_PROTOCOL,
                    HeaderValue::from_str(&subprotocol).unwrap(),
                );
                Ok(res)
            };
            let mut websocket = accept_hdr_async(stream, protocol_callback)
                .await
                .expect("Failed to accept");
            websocket
                .send(Message::text("first message"))
                .await
                .unwrap();
            websocket.close(None).await.unwrap();
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_connects_successfully_with_multiple_protocol_headers() {
        let server_addr = start_subprotocol_server("wamp".to_string()).await;

        let mut config = make_config(&server_addr);
        config.common.headers.insert(
            "Sec-WebSocket-Protocol".to_string(),
            vec!["soap".to_string(), "wamp".to_string()],
        );

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        let event = events[0].as_log();
        assert_eq!(event["message"], "first message".into());
    }
}
