use std::{mem::discriminant, num::NonZeroUsize};

use chrono::Utc;
use futures::StreamExt;
use snafu::{ResultExt, Snafu};
use vector_lib::internal_event::{emit, register};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::{
        Decoder, DecoderFramedRead, DecodingConfig, StreamDecodingError,
        decoding::{DeserializerConfig, FramingConfig},
    },
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    internal_event::{
        ByteSize, BytesReceived, CountByteSize, InternalEventHandle as _, Protocol, Registered,
    },
    json_size::JsonSize,
    lookup::{OwnedValuePath, lookup_v2::OptionalValuePath, owned_value_path, path},
    source_sender::chunk_size_events,
};
use vrl::value::Kind;

use crate::{
    config::{GenerateConfig, SourceConfig, SourceContext, SourceOutput},
    event::Event,
    internal_events::{EventsReceived, StreamClosedError},
    serde::{default_decoding, default_framing_message_based},
};

mod channel;
mod list;
mod slowlog;

const KEY: &str = "key";

#[derive(Debug, Snafu)]
enum BuildError {
    #[snafu(display("Failed to build redis client: {}", source))]
    Client { source: redis::RedisError },
}

/// Data type to use for reading messages from Redis.
#[configurable_component]
#[derive(Copy, Clone, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum DataTypeConfig {
    /// The `list` data type.
    #[default]
    List,

    /// The `channel` data type.
    ///
    /// This is based on Redis' Pub/Sub capabilities.
    Channel,

    /// Poll the server-wide slow log with `SLOWLOG GET`, without clearing it.
    ///
    /// The first poll emits up to `slowlog.count` recent entries, oldest first. Later polls
    /// emit newer IDs. The cursor is in memory, so restarting Vector can replay entries.
    /// An empty log or a lower latest ID starts a new sequence. Redis restarts with
    /// overlapping IDs can go undetected and cause missed entries. Entries outside the
    /// requested window or evicted by Redis between polls are lost.
    ///
    /// Each poll has a 30-second deadline. On timeout the next poll reconnects.
    /// Each event includes `id`, `duration_us` and the `command` name. The Redis entry
    /// time is stored in `timestamp` in the Vector namespace. In the legacy namespace
    /// it uses `log_schema.timestamp_key`, including metadata paths such as
    /// `%event_time`. Disabling that key omits the timestamp. Event paths that
    /// start with `id`, `duration_us` or `command` would overwrite slow log fields
    /// and are rejected. Metadata paths must start with a named field other
    /// than `vector`. Vector uses `%vector` to identify its log namespace.
    /// The same rules apply to `log_schema.source_type_key`. Its path must not
    /// overwrite the timestamp or require a different container at a shared
    /// prefix. Use either absolute or end-relative indexes in a shared array.
    /// Arguments, keys and client details are discarded. The `key`, `redis_key`,
    /// `framing` and `decoding` options do not apply.
    Slowlog,
}

/// Options for the Redis `list` data type.
#[configurable_component]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub struct ListOption {
    method: Method,

    /// The maximum number of entries to read from the list per batch.
    ///
    /// The source blocks until at least one entry is available, then reads up to `batch_size - 1`
    /// more without waiting, so each batch costs two Redis commands (a blocking pop and a counted
    /// pop) and batches only fill up when entries are queued. Values greater than
    /// `1` use the `count` argument of `LPOP`/`RPOP`, which requires Redis 6.2 or newer. Older
    /// servers reject it; the source then logs a warning and reads one entry at a time.
    ///
    /// Entries are removed from the list as they are read, so up to `batch_size` entries can be
    /// lost if Vector stops unexpectedly before they are processed.
    #[serde(default = "default_batch_size")]
    #[configurable(metadata(docs::examples = 100))]
    batch_size: NonZeroUsize,
}

const fn default_batch_size() -> NonZeroUsize {
    NonZeroUsize::MIN
}

impl Default for ListOption {
    fn default() -> Self {
        Self {
            method: Method::default(),
            batch_size: default_batch_size(),
        }
    }
}

/// Method for getting events from the `list` data type.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    /// Pop messages from the head of the list.
    #[default]
    Lpop,

    /// Pop messages from the tail of the list.
    Rpop,
}

pub struct ConnectionInfo {
    protocol: &'static str,
    endpoint: String,
}

impl From<&redis::ConnectionInfo> for ConnectionInfo {
    fn from(redis_conn_info: &redis::ConnectionInfo) -> Self {
        let (protocol, endpoint) = match &redis_conn_info.addr {
            redis::ConnectionAddr::Tcp(host, port)
            | redis::ConnectionAddr::TcpTls { host, port, .. } => ("tcp", format!("{host}:{port}")),
            redis::ConnectionAddr::Unix(path) => ("uds", path.to_string_lossy().to_string()),
        };

        Self { protocol, endpoint }
    }
}

