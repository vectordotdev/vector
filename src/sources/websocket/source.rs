use arc_swap::{ArcSwap, ArcSwapAny};
use std::{borrow::Cow, fs, num::NonZeroU64, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use tokio_stream::wrappers::IntervalStream;
use vector_lib::internal_event::{emit, register};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{Sink, Stream, StreamExt, pin_mut, sink::SinkExt, stream};
use snafu::Snafu;
use tempfile::NamedTempFile;
use tokio::{
    sync::Mutex,
    time::{self, Instant, interval},
};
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
use vrl::core::Value;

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

const LAST_RECEIVED_MESSAGE_ID_FILE_NAME: &str = "last_received_message_id";
pub(crate) const LAST_RECEIVED_MESSAGE_ID_QUERY_PARAM_NAME: &str = "last_received";

pub(crate) struct WebSocketSourceParams {
    pub connector: WebSocketConnector,
    pub decoder: Decoder,
    pub log_namespace: LogNamespace,
    pub data_dir: Option<PathBuf>,
}

pub(crate) struct WebSocketSource {
    config: WebSocketConfig,
    params: WebSocketSourceParams,
    last_received_message_id: ArcSwap<Option<String>>,
    /// Holds last received non-persisted message ID
    pending_last_received_message_id: ArcSwap<Option<String>>,
    last_received_message_id_persist_guard: Mutex<()>,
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
    pub(crate) fn new(
        config: WebSocketConfig,
        params: WebSocketSourceParams,
    ) -> crate::Result<Self> {
        let last_received_message_id = 'restore: {
            if let Some(path) = params
                .data_dir
                .as_ref()
                .map(|p| p.join(LAST_RECEIVED_MESSAGE_ID_FILE_NAME))
            {
                let (uri, message_id) = match fs::read_to_string(&path).map(|contents| {
                    contents
                        .split_once('\n')
                        .map(|(l, r)| (l.to_string(), r.to_string()))
                }) {
                    Ok(Some(values)) => values,
                    Ok(None) => {
                        warn!("Invalid format found in message replay persistence file. Ignoring.");
                        break 'restore None;
                    }
                    Err(err) => match err.kind() {
                        std::io::ErrorKind::NotFound => {
                            if let Some(parent) = path.parent()
                                && parent != ""
                                && !fs::metadata(parent).is_ok_and(|m| m.is_dir())
                            {
                                return Err(format!(
                                    "Message replay persistence path directory ({}) doesn't exist. This will prevent persisting last received message. Fix the `persistence_path` to ensure export works.",
                                    parent.to_str().unwrap_or(""),
                                )
                                .into());
                            }
                            break 'restore None;
                        }
                        _ => {
                            return Err(format!(
                                "Couldn't open \"{}\" to read latest message received. {}",
                                path.to_str().unwrap_or(""),
                                err
                            )
                            .into());
                        }
                    },
                };
                if uri == config.common.uri {
                    Some(message_id)
                } else {
                    warn!("URI has changed and the persisted message replay file is ignored.");
                    None
                }
            } else {
                None
            }
        };
        Ok(Self {
            config,
            params,
            last_received_message_id: ArcSwap::from_pointee(last_received_message_id),
            pending_last_received_message_id: ArcSwap::from_pointee(None),
            last_received_message_id_persist_guard: Mutex::new(()),
        })
    }

    pub(crate) async fn run(self, cx: SourceContext) -> Result<(), WebSocketSourceError> {
        let this = Arc::new(self);
        let _open_token = OpenGauge::new().open(|count| emit(ConnectionOpen { count }));
        let mut ping_manager = PingManager::new(&this.config);

        let mut out = cx.out;

        let (ws_sink, ws_source) = this.connect(&mut out).await?;

        pin_mut!(ws_sink, ws_source);

        let mut persist_interval: Pin<Box<dyn Stream<Item = Instant> + Send>> = this
            .config
            .replay
            .clone()
            .and_then(|r| r.persist_interval_secs)
            .map(NonZeroU64::get)
            .map(Duration::from_secs)
            .map_or::<Pin<Box<dyn Stream<Item = Instant> + Send>>, _>(
                Box::pin(stream::empty()),
                |d| Box::pin(IntervalStream::new(interval(d))),
            );

        let mut persistence_tasks = tokio::task::JoinSet::new();
        let persistence_task_this = Arc::clone(&this);
        persistence_tasks.spawn(async move {
            while persist_interval.next().await.is_some() {
                persistence_task_this.store_last_message_id().await;
            }
        });

        loop {
            let result = tokio::select! {
                _ = cx.shutdown.clone() => {
                    info!("Received shutdown signal.");
                    break;
                },

                res = ping_manager.tick(&mut ws_sink) => res,

                Some(msg_result) = ws_source.next() => {
                    match msg_result {
                        Ok(msg) => this.handle_message(msg, &mut ping_manager, &mut out).await,
                        Err(error) => {
                            emit(WebSocketReceiveError { error: &error });
                            Err(WebSocketSourceError::Tungstenite { source: error })
                        }
                    }
                }
            };

            if let Err(error) = result {
                // Store last_message_id early, in case reconnect takes too long, or we exit early
                // due to some unrecoverable error
                this.store_last_message_id().await;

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
                        return Err(error);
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

                if this
                    .reconnect(&mut out, &mut ws_sink, &mut ws_source)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }

        persistence_tasks.abort_all();
        this.store_last_message_id().await;
        Ok(())
    }

    async fn store_last_message_id(&self) {
        // Ensure only 1 thread is storing at a time, to prevent loss of latest ID
        let _guard = self.last_received_message_id_persist_guard.lock().await;
        let pending_last_received_message_id =
            ArcSwapAny::load(&self.pending_last_received_message_id);
        if let Some(path) = self
            .params
            .data_dir
            .as_ref()
            .map(|p| p.join(LAST_RECEIVED_MESSAGE_ID_FILE_NAME))
            && let Some(ref last_message_id) = **pending_last_received_message_id
        {
            let mut parent = path.clone();

            if parent.pop() {
                if parent == *"" {
                    parent = ".".into();
                }

                match NamedTempFile::new_in(parent) {
                    Ok(temp) => {
                        if let Err(err) = tokio::fs::write(
                            temp.path(),
                            format!("{}\n{}", self.config.common.uri, last_message_id),
                        )
                        .await
                        {
                            error!(message = "Persisting last received message id failed.", %err);
                            return;
                        }
                        if let Err(err) = temp.persist(path) {
                            error!(message = "Persisting last received message id failed.", %err);
                        } else {
                            self.pending_last_received_message_id
                                .compare_and_swap(pending_last_received_message_id, Arc::new(None));
                        }
                    }
                    Err(err) => warn!(
                        message = "Persisting last received message id failed. Couldn't open temporary file.", %err
                    ),
                }
            }
        }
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
                    self.process_message(&msg_txt, WebSocketKind::Text, out)
                        .await;
                }
                Ok(())
            }
            Message::Binary(msg_bytes) => {
                self.process_message(&msg_bytes, WebSocketKind::Binary, out)
                    .await;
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

                    // Extract message IDs to remember the last one and to send ACKs if needed
                    let message_ids = self.extract_message_ids(events.iter());

                    let events_with_meta = events.into_iter().map(|mut event| {
                        if let Event::Log(event) = &mut event {
                            self.add_metadata(event, now);
                        }
                        event
                    });

                    if let Err(error) = out.send_batch(events_with_meta).await {
                        error!(message = "Error sending events.", %error);
                    } else {
                        // We only care about the latest message ID, because it is used to replay
                        if let Some(last_message_id) = message_ids.last() {
                            self.last_received_message_id
                                .store(Arc::new(Some(last_message_id.clone())));
                            self.pending_last_received_message_id
                                .store(Arc::new(Some(last_message_id.clone())));
                        }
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

    fn extract_message_ids<'a>(&self, events: impl Iterator<Item = &'a Event>) -> Vec<String> {
        let mut message_ids = Vec::new();
        if let Some(replay_config) = &self.config.replay {
            message_ids.extend(events
                .filter_map(|event| {
                    if let Event::Log(event) = event {
                        event
                            .value()
                            .get(&replay_config.message_id_path)
                            .filter(|value| matches!(value, Value::Bytes(_) | Value::String(_)))
                            .or_else(|| {
                                event
                                    .get_message()
                                    .and_then(|message| message.get(&replay_config.message_id_path))
                            })
                            .and_then(|v| {
                                v.try_bytes_utf8_lossy()
                                    .inspect_err(|err| debug!(message = "Message ID is not a valid string.", %err))
                                    .ok()
                            })
                            .map(Cow::into_owned)
                    } else {
                        None
                    }
                }));
        }
        message_ids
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
        // Create a new connector with `last_received` query param in the URL
        // If needed
        let last_received_message_connector =
            self.last_received_message_id
                .load()
                .as_ref() // Arc<T> -> &T
                .as_ref() // &Option<T> -> Option<&T>
                .and_then(|last_received_message_id| {
                    let mut new_uri = url::Url::parse(&self.config.common.uri).ok()?;
                    new_uri.query_pairs_mut().append_pair(
                        LAST_RECEIVED_MESSAGE_ID_QUERY_PARAM_NAME,
                        last_received_message_id,
                    );
                    let new_uri = WebSocketConnector::parse_uri(new_uri.as_str())
                        .inspect_err(|err| {
                            warn!(message = "Sending last_received message ID to the server failed.", %err);
                        })
                        .ok()?;
                    Some(self.params.connector.clone().with_new_uri(new_uri))
                });
        let connector = if self.config.replay.is_some() {
            last_received_message_connector
                .as_ref()
                .unwrap_or(&self.params.connector)
        } else {
            &self.params.connector
        };
        let ws_stream = connector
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
    waiting_for_pong: bool,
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
            waiting_for_pong: false,
            message: ping_message,
        }
    }

    const fn record_pong(&mut self) {
        self.waiting_for_pong = false;
    }

    async fn tick(&mut self, ws_sink: &mut WebSocketSink) -> Result<(), WebSocketSourceError> {
        self.interval.tick().await;

        if self.waiting_for_pong {
            return Err(WebSocketSourceError::PongTimeout);
        }

        ws_sink.send(self.message.clone()).await.map_err(|error| {
            emit(WebSocketSendError { error: &error });
            WebSocketSourceError::Tungstenite { source: error }
        })?;

        self.waiting_for_pong = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use std::num::NonZeroU64;
    use vector_lib::codecs::decoding::JsonDeserializerConfig;

    use futures::{StreamExt, sink::SinkExt};
    use tempfile::TempDir;
    use tokio::{net::TcpListener, time::Duration};
    use tokio_tungstenite::{
        accept_async, accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{ErrorResponse, Request, Response},
            protocol::frame::{CloseFrame, coding::CloseCode},
        },
    };
    use url::Url;
    use vector_lib::codecs::decoding::DeserializerConfig;

    use crate::{
        common::websocket::WebSocketCommonConfig,
        sources::websocket::{
            config::{MessageReplayConfig, PongMessage, WebSocketConfig},
            source::LAST_RECEIVED_MESSAGE_ID_FILE_NAME,
        },
        test_util::{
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
            if let Ok((stream, _)) = listener.accept().await {
                // Accept the connection to establish the WebSocket.
                let mut websocket = accept_async(stream).await.expect("Failed to accept");
                // Simply wait forever without responding to pings.
                while websocket.next().await.is_some() {
                    // Do nothing
                }
            }
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_source_exits_on_pong_timeout() {
        let server_addr = start_unresponsive_server().await;

        let mut config = make_config(&server_addr);
        config.common.ping_interval = NonZeroU64::new(3);
        config.common.ping_timeout = NonZeroU64::new(1);
        config.ping_message = Some("ping".to_string());
        config.pong_message = Some(PongMessage::Simple("pong".to_string()));

        // The source should fail because the server never sends a pong.
        run_and_assert_source_error(config, Duration::from_secs(5), &SOURCE_TAGS).await;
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

    async fn start_reconnect_server_with_last_received() -> String {
        let (_guard, addr) = next_addr();
        let listener = TcpListener::bind(&addr).await.expect("Failed to bind");
        let server_addr = format!("ws://{}/", listener.local_addr().unwrap());

        tokio::spawn(async move {
            // First connection - no last message received
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_hdr_async(stream, move |req: &Request, res: Response| {
                if req.uri().query().is_some() {
                    return Err(ErrorResponse::new(Some(
                        "found unexpected last_received param".to_string(),
                    )));
                }
                Ok(res)
            })
            .await
            .expect("Failed to accept");
            websocket
                .send(Message::text("message1".to_string()))
                .await
                .unwrap();
            // Close the connection to force a reconnect from the client
            websocket.close(None).await.unwrap();

            // Second connection
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_hdr_async(stream, move |req: &Request, res: Response| {
                let Some(query_params) = req.uri().query() else {
                    return Err(ErrorResponse::new(Some(
                        "missing last_received".to_string(),
                    )));
                };
                if !query_params.contains("last_received=message1") {
                    return Err(ErrorResponse::new(Some(
                        "missing last_received".to_string(),
                    )));
                }
                Ok(res)
            })
            .await
            .expect("Failed to accept");
            websocket
                .send(Message::text("message2".to_string()))
                .await
                .unwrap();
            let _ = websocket.next().await;
        });

        server_addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_can_send_last_received_message_on_reconnect() {
        let server_addr = start_reconnect_server_with_last_received().await;
        let mut config = make_config(&server_addr);
        config.replay = Some(MessageReplayConfig {
            message_id_path: ".".into(),
            data_dir: None,
            persist_interval_secs: None,
        });

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        assert_eq!(2, events.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_can_persist_last_received_message_in_a_file() {
        let server_addr = start_reconnect_server_with_last_received().await;
        let mut config = make_config(&server_addr);
        let temp_dir = TempDir::new().unwrap();
        config.replay = Some(MessageReplayConfig {
            message_id_path: ".".into(),
            data_dir: temp_dir.path().to_owned().into(),
            persist_interval_secs: NonZeroU64::new(1),
        });

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        assert_eq!(events.len(), 2);

        // Check stored last_message_id
        assert_eq!(
            std::fs::read_to_string(
                temp_dir
                    .path()
                    .join("default")
                    .join(LAST_RECEIVED_MESSAGE_ID_FILE_NAME)
            )
            .unwrap(),
            format!("{}\n{}", server_addr, "message2")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_ignores_persisted_last_received_message_if_uri_changes() {
        let server_addr = start_reconnect_server_with_last_received().await;
        let mut config = make_config(&server_addr);
        let temp_dir = TempDir::new().unwrap();
        config.replay = Some(MessageReplayConfig {
            message_id_path: ".".into(),
            data_dir: temp_dir.path().to_owned().into(),
            persist_interval_secs: NonZeroU64::new(1),
        });

        let events =
            run_and_assert_source_compliance(config.clone(), Duration::from_secs(2), &SOURCE_TAGS)
                .await;

        assert!(!events.is_empty(), "No events received from source");
        assert_eq!(events.len(), 2);

        // Now that we have some events, we will send last_received query param
        // The configured server will reject intial connection with last_received query param
        run_and_assert_source_error(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        let server_addr = start_reconnect_server_with_last_received().await;
        let mut config = make_config(&server_addr);
        config.replay = Some(MessageReplayConfig {
            message_id_path: ".".into(),
            data_dir: temp_dir.path().to_owned().into(),
            persist_interval_secs: NonZeroU64::new(1),
        });

        // Another run but with exactly same events. URI has changed though, meaning we should get
        // the same events as on first connection

        let events =
            run_and_assert_source_compliance(config, Duration::from_secs(2), &SOURCE_TAGS).await;

        assert!(!events.is_empty(), "No events received from source");
        assert_eq!(events.len(), 2);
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
