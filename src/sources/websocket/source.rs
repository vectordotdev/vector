use std::{borrow::Cow, fs, num::NonZeroU64, path::PathBuf, pin::Pin, sync::Arc};

use arc_swap::{ArcSwap, ArcSwapAny};
use url::form_urlencoded;
use vector_lib::internal_event::{emit, register};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{
    Sink, Stream, StreamExt, TryFutureExt,
    future::{self, OptionFuture},
    pin_mut,
    sink::SinkExt,
};
use sha2::{Digest, Sha256};
use snafu::Snafu;
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncWriteExt,
    sync::oneshot,
    time::{self, Duration, Instant, interval_at},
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

fn replay_uri_hash(uri: &str) -> String {
    // A configured URI can include credentials in its query string.
    format!("{:x}", Sha256::digest(uri.as_bytes()))
}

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
                let (uri_hash, message_id) = match fs::read_to_string(&path).map(|contents| {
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
                                    "Message replay checkpoint directory ({}) doesn't exist. Check the configured replay data directory.",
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
                if uri_hash == replay_uri_hash(&config.common.uri) {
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
        })
    }

    pub(crate) async fn run(self, cx: SourceContext) -> Result<(), WebSocketSourceError> {
        let this = Arc::new(self);
        let _open_token = OpenGauge::new().open(|count| emit(ConnectionOpen { count }));
        let mut ping_manager = PingManager::new(&this.config);

        let mut out = cx.out;

        let (ws_sink, ws_source) = this.connect(&mut out).await?;

        pin_mut!(ws_sink, ws_source);

        let mut persistence_tasks = tokio::task::JoinSet::new();
        let (stop_persistence, stop_persistence_rx) = oneshot::channel();
        if let Some(period) = this
            .config
            .replay
            .as_ref()
            .and_then(|r| r.persist_interval_secs)
            .map(NonZeroU64::get)
            .map(Duration::from_secs)
        {
            persistence_tasks
                .spawn(Arc::clone(&this).persist_checkpoints(period, stop_persistence_rx));
        }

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

                    res = this.reconnect(&mut out, &mut ws_sink, &mut ws_source) => {
                        if res.is_err() {
                            break;
                        }
                    }
                }

                ping_manager = PingManager::new(&this.config);
            }
        }

        drop(stop_persistence);
        persistence_tasks.join_next().await;
        this.store_last_message_id().await;
        Ok(())
    }

    async fn persist_checkpoints(
        self: Arc<Self>,
        period: Duration,
        mut stop: oneshot::Receiver<()>,
    ) {
        let mut interval = interval_at(Instant::now() + period, period);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                _ = interval.tick() => self.store_last_message_id().await,
            }
        }
    }

    async fn store_last_message_id(&self) {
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

                if let Err(err) = future::ready(
                    NamedTempFile::new_in(parent)
                        .map(NamedTempFile::into_parts)
                        .map(|(tempf, temp_path)| (tokio::fs::File::from_std(tempf), temp_path)),
                )
                .and_then(async |(mut tempf, temp_path)| {
                    tempf
                        .write_all(
                            format!(
                                "{}\n{}",
                                replay_uri_hash(&self.config.common.uri),
                                last_message_id
                            )
                            .as_bytes(),
                        )
                        .await?;
                    Ok((tempf, temp_path))
                })
                .and_then(async |(mut tempf, temp_path)| {
                    tempf.flush().await?;
                    tempf.sync_all().await?;
                    Ok((tempf, temp_path))
                })
                .and_then(async |(_, temp_path)| tokio::fs::rename(temp_path, path).await)
                .await
                {
                    error!(message = "Persisting last received message id failed.", %err);
                    return;
                }

                self.pending_last_received_message_id
                    .compare_and_swap(pending_last_received_message_id, Arc::new(None));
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
                        if let Some(last_message_id) = message_ids.last()
                            && self.last_received_message_id.load().as_ref().as_ref()
                                != Some(last_message_id)
                        {
                            let cursor = Arc::new(Some(last_message_id.clone()));
                            self.last_received_message_id.store(Arc::clone(&cursor));
                            self.pending_last_received_message_id.store(cursor);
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
        // Create a new connector with `last_received` query param in the URL
        // If needed
        let last_received_message_connector =
            self.last_received_message_id
                .load()
                .as_ref() // Arc<T> -> &T
                .as_ref() // &Option<T> -> Option<&T>
                .and_then(|last_received_message_id| {
                    let (uri, query, fragment) = {
                        let (before_fragment, fragment) = match self.config.common.uri.split_once('#') {
                            Some((new_uri, fragment)) => (new_uri.to_string(), Some(fragment.to_string())),
                            None => (self.config.common.uri.clone(), None)
                        };
                        let (uri, query) = match before_fragment.split_once('?') {
                            Some((new_uri, query)) => (new_uri.to_string(), query.to_string()),
                            None => (before_fragment, String::default())
                        };
                        (uri, query, fragment)
                    };
                    let query = form_urlencoded::Serializer::new(query).append_pair(
                        LAST_RECEIVED_MESSAGE_ID_QUERY_PARAM_NAME,
                        last_received_message_id).finish();
                    let new_uri = if let Some(fragment) = fragment {
                        format!("{uri}?{query}#{fragment}")
                    } else {
                        format!("{uri}?{query}")
                    };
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
    use tempfile::TempDir;
    use tokio::{
        net::TcpListener,
        pin,
        time::{Duration, sleep, timeout},
    };
    use tokio_tungstenite::{
        accept_async, accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{ErrorResponse, Request, Response},
            protocol::frame::{CloseFrame, coding::CloseCode},
        },
    };
    use url::Url;
    use vector_lib::{codecs::decoding::DeserializerConfig, source_sender::SourceSender};

    use crate::{
        common::websocket::WebSocketCommonConfig,
        config::{SourceConfig, SourceContext},
        sources::websocket::{
            config::{MessageReplayConfig, PongMessage, WebSocketConfig},
            source::{LAST_RECEIVED_MESSAGE_ID_FILE_NAME, replay_uri_hash},
        },
        test_util::{
            self,
            addr::next_addr,
            components::{
                SOURCE_TAGS, run_and_assert_source_compliance, run_and_assert_source_compliance_n,
                run_and_assert_source_error,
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
            websocket.send(Message::text("message1")).await.unwrap();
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
            websocket.send(Message::text("message2")).await.unwrap();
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
            format!("{}\nmessage2", replay_uri_hash(&server_addr))
        );
    }

    #[tokio::test]
    async fn websocket_ignores_persisted_last_received_message_if_uri_changes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let original_uri = format!("ws://{addr}/original");
        let changed_uri = format!("ws://{addr}/changed");

        let data_dir = TempDir::new().unwrap();
        let source_dir = data_dir.path().join("default");
        std::fs::create_dir(&source_dir).unwrap();
        std::fs::write(
            source_dir.join(LAST_RECEIVED_MESSAGE_ID_FILE_NAME),
            format!("{}\nmessage1", replay_uri_hash(&original_uri)),
        )
        .unwrap();

        let replay = MessageReplayConfig {
            message_id_path: ".".into(),
            data_dir: Some(data_dir.path().to_owned()),
            persist_interval_secs: NonZeroU64::new(3600),
        };

        for (uri, expected_target) in [
            (&original_uri, "/original?last_received=message1"),
            (&changed_uri, "/changed"),
        ] {
            let mut config = make_config(uri);
            config.replay = Some(replay.clone());
            let serve = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket =
                    accept_hdr_async(stream, |request: &Request, response: Response| {
                        assert_eq!(
                            request.uri().path_and_query().unwrap().as_str(),
                            expected_target,
                        );
                        Ok(response)
                    })
                    .await
                    .unwrap();
                websocket.send(Message::text("message2")).await.unwrap();
                // Keep the connection open until the source has received the event.
                websocket
            };

            let (events, _connection) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    run_and_assert_source_compliance_n(config, 1, &SOURCE_TAGS),
                    serve,
                )
            })
            .await
            .expect("source did not receive a message");
            assert_eq!(events[0].as_log()["message"], "message2".into());
        }
    }

    #[cfg(feature = "sinks-websocket_server")]
    mod replay_with_server {
        use futures::{Stream, StreamExt, channel::mpsc};
        use stream_cancel::Trigger;
        use tempfile::TempDir;
        use tokio::{
            io::copy_bidirectional,
            net::{TcpListener, TcpStream},
            sync::oneshot,
            task::JoinHandle,
            time::{Duration, timeout},
        };

        use super::{
            DeserializerConfig, JsonDeserializerConfig, LAST_RECEIVED_MESSAGE_ID_FILE_NAME,
            MessageReplayConfig, NonZeroU64, WebSocketConfig, make_config, replay_uri_hash,
        };
        use crate::{
            SourceSender,
            config::{SinkContext, SourceConfig, SourceContext, ValidatedSink},
            event::{Event, EventArray, LogEvent},
            shutdown::ShutdownSignal,
            sinks::websocket_server::WebSocketListenerSinkConfig,
            test_util::{addr::next_addr, wait_for_tcp},
        };

        async fn start_source(
            config: &WebSocketConfig,
        ) -> (
            Trigger,
            impl Stream<Item = Event> + Unpin,
            JoinHandle<crate::Result<()>>,
        ) {
            let (shutdown, signal, _) = ShutdownSignal::new_wired();
            let (out, events) = SourceSender::new_test();
            let mut context = SourceContext::new_test(out, None);
            context.shutdown = signal;
            let source = config.build(context).await.unwrap();
            (shutdown, events, tokio::spawn(source))
        }

        async fn receive_log(
            events: &mut (impl Stream<Item = Event> + Unpin),
            message: &str,
        ) -> LogEvent {
            let log = timeout(Duration::from_secs(5), events.next())
                .await
                .expect("source did not replay the buffered event")
                .unwrap()
                .into_log();
            assert_eq!(log["message"], message.into());
            log
        }

        #[tokio::test]
        async fn replays_after_reconnect_and_restart() {
            let (_guard, server_addr) = next_addr();
            let sink_config: WebSocketListenerSinkConfig = serde_yaml::from_str(&format!(
                "address: {server_addr}\nencoding: {{ codec: json }}\nmessage_buffering: {{ max_events: 16, message_id_path: .message_id }}"
            ))
            .unwrap();
            let validated = sink_config.validate().unwrap();
            let (sink, _) = sink_config
                .build(&validated, SinkContext::default())
                .await
                .unwrap();
            let (input, rx) = mpsc::unbounded::<EventArray>();
            let sink_task = tokio::spawn(sink.run(rx));
            wait_for_tcp(server_addr).await;

            // An independent client confirms each event has entered the server's buffer.
            let (mut observer, _) =
                tokio_tungstenite::connect_async(format!("ws://{server_addr}/?last_received=0"))
                    .await
                    .unwrap();
            let mut buffer = async |message: &'static str| {
                input
                    .unbounded_send(LogEvent::from(message).into())
                    .unwrap();
                timeout(Duration::from_secs(5), observer.next())
                    .await
                    .expect("server did not buffer the event")
                    .unwrap()
                    .unwrap();
            };

            // Interrupt only the source's TCP connection, leaving the actual sink
            // and its replay buffer running while another event arrives.
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let uri = format!("ws://{}/?stream=test", proxy.local_addr().unwrap());
            let (disconnect, disconnected) = oneshot::channel::<()>();
            let (offline_tx, offline) = oneshot::channel();
            let (resume, resumed) = oneshot::channel::<()>();
            let proxy_task = tokio::spawn(async move {
                {
                    let (mut client, _) = proxy.accept().await.unwrap();
                    let mut server = TcpStream::connect(server_addr).await.unwrap();
                    tokio::select! {
                        _ = disconnected => {}
                        result = copy_bidirectional(&mut client, &mut server) => {
                            panic!("initial TCP relay ended early: {result:?}");
                        }
                    }
                }
                offline_tx.send(()).unwrap();
                resumed.await.unwrap();
                while let Ok((mut client, _)) = proxy.accept().await {
                    let mut server = TcpStream::connect(server_addr).await.unwrap();
                    _ = copy_bidirectional(&mut client, &mut server).await;
                }
            });

            let data_dir = TempDir::new().unwrap();
            let source_dir = data_dir.path().join("default");
            std::fs::create_dir(&source_dir).unwrap();
            let checkpoint = source_dir.join(LAST_RECEIVED_MESSAGE_ID_FILE_NAME);
            let uri_hash = replay_uri_hash(&uri);
            // Seed the server's replay-from-start sentinel so no timing-dependent
            // wait is needed between opening the first source and buffering a record.
            let initial = format!("{uri_hash}\n0");
            std::fs::write(&checkpoint, &initial).unwrap();

            let mut config = make_config(&uri);
            config.decoding = DeserializerConfig::Json(JsonDeserializerConfig::default());
            config.replay = Some(MessageReplayConfig {
                message_id_path: ".message_id".into(),
                data_dir: Some(data_dir.path().to_path_buf()),
                persist_interval_secs: NonZeroU64::new(3600),
            });

            buffer("initial").await;
            let (shutdown, mut events, source_task) = start_source(&config).await;
            receive_log(&mut events, "initial").await;
            disconnect.send(()).unwrap();
            timeout(Duration::from_secs(5), offline)
                .await
                .unwrap()
                .unwrap();
            buffer("during reconnect").await;
            resume.send(()).unwrap();
            let replayed = receive_log(&mut events, "during reconnect").await;
            assert_eq!(std::fs::read_to_string(&checkpoint).unwrap(), initial);

            drop(shutdown);
            timeout(Duration::from_secs(5), source_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let last_id = replayed["message_id"].to_string_lossy();
            assert_eq!(
                std::fs::read_to_string(checkpoint).unwrap(),
                format!("{uri_hash}\n{last_id}"),
            );

            buffer("during shutdown").await;
            let (shutdown, mut events, source_task) = start_source(&config).await;
            receive_log(&mut events, "during shutdown").await;
            drop(shutdown);
            timeout(Duration::from_secs(5), source_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();

            proxy_task.abort();
            drop(input);
            sink_task.await.unwrap().unwrap();
        }
    }
}