/// Configuration for the `redis` source.
#[configurable_component(source("redis", "Collect observability data from Redis."))]
#[derive(Clone, Debug, Derivative)]
#[serde(deny_unknown_fields)]
pub struct RedisSourceConfig {
    /// The Redis data type (`list`, `channel` or `slowlog`) to use.
    #[serde(default)]
    data_type: DataTypeConfig,

    list: Option<ListOption>,

    slowlog: Option<slowlog::SlowlogOptions>,

    /// The Redis URL to connect to.
    ///
    /// The URL must take the form of `protocol://server:port/db` where the `protocol` can either be `redis` or `rediss` for connections secured using TLS.
    #[configurable(metadata(docs::examples = "redis://127.0.0.1:6379/0"))]
    url: String,

    /// The Redis key to read messages from. Required and nonempty for lists and channels.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "vector"))]
    #[configurable(metadata(docs::required_when = "data_type != \"slowlog\""))]
    key: String,

    /// Sets the name of the log field to use to add the key to each event.
    ///
    /// The value is the Redis key that the event was read from.
    ///
    /// By default, this is not set and the field is not automatically added.
    #[configurable(metadata(docs::examples = "redis_key"))]
    redis_key: Option<OptionalValuePath>,

    #[serde(default = "default_framing_message_based")]
    #[derivative(Default(value = "default_framing_message_based()"))]
    framing: FramingConfig,

    #[serde(default = "default_decoding")]
    #[derivative(Default(value = "default_decoding()"))]
    decoding: DeserializerConfig,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,
}

impl GenerateConfig for RedisSourceConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {
            r#"
            url: "redis://127.0.0.1:6379/0"
            key: vector
            data_type: list
            list:
              method: lpop
            redis_key: redis_key
            "#,
        })
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "redis")]
impl SourceConfig for RedisSourceConfig {
    fn validate_structure(&self) -> Result<(), Vec<String>> {
        if !matches!(self.data_type, DataTypeConfig::Slowlog) && self.key.is_empty() {
            return Err(vec!["`key` cannot be empty.".to_owned()]);
        }
        Ok(())
    }

    fn validate_with_schema(
        &self,
        global_namespace: LogNamespace,
        schema: &crate::config::LogSchema,
    ) -> Result<(), Vec<String>> {
        self.validate_structure()?;
        if matches!(self.data_type, DataTypeConfig::Slowlog) {
            let namespace = global_namespace.merge(self.log_namespace);
            slowlog::resolve_paths(namespace, schema).map_err(|error| vec![error])?;
        }
        Ok(())
    }

    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        self.validate_structure()
            .map_err(|errors| errors.join(", "))?;
        let log_namespace = cx.log_namespace(self.log_namespace);

        if matches!(self.data_type, DataTypeConfig::Slowlog) {
            let paths = slowlog::resolve_paths(log_namespace, crate::config::log_schema())?;
            let client = redis::Client::open(self.url.as_str())
                .map_err(|_| "Invalid Redis slow log connection configuration.")?;
            return Ok(slowlog::source(
                client,
                self.slowlog.unwrap_or_default(),
                log_namespace,
                paths,
                cx,
            ));
        }

        let redis_key = self.redis_key.clone().and_then(|k| k.path);

        let client = redis::Client::open(self.url.as_str()).context(ClientSnafu {})?;
        let connection_info = ConnectionInfo::from(client.get_connection_info());
        let decoder =
            DecodingConfig::new(self.framing.clone(), self.decoding.clone(), log_namespace)
                .build()?;

        let bytes_received = register(BytesReceived::from(Protocol::from(
            connection_info.protocol,
        )));
        let events_received = register(EventsReceived);
        let handler = InputHandler {
            client,
            bytes_received: bytes_received.clone(),
            events_received: events_received.clone(),
            key: self.key.clone(),
            redis_key,
            decoder,
            cx,
            log_namespace,
        };

        match self.data_type {
            DataTypeConfig::List => handler.watch(self.list.unwrap_or_default()).await,
            DataTypeConfig::Channel => handler.subscribe(connection_info).await,
            DataTypeConfig::Slowlog => unreachable!("handled before decoder construction"),
        }
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);

        if matches!(self.data_type, DataTypeConfig::Slowlog) {
            return vec![slowlog::output(log_namespace)];
        }

        let redis_key_path = self
            .redis_key
            .clone()
            .and_then(|k| k.path)
            .map(LegacyKey::InsertIfEmpty);

        let schema_definition = self
            .decoding
            .schema_definition(log_namespace)
            .with_source_metadata(
                Self::NAME,
                redis_key_path,
                &owned_value_path!(KEY),
                Kind::bytes(),
                None,
            )
            .with_standard_vector_source_metadata();

        vec![SourceOutput::new_maybe_logs(
            self.decoding.output_type(),
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

struct InputHandler {
    pub client: redis::Client,
    pub bytes_received: Registered<BytesReceived>,
    pub events_received: Registered<EventsReceived>,
    pub key: String,
    pub redis_key: Option<OwnedValuePath>,
    pub decoder: Decoder,
    pub log_namespace: LogNamespace,
    pub cx: SourceContext,
}

impl InputHandler {
    /// Redis has already removed the whole reply. Count its bytes up front and account for
    /// every decoded event, including those left unsent if downstream closes mid-batch.
    async fn handle_lines(&mut self, lines: Vec<String>) -> Result<(), ()> {
        if lines.is_empty() {
            return Ok(());
        }
        let byte_size = lines.iter().map(String::len).sum();
        self.bytes_received.emit(ByteSize(byte_size));
        self.forward_lines(lines).await
    }

    async fn handle_line(&mut self, line: String) -> Result<(), ()> {
        self.bytes_received.emit(ByteSize(line.len()));
        self.forward_lines(std::iter::once(line)).await
    }

    async fn forward_lines(&mut self, lines: impl IntoIterator<Item = String>) -> Result<(), ()> {
        let now = Utc::now();
        let lines = lines.into_iter();
        let chunk_size = chunk_size_events();
        let mut decoded = Vec::with_capacity(lines.size_hint().0.min(chunk_size));
        let mut received = 0;
        let mut byte_size = JsonSize::zero();
        let mut sent = 0;
        let mut closed = false;

        for line in lines {
            let mut stream = DecoderFramedRead::new(line.as_ref(), self.decoder.clone());
            while let Some(next) = stream.next().await {
                match next {
                    Ok((events, _byte_size)) => {
                        received += events.len();
                        byte_size += events.estimated_json_encoded_size_of();
                        // Keep counting the rest of the reply without buffering it.
                        if closed {
                            continue;
                        }
                        for mut event in events {
                            // send_batch can partially forward mixed event types. Keep each
                            // send to one array so we know exactly how many were accepted.
                            if decoded.len() == chunk_size
                                || decoded
                                    .last()
                                    .is_some_and(|last| discriminant(last) != discriminant(&event))
                            {
                                let count = decoded.len();
                                if self.cx.out.send_batch(decoded.drain(..)).await.is_err() {
                                    closed = true;
                                    break;
                                }
                                sent += count;
                            }
                            if let Event::Log(log) = &mut event {
                                self.log_namespace.insert_standard_vector_source_metadata(
                                    log,
                                    RedisSourceConfig::NAME,
                                    now,
                                );

                                self.log_namespace.insert_source_metadata(
                                    RedisSourceConfig::NAME,
                                    log,
                                    self.redis_key.as_ref().map(LegacyKey::InsertIfEmpty),
                                    path!(KEY),
                                    self.key.as_str(),
                                );
                            }

                            decoded.push(event);
                        }
                    }
                    Err(error) => {
                        // Error is logged by `vector_lib::codecs::Decoder`, no further
                        // handling is needed here.
                        if !error.can_continue() {
                            break;
                        }
                    }
                }
            }
        }

        // Record one histogram sample for the reply, regardless of frame or send boundaries.
        if received != 0 {
            self.events_received
                .emit(CountByteSize(received, byte_size));
        }
        if closed || (!decoded.is_empty() && self.cx.out.send_batch(decoded).await.is_err()) {
            emit(StreamClosedError {
                count: received - sent,
            });
            return Err(());
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use vector_lib::codecs::decoding::{
        NativeJsonDeserializerConfig, NewlineDelimitedDecoderConfig,
    };
    use vector_lib::event::EventContainer;

    use super::*;

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<RedisSourceConfig>();
    }

    fn parse_list_option(yaml: &str) -> Result<ListOption, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    #[test]
    fn list_batch_size_defaults_to_one() {
        let list = parse_list_option("method: lpop").unwrap();
        assert_eq!(list.batch_size.get(), 1);
    }

    #[test]
    fn list_batch_size_is_configurable() {
        let list = parse_list_option("method: rpop\nbatch_size: 100").unwrap();
        assert_eq!(list.method, Method::Rpop);
        assert_eq!(list.batch_size.get(), 100);
    }

    #[test]
    fn list_batch_size_rejects_zero() {
        assert!(parse_list_option("method: lpop\nbatch_size: 0").is_err());
    }

    #[test]
    fn list_option_default_has_batch_size_one() {
        assert_eq!(ListOption::default().batch_size.get(), 1);
    }

    fn test_input_handler(tx: crate::SourceSender) -> InputHandler {
        let log_namespace = LogNamespace::Legacy;
        let decoder = DecodingConfig::new(
            default_framing_message_based(),
            default_decoding(),
            log_namespace,
        )
        .build()
        .unwrap();
        InputHandler {
            client: redis::Client::open("redis://127.0.0.1:6379/0").unwrap(),
            bytes_received: register(BytesReceived::from(Protocol::from("tcp"))),
            events_received: register(EventsReceived),
            key: "test-key".to_owned(),
            redis_key: None,
            decoder,
            log_namespace,
            cx: SourceContext::new_test(tx, None),
        }
    }

    fn counter_total(name: &str) -> f64 {
        vector_lib::metrics::Controller::get()
            .expect("metrics controller must be initialized")
            .capture_metrics()
            .into_iter()
            .filter(|m| m.name() == name)
            .map(|m| match m.value() {
                crate::event::metric::MetricValue::Counter { value } => *value,
                other => panic!("unexpected metric value: {other:?}"),
            })
            .sum()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn handle_lines_reports_all_dropped_events_when_downstream_is_closed() {
        vector_lib::metrics::init_test();
        vector_lib::metrics::Controller::get().unwrap().reset();

        let (tx, rx) = crate::SourceSender::new_test();
        drop(rx);
        let mut handler = test_input_handler(tx);

        let lines = vec![
            "1".to_owned(),
            "2".to_owned(),
            "3".to_owned(),
            "4".to_owned(),
        ];
        assert!(handler.handle_lines(lines).await.is_err());
        assert_eq!(counter_total("component_discarded_events_total"), 4.0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn handle_lines_reports_only_unsent_events_when_downstream_closes_mid_batch() {
        vector_lib::metrics::init_test();
        vector_lib::metrics::Controller::get().unwrap().reset();

        let chunk_size = chunk_size_events();
        let (tx, mut rx) = crate::SourceSender::new_test_sender_with_options(chunk_size, None);
        let mut handler = test_input_handler(tx);

        let lines: Vec<String> = (0..(chunk_size + 3)).map(|i| i.to_string()).collect();
        let mut handle_fut = Box::pin(handler.handle_lines(lines));

        let first_chunk = tokio::select! {
            biased;
            res = &mut handle_fut => panic!("handle_lines finished before second chunk blocked: {res:?}"),
            item = rx.next() => item.expect("expected first chunk"),
        };
        assert_eq!(first_chunk.events.len(), chunk_size);
        drop(rx);

        assert!(handle_fut.await.is_err());
        assert_eq!(counter_total("component_discarded_events_total"), 3.0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn received_histogram_records_one_sample_per_reply() {
        vector_lib::metrics::init_test();
        vector_lib::metrics::Controller::get().unwrap().reset();
        let (tx, _rx) = crate::SourceSender::new_test();
        let mut handler = test_input_handler(tx);
        handler.decoder = DecodingConfig::new(
            FramingConfig::NewlineDelimited(NewlineDelimitedDecoderConfig::default()),
            default_decoding(),
            handler.log_namespace,
        )
        .build()
        .unwrap();
        handler.handle_line("a\nb\n".to_owned()).await.unwrap();
        handler
            .handle_lines(vec!["c\n".to_owned(), "d\ne\n".to_owned()])
            .await
            .unwrap();

        let histogram = vector_lib::metrics::Controller::get()
            .unwrap()
            .capture_metrics()
            .into_iter()
            .find(|m| m.name() == "component_received_events_count")
            .unwrap();
        let crate::event::metric::MetricValue::AggregatedHistogram { count, sum, .. } =
            histogram.value()
        else {
            panic!("expected histogram");
        };
        assert_eq!(*count, 2);
        assert_eq!(*sum, Some(5.0));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn framed_value_stops_decoding_when_output_is_full() {
        vector_lib::metrics::init_test();
        vector_lib::metrics::Controller::get().unwrap().reset();
        let size = chunk_size_events();
        let (tx, mut rx) = crate::SourceSender::new_test_sender_with_options(size, None);
        let mut handler = test_input_handler(tx);
        handler.decoder = DecodingConfig::new(
            FramingConfig::NewlineDelimited(NewlineDelimitedDecoderConfig::default()),
            default_decoding(),
            handler.log_namespace,
        )
        .build()
        .unwrap();

        let mut pending = Box::pin(handler.handle_line("line\n".repeat(3 * size)));
        let first = tokio::select! {
            biased;
            result = &mut pending => panic!("expected backpressure, got {result:?}"),
            item = rx.next() => item.unwrap(),
        };
        assert_eq!(first.events.len(), size);
        let chunk = f64::from(u32::try_from(size).unwrap());
        assert_eq!(counter_total("component_received_events_total"), 0.0);
        drop(rx);
        assert!(pending.await.is_err());
        assert_eq!(
            counter_total("component_received_events_total"),
            3.0 * chunk
        );
        assert_eq!(
            counter_total("component_discarded_events_total"),
            2.0 * chunk
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mixed_frames_exclude_forwarded_logs_from_dropped_count() {
        vector_lib::metrics::init_test();
        vector_lib::metrics::Controller::get().unwrap().reset();
        let (tx, mut rx) = crate::SourceSender::new_test_sender_with_options(1, None);
        let mut handler = test_input_handler(tx);
        handler.decoder = DecodingConfig::new(
            FramingConfig::NewlineDelimited(NewlineDelimitedDecoderConfig::default()),
            DeserializerConfig::NativeJson(NativeJsonDeserializerConfig::default()),
            handler.log_namespace,
        )
        .build()
        .unwrap();
        let line = r#"{"log":{"message":"first"}}
{"metric":{"name":"second","kind":"absolute","counter":{"value":1}}}
{"log":{"message":"third"}}"#;
        let mut pending = Box::pin(handler.handle_line(line.to_owned()));
        let first = tokio::select! {
            biased;
            result = &mut pending => panic!("expected backpressure, got {result:?}"),
            item = rx.next() => item.unwrap(),
        };
        assert!(matches!(
            first.events,
            vector_lib::event::EventArray::Logs(_)
        ));
        drop(rx);
        assert!(pending.await.is_err());
        assert_eq!(counter_total("component_received_events_total"), 3.0);
        assert_eq!(counter_total("component_discarded_events_total"), 2.0);
    }
}

#[cfg(all(test, feature = "redis-integration-tests"))]
mod integration_test {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use futures::{FutureExt, StreamExt};
    use redis::AsyncCommands;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::Notify,
        time::Instant,
    };
    use vrl::value;

    use super::*;
    use crate::{
        SourceSender,
        config::{ComponentKey, log_schema},
        test_util::{
            collect_n,
            components::{SOURCE_TAGS, run_and_assert_source_compliance_n},
            random_string,
        },
    };

    fn redis_url() -> String {
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/0".to_owned())
    }

    #[tokio::test]
    async fn redis_source_list_rpop() {
        // Push some test data into a list object which we'll read from.
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();

        let key = format!("test-key-{}", random_string(10));
        debug!("Test key name: {key}.");

        let _: i32 = conn.rpush(&key, "1").await.unwrap();
        let _: i32 = conn.rpush(&key, "2").await.unwrap();
        let _: i32 = conn.rpush(&key, "3").await.unwrap();

        // Now run the source and make sure we get all three events.
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Rpop,
                ..Default::default()
            }),
            url: redis_url(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };

        let events = run_and_assert_source_compliance_n(config, 3, &SOURCE_TAGS).await;

        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "3".into()
        );
        assert_eq!(
            events[1].as_log()[log_schema().message_key().unwrap().to_string()],
            "2".into()
        );
        assert_eq!(
            events[2].as_log()[log_schema().message_key().unwrap().to_string()],
            "1".into()
        );
    }

    #[tokio::test]
    async fn redis_source_list_rpop_with_log_namespace() {
        // Push some test data into a list object which we'll read from.
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();

        let key = format!("test-key-{}", random_string(10));
        debug!("Test key name: {key}.");

        let _: i32 = conn.rpush(&key, "1").await.unwrap();

        // Now run the source and make sure we get all three events.
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Rpop,
                ..Default::default()
            }),
            url: redis_url(),
            key: key.clone(),
            redis_key: Some(OptionalValuePath::from(owned_value_path!("remapped_key"))),
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(true),
        };

        let events = run_and_assert_source_compliance_n(config, 1, &SOURCE_TAGS).await;

        let log_event = events[0].as_log();
        let meta = log_event.metadata();

        assert_eq!(log_event.value(), &"1".into());
        assert_eq!(
            meta.value()
                .get(path!(RedisSourceConfig::NAME, "key"))
                .unwrap(),
            &value!(key)
        );
    }

    #[tokio::test]
    async fn redis_source_list_lpop() {
        // Push some test data into a list object which we'll read from.
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();

        let key = format!("test-key-{}", random_string(10));
        debug!("Test key name: {key}.");

        let _: i32 = conn.rpush(&key, "1").await.unwrap();
        let _: i32 = conn.rpush(&key, "2").await.unwrap();
        let _: i32 = conn.rpush(&key, "3").await.unwrap();

        // Now run the source and make sure we get all three events.
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Lpop,
                ..Default::default()
            }),
            url: redis_url(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };

        let events = run_and_assert_source_compliance_n(config, 3, &SOURCE_TAGS).await;

        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "1".into()
        );
        assert_eq!(
            events[1].as_log()[log_schema().message_key().unwrap().to_string()],
            "2".into()
        );
        assert_eq!(
            events[2].as_log()[log_schema().message_key().unwrap().to_string()],
            "3".into()
        );
    }

    async fn assert_list_batches_in_order(method: Method, expected: Vec<String>) {
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();

        let key = format!("test-key-{}", random_string(10));
        for i in 1..=1000 {
            let _: i64 = conn.rpush(&key, i.to_string()).await.unwrap();
        }

        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method,
                batch_size: NonZeroUsize::new(100).unwrap(),
            }),
            url: redis_url(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };

        let events = run_and_assert_source_compliance_n(config, 1000, &SOURCE_TAGS).await;

        let messages: Vec<String> = events
            .iter()
            .map(|event| {
                event.as_log()[log_schema().message_key().unwrap().to_string()]
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(messages, expected);

        let remaining: usize = conn.llen(&key).await.unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn redis_source_list_lpop_in_batches() {
        let expected = (1..=1000).map(|i| i.to_string()).collect();
        assert_list_batches_in_order(Method::Lpop, expected).await;
    }

    #[tokio::test]
    async fn redis_source_list_rpop_in_batches() {
        let expected = (1..=1000).rev().map(|i| i.to_string()).collect();
        assert_list_batches_in_order(Method::Rpop, expected).await;
    }

    /// Holds a pop reply after Redis removes the entry, then shuts down before delivering it.
    async fn assert_no_entries_lost_on_shutdown(method: Method, batch_size: usize) {
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();
        let key = format!("test-key-{}", random_string(10));
        let _: i64 = conn.rpush(&key, "held entry").await.unwrap();

        let proxy = freezable_redis_proxy().await;
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method,
                batch_size: NonZeroUsize::new(batch_size).unwrap(),
            }),
            url: proxy.url.clone(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };
        let (tx, rx) = SourceSender::new_test();
        let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("redis"), tx);
        let mut source = config.build(cx).await.unwrap();

        // Connection setup has completed, so the next reply belongs to the blocking pop.
        proxy.frozen.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                () = proxy.reply_held.notified() => {}
                result = &mut source => panic!("source stopped before its reply was held: {result:?}"),
            }
        })
        .await
        .expect("proxy did not capture the pop reply");
        let remaining: usize = conn.llen(&key).await.unwrap();
        assert_eq!(remaining, 0, "Redis must have removed the entry");

        // shutdown_all signals synchronously. Poll the source before releasing the reply so it
        // must observe shutdown with a pop in flight, regardless of executor scheduling.
        let shutdown = shutdown.shutdown_all(Some(Instant::now() + Duration::from_secs(10)));
        assert!(
            futures::poll!(&mut source).is_pending(),
            "source abandoned the in-flight pop during shutdown"
        );
        proxy.frozen.store(false, Ordering::SeqCst);
        proxy.release_reply.notify_one();

        tokio::time::timeout(Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(source, shutdown);
            result.unwrap();
        })
        .await
        .expect("source did not finish after its reply was released");
        let events = rx.collect::<Vec<_>>().await;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].as_log()[log_schema().message_key().unwrap().to_string()],
            "held entry".into()
        );
    }

    #[tokio::test]
    async fn redis_source_list_lpop_loses_no_entries_on_shutdown() {
        assert_no_entries_lost_on_shutdown(Method::Lpop, 1).await;
    }

    #[tokio::test]
    async fn redis_source_list_rpop_loses_no_entries_on_shutdown() {
        assert_no_entries_lost_on_shutdown(Method::Rpop, 1).await;
    }

    #[tokio::test]
    async fn redis_source_list_in_batches_loses_no_entries_on_shutdown() {
        assert_no_entries_lost_on_shutdown(Method::Lpop, 10).await;
    }

    /// Holds the counted pop's reply past the blocking pop's shutdown grace period, then releases
    /// it: the first entry must be delivered while the reply is held, and the whole batch, which
    /// Redis has already removed, must still be delivered.
    #[tokio::test]
    async fn redis_source_list_in_batches_delivers_slow_batch_on_shutdown() {
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();
        if !list::integration_test::server_supports_pop_count(&mut conn).await {
            return;
        }
        let key = format!("test-key-{}", random_string(10));
        for value in ["1", "2", "3", "4", "5"] {
            let _: i64 = conn.rpush(&key, value).await.unwrap();
        }

        let proxy = freezable_redis_proxy().await;
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Lpop,
                batch_size: NonZeroUsize::new(5).unwrap(),
            }),
            url: proxy.url.clone(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };
        let (tx, mut rx) = SourceSender::new_test();
        let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("redis"), tx);
        let mut source = config.build(cx).await.unwrap();

        // Let the blocking pop's reply through, then hold the counted pop's reply.
        proxy.frozen.store(true, Ordering::SeqCst);
        for reply in ["blocking pop", "counted pop"] {
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    () = proxy.reply_held.notified() => {}
                    result = &mut source => panic!("source stopped before the {reply} reply: {result:?}"),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("proxy did not capture the {reply} reply"));
            if reply == "blocking pop" {
                proxy.release_reply.notify_one();
            }
        }
        let remaining: usize = conn.llen(&key).await.unwrap();
        assert_eq!(remaining, 0, "Redis must have removed the whole batch");
        let message = |event: Event| {
            event.as_log()[log_schema().message_key().unwrap().to_string()]
                .to_string_lossy()
                .into_owned()
        };
        let first = rx
            .next()
            .now_or_never()
            .expect("the first entry was not delivered while the counted pop was in flight")
            .unwrap();
        assert_eq!(message(first), "1");

        // Keep the batch reply in flight for longer than the blocking pop's grace period.
        let shutdown = shutdown.shutdown_all(Some(Instant::now() + Duration::from_secs(30)));
        tokio::time::timeout(Duration::from_secs(6), &mut source)
            .await
            .expect_err("source abandoned the in-flight batch during shutdown")
            .to_string();
        proxy.frozen.store(false, Ordering::SeqCst);
        proxy.release_reply.notify_one();

        tokio::time::timeout(Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(source, shutdown);
            result.unwrap();
        })
        .await
        .expect("source did not finish after the batch reply was released");
        let messages: Vec<String> = rx.map(message).collect().await;
        assert_eq!(messages, ["2", "3", "4", "5"]);
    }

    /// On servers without `LPOP key count` (older than Redis 6.2), holds the rejected count
    /// probe's reply, shuts down, then releases it: the source must not start the pipelined
    /// fallback after shutdown, so the entries behind the first one stay in the list.
    #[tokio::test]
    async fn redis_source_list_fallback_does_not_read_after_shutdown() {
        let client = redis::Client::open(redis_url()).unwrap();
        let mut conn = client.get_connection_manager().await.unwrap();
        if list::integration_test::server_supports_pop_count(&mut conn).await {
            return;
        }
        let key = format!("test-key-{}", random_string(10));
        for value in ["1", "2", "3"] {
            let _: i64 = conn.rpush(&key, value).await.unwrap();
        }

        let proxy = freezable_redis_proxy().await;
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Lpop,
                batch_size: NonZeroUsize::new(10).unwrap(),
            }),
            url: proxy.url.clone(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };
        let (tx, rx) = SourceSender::new_test();
        let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("redis"), tx);
        let mut source = config.build(cx).await.unwrap();

        // Hold the blocking pop's reply, let it through, then hold the count probe's reply.
        proxy.frozen.store(true, Ordering::SeqCst);
        for reply in ["blocking pop", "count probe"] {
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    () = proxy.reply_held.notified() => {}
                    result = &mut source => panic!("source stopped before the {reply} reply: {result:?}"),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("proxy did not capture the {reply} reply"));
            if reply == "blocking pop" {
                proxy.release_reply.notify_one();
            }
        }
        let remaining: usize = conn.llen(&key).await.unwrap();
        assert_eq!(
            remaining, 2,
            "only the blocking pop may have removed an entry"
        );

        let shutdown = shutdown.shutdown_all(Some(Instant::now() + Duration::from_secs(10)));
        assert!(futures::poll!(&mut source).is_pending());
        proxy.frozen.store(false, Ordering::SeqCst);
        proxy.release_reply.notify_one();

        tokio::time::timeout(Duration::from_secs(10), async {
            let (result, ()) = tokio::join!(source, shutdown);
            result.unwrap();
        })
        .await
        .expect("source did not finish after the probe reply was released");
        let events = rx.collect::<Vec<_>>().await;
        assert_eq!(events.len(), 1, "no entries may be read after shutdown");
        let remaining: usize = conn.llen(&key).await.unwrap();
        assert_eq!(remaining, 2, "no pipelined pops may be sent after shutdown");
    }

    struct RedisProxy {
        url: String,
        frozen: Arc<AtomicBool>,
        reply_held: Arc<Notify>,
        release_reply: Arc<Notify>,
    }

    /// Starts a TCP proxy whose replies can be held until explicitly released.
    async fn freezable_redis_proxy() -> RedisProxy {
        let client = redis::Client::open(redis_url()).unwrap();
        let redis::ConnectionAddr::Tcp(host, port) = client.get_connection_info().addr.clone()
        else {
            panic!("test Redis must be reachable over plain TCP");
        };
        let db = client.get_connection_info().redis.db;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("redis://{}/{db}", listener.local_addr().unwrap());
        let frozen = Arc::new(AtomicBool::new(false));
        let reply_held = Arc::new(Notify::new());
        let release_reply = Arc::new(Notify::new());

        let frozen_replies = Arc::clone(&frozen);
        let held = Arc::clone(&reply_held);
        let release = Arc::clone(&release_reply);
        tokio::spawn(async move {
            loop {
                let (inbound, _) = listener.accept().await.unwrap();
                let outbound = TcpStream::connect((host.as_str(), port)).await.unwrap();
                let (mut client_read, mut client_write) = inbound.into_split();
                let (mut server_read, mut server_write) = outbound.into_split();
                tokio::spawn(async move {
                    _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                });
                let frozen = Arc::clone(&frozen_replies);
                let held = Arc::clone(&held);
                let release = Arc::clone(&release);
                tokio::spawn(async move {
                    let mut buf = vec![0; 16 * 1024];
                    loop {
                        let Ok(n @ 1..) = server_read.read(&mut buf).await else {
                            return;
                        };
                        if frozen.load(Ordering::SeqCst) {
                            held.notify_one();
                            release.notified().await;
                        }
                        if client_write.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        RedisProxy {
            url: proxy_url,
            frozen,
            reply_held,
            release_reply,
        }
    }

    /// Stops the source while its blocking pop's reply never arrives (the list is empty and
    /// replies are frozen), and checks that shutdown still finishes.
    async fn assert_shutdown_is_bounded_when_replies_stop(batch_size: usize) {
        let proxy = freezable_redis_proxy().await;
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::List,
            list: Some(ListOption {
                method: Method::Lpop,
                batch_size: NonZeroUsize::new(batch_size).unwrap(),
            }),
            url: proxy.url,
            key: format!("test-key-{}", random_string(10)),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };

        let (tx, rx) = SourceSender::new_test();
        let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("redis"), tx);
        let source = tokio::spawn(config.build(cx).await.unwrap());
        let _received = tokio::spawn(rx.count());

        // Let the source connect and block on the empty list, then stop delivering replies so
        // its in-flight pop never completes.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        proxy.frozen.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let stopped = tokio::time::timeout(Duration::from_secs(10), async {
            shutdown
                .shutdown_all(Some(Instant::now() + Duration::from_secs(30)))
                .await;
            source.await.unwrap().unwrap();
        })
        .await;
        assert!(
            stopped.is_ok(),
            "source did not stop while its Redis connection was unresponsive"
        );
    }

    #[tokio::test]
    async fn redis_source_list_shutdown_is_bounded_when_replies_stop() {
        assert_shutdown_is_bounded_when_replies_stop(1).await;
    }

    #[tokio::test]
    async fn redis_source_list_in_batches_shutdown_is_bounded_when_replies_stop() {
        assert_shutdown_is_bounded_when_replies_stop(100).await;
    }

    #[tokio::test]
    async fn redis_source_channel_consume_event() {
        let key = format!("test-channel-{}", random_string(10));
        let text = "test message for channel";

        // Create the source and spawn it in the background, so that we're already listening before we publish any messages.
        let config = RedisSourceConfig {
            slowlog: None,
            data_type: DataTypeConfig::Channel,
            list: None,
            url: redis_url(),
            key: key.clone(),
            redis_key: None,
            framing: default_framing_message_based(),
            decoding: default_decoding(),
            log_namespace: Some(false),
        };

        let (tx, rx) = SourceSender::new_test();
        let context = SourceContext::new_test(tx, None);
        let source = config
            .build(context)
            .await
            .expect("source should not fail to build");

        tokio::spawn(source);

        // Briefly wait to ensure the source is subscribed.
        //
        // TODO: This is a prime example of where being able to check if the shutdown signal had been polled at least
        // once would serve as the most precise indicator of "is the source ready and waiting to receive?".
        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

        // Now create a normal Redis client and use it to publish a bunch of message, which we'll ensure the source consumes.
        let client = redis::Client::open(redis_url()).unwrap();

        let mut async_conn = client
            .get_multiplexed_async_connection()
            .await
            .expect("Failed to get redis async connection.");

        for _i in 0..10000 {
            let _: i32 = async_conn.publish(key.clone(), text).await.unwrap();
        }

        let events = collect_n(rx, 10000).await;
        assert_eq!(events.len(), 10000);

        for event in events {
            assert_eq!(
                event.as_log()[log_schema().message_key().unwrap().to_string()],
                text.into()
            );
            assert_eq!(
                event.as_log()[log_schema().source_type_key().unwrap().to_string()],
                RedisSourceConfig::NAME.into()
            );
        }
    }
}
