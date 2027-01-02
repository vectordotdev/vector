use std::{num::NonZeroU32, time::Duration};

use chrono::{DateTime, Utc};
use redis::{Value, aio::MultiplexedConnection};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::LogNamespace,
    configurable::configurable_component,
    internal_event::{
        ByteSize, BytesReceived, CountByteSize, InternalEventHandle as _, Protocol, emit, register,
    },
    lookup::{OwnedTargetPath, PathPrefix, event_path, owned_value_path, path},
    schema::Definition,
    source_sender::chunk_size_events,
};
use vrl::{
    path::OwnedSegment,
    value::{Kind, kind::Collection},
};

use super::{ConnectionInfo, RedisSourceConfig};
use crate::{
    config::{DataType, SourceContext, SourceOutput, log_schema},
    event::{Event, LogEvent},
    internal_events::{EventsReceived, RedisReceiveEventError, StreamClosedError},
    sources::Source,
};

const POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Options for the Redis `slowlog` data type.
#[configurable_component]
#[derive(Clone, Copy, Debug)]
#[serde(deny_unknown_fields, default)]
pub(super) struct SlowlogOptions {
    /// Maximum number of recent entries requested per poll. Defaults to 128.
    count: NonZeroU32,

    /// Seconds to wait after each poll, including failed polls. Defaults to 5.
    interval_secs: NonZeroU32,
}

impl Default for SlowlogOptions {
    fn default() -> Self {
        Self {
            count: NonZeroU32::new(128).unwrap(),
            interval_secs: NonZeroU32::new(5).unwrap(),
        }
    }
}

pub(super) fn timestamp_path(namespace: LogNamespace) -> Result<Option<OwnedTargetPath>, String> {
    resolve_timestamp(namespace, log_schema().timestamp_key_target_path())
}

pub(super) fn resolve_timestamp(
    namespace: LogNamespace,
    legacy: Option<&OwnedTargetPath>,
) -> Result<Option<OwnedTargetPath>, String> {
    if namespace == LogNamespace::Vector {
        return Ok(Some(OwnedTargetPath::event(owned_value_path!("timestamp"))));
    }
    if let Some(target) = legacy {
        let conflicts = match target.path.segments.first() {
            Some(OwnedSegment::Field(field)) => match target.prefix {
                PathPrefix::Event => matches!(field.as_ref(), "id" | "duration_us" | "command"),
                // LogEvent::namespace detects Vector logs by the presence of %vector.
                PathPrefix::Metadata => matches!(field.as_ref(), "vector"),
            },
            // A root or leading index would replace the event or metadata object.
            _ => true,
        };
        if conflicts {
            return Err(format!(
                "Redis slowlog timestamp path {target} conflicts with event fields or metadata."
            ));
        }
    }
    Ok(legacy.cloned())
}

pub(super) fn output(namespace: LogNamespace) -> SourceOutput {
    output_with_timestamp(namespace, log_schema().timestamp_key_target_path())
}

fn output_with_timestamp(
    namespace: LogNamespace,
    legacy: Option<&OwnedTargetPath>,
) -> SourceOutput {
    // Outputs can be requested before build rejects a conflicting timestamp key.
    let timestamp = resolve_timestamp(namespace, legacy).unwrap_or_default();
    let mut definition =
        Definition::new_with_default_metadata(Kind::object(Collection::empty()), [namespace])
            .with_event_field(&owned_value_path!("id"), Kind::integer(), None)
            .with_event_field(&owned_value_path!("duration_us"), Kind::integer(), None)
            .with_event_field(&owned_value_path!("command"), Kind::bytes(), None);
    if let Some(path) = &timestamp {
        definition = definition.with_field(path, Kind::timestamp(), Some("timestamp"));
    }
    // Standard legacy metadata would also add an event timestamp for metadata targets.
    let definition = match namespace {
        LogNamespace::Legacy => definition.with_vector_metadata(
            log_schema().source_type_key(),
            &owned_value_path!("source_type"),
            Kind::bytes(),
            None,
        ),
        LogNamespace::Vector => definition.with_standard_vector_source_metadata(),
    };
    SourceOutput::new_maybe_logs(DataType::Log, definition)
}

struct Entry {
    id: i64,
    timestamp: DateTime<Utc>,
    duration_us: i64,
    command: String,
}

impl Entry {
    fn parse(row: &Value) -> Option<Self> {
        let Value::Array(fields) = row else {
            return None;
        };
        let [
            Value::Int(id),
            Value::Int(seconds),
            Value::Int(duration_us),
            Value::Array(argv),
            ..,
        ] = fields.as_slice()
        else {
            return None;
        };
        // Only inspect argv[0]. Other arguments can contain arbitrary bytes and secrets.
        let Value::BulkString(name) = argv.first()? else {
            return None;
        };
        if *id < 0 || *duration_us < 0 || name.is_empty() || !name.iter().all(u8::is_ascii_graphic)
        {
            return None;
        }
        Some(Self {
            id: *id,
            timestamp: DateTime::from_timestamp(*seconds, 0)?,
            duration_us: *duration_us,
            command: std::str::from_utf8(name).ok()?.to_owned(),
        })
    }

    fn into_log(self, timestamp: Option<&OwnedTargetPath>) -> LogEvent {
        let mut log = LogEvent::default();
        log.insert(event_path!("id"), self.id);
        if let Some(path) = timestamp {
            log.insert(path, self.timestamp);
        }
        log.insert(event_path!("duration_us"), self.duration_us);
        log.insert(event_path!("command"), self.command);
        log
    }

    fn event(self, namespace: LogNamespace, timestamp: Option<&OwnedTargetPath>) -> Event {
        let mut log = self.into_log(timestamp);
        match namespace {
            LogNamespace::Legacy => namespace.insert_vector_metadata(
                &mut log,
                log_schema().source_type_key(),
                path!("source_type"),
                RedisSourceConfig::NAME,
            ),
            LogNamespace::Vector => namespace.insert_standard_vector_source_metadata(
                &mut log,
                RedisSourceConfig::NAME,
                Utc::now(),
            ),
        }
        Event::Log(log)
    }
}

#[derive(Default)]
struct Cursor {
    last: Option<i64>,
}

impl Cursor {
    fn new_entries(&mut self, rows: &[Value]) -> Vec<Entry> {
        if rows.is_empty() {
            self.last = None;
            return Vec::new();
        }

        // Redis returns newest first. A malformed newest row must not simulate a restart.
        let mut parsed = rows.iter().map(Entry::parse).peekable();
        if let Some(Some(newest)) = parsed.peek()
            && self.last.is_some_and(|last| newest.id < last)
        {
            self.last = None;
        }
        let mut entries = Vec::new();
        for entry in parsed.rev() {
            let Some(entry) = entry else {
                warn!(
                    message = "Skipping malformed Redis slow log entry.",
                    internal_log_rate_limit = true
                );
                continue;
            };
            if self.last.is_none_or(|last| entry.id > last) {
                self.last = Some(entry.id);
                entries.push(entry);
            }
        }
        entries
    }
}

async fn read(
    client: &redis::Client,
    connection: &mut Option<MultiplexedConnection>,
    count: NonZeroU32,
) -> redis::RedisResult<Value> {
    if connection.is_none() {
        *connection = Some(client.get_multiplexed_async_connection().await?);
    }
    redis::cmd("SLOWLOG")
        .arg("GET")
        .arg(count.get())
        .query_async(connection.as_mut().expect("connected above"))
        .await
}

fn payload_size(value: &Value) -> usize {
    match value {
        Value::BulkString(bytes) => bytes.len(),
        Value::Int(_) => size_of::<i64>(),
        Value::Array(items) => items.iter().map(payload_size).sum(),
        _ => 0,
    }
}

pub(super) fn source(
    client: redis::Client,
    options: SlowlogOptions,
    namespace: LogNamespace,
    timestamp: Option<OwnedTargetPath>,
    cx: SourceContext,
) -> Source {
    let protocol = ConnectionInfo::from(client.get_connection_info()).protocol;
    let bytes_received = register(BytesReceived::from(Protocol::from(protocol)));
    let events_received = register(EventsReceived);
    let mut out = cx.out;
    Box::pin(async move {
        let mut cursor = Cursor::default();
        let mut connection = None;
        let run = async {
            loop {
                let poll = read(&client, &mut connection, options.count);
                if let Ok(Ok(Value::Array(rows))) = tokio::time::timeout(POLL_TIMEOUT, poll).await {
                    bytes_received.emit(ByteSize(rows.iter().map(payload_size).sum()));
                    let entries = cursor.new_entries(&rows);
                    drop(rows);
                    let mut entries = entries.into_iter();
                    let chunk_size = chunk_size_events();
                    while !entries.as_slice().is_empty() {
                        let events: Vec<_> = entries
                            .by_ref()
                            .take(chunk_size)
                            .map(|entry| entry.event(namespace, timestamp.as_ref()))
                            .collect();
                        let count = events.len();
                        events_received.emit(CountByteSize(
                            count,
                            events.estimated_json_encoded_size_of(),
                        ));
                        if out.send_batch(events).await.is_err() {
                            emit(StreamClosedError { count });
                            return Err("Redis slowlog output closed".into());
                        }
                    }
                } else {
                    connection = None;
                    // Redis errors may include reply data. Never format the original error.
                    emit(RedisReceiveEventError::from(redis::RedisError::from((
                        redis::ErrorKind::ResponseError,
                        "Redis slow log poll failed.",
                    ))));
                }
                tokio::time::sleep(Duration::from_secs(options.interval_secs.get().into())).await;
            }
        };
        // Reads are non-destructive, so even an in-flight request or blocked send can be dropped.
        tokio::select! {
            biased;
            _ = cx.shutdown => Ok(()),
            result = run => result,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SourceSender, config::SourceConfig};

    fn row(id: i64) -> Value {
        Value::Array(vec![
            Value::Int(id),
            Value::Int(1_700_000_000),
            Value::Int(35),
            Value::Array(vec![
                Value::BulkString(b"SET".to_vec()),
                Value::BulkString(b"private-key".to_vec()),
                Value::BulkString(vec![0xff, 0]),
            ]),
            Value::BulkString(b"private-address".to_vec()),
            Value::BulkString(b"private-client".to_vec()),
        ])
    }

    #[test]
    fn cursor_tracks_overlapping_windows_and_restarts() {
        let mut cursor = Cursor::default();
        let mut poll = |ids: &[i64]| {
            let rows: Vec<_> = ids.iter().copied().map(row).collect();
            cursor
                .new_entries(&rows)
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(poll(&[5, 4, 3]), [3, 4, 5]);
        assert_eq!(poll(&[5, 4, 3]), Vec::<i64>::new());
        assert_eq!(poll(&[7, 6, 5]), [6, 7]);
        assert_eq!(poll(&[1, 0]), [0, 1]);
        assert_eq!(poll(&[1, 0]), Vec::<i64>::new());
        assert_eq!(poll(&[]), Vec::<i64>::new());
        assert_eq!(poll(&[1, 0]), [0, 1]);
        assert_eq!(poll(&[20, 19]), [19, 20]);
    }

    #[test]
    fn malformed_newest_row_with_lower_id_does_not_reset_cursor() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.new_entries(&[row(3)]).len(), 1);
        let malformed = Value::Array(vec![Value::Int(1)]);
        assert!(cursor.new_entries(&[malformed, row(2)]).is_empty());
        assert_eq!(cursor.last, Some(3));
    }

    #[test]
    fn malformed_entries_do_not_hide_valid_rows_or_clear_cursor() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.new_entries(&[row(3), Value::Nil, row(2)]).len(), 2);
        assert!(cursor.new_entries(&[Value::Nil, row(2)]).is_empty());
        let Value::Array(mut fields) = row(4) else {
            unreachable!()
        };
        fields.truncate(4);
        assert!(Entry::parse(&Value::Array(fields.clone())).is_some());
        for (index, value) in [
            (0, Value::Int(-1)),
            (1, Value::Int(i64::MAX)),
            (2, Value::Int(-1)),
            (3, Value::Array(vec![])),
            (3, Value::Array(vec![Value::BulkString(vec![0xff])])),
            (
                3,
                Value::Array(vec![Value::BulkString(b"GET secret".to_vec())]),
            ),
        ] {
            let mut invalid = fields.clone();
            invalid[index] = value;
            assert!(Entry::parse(&Value::Array(invalid)).is_none());
        }
    }

    const CONFIG: &str = "url: redis://localhost\ndata_type: slowlog\n";

    #[test]
    fn entry_time_respects_nested_and_disabled_legacy_keys() {
        let namespace = LogNamespace::Legacy;
        let config: RedisSourceConfig = serde_yaml::from_str(CONFIG).unwrap();
        let nested = owned_value_path!("vector_time", "vector");
        for custom in [
            Some(OwnedTargetPath::event(owned_value_path!("redis", "time"))),
            Some(OwnedTargetPath::event(owned_value_path!("vector"))),
            Some(OwnedTargetPath::metadata(owned_value_path!("event_time"))),
            Some(OwnedTargetPath::metadata(owned_value_path!("id"))),
            Some(OwnedTargetPath::metadata(nested)),
            None,
        ] {
            let mut schema = crate::config::LogSchema::default();
            schema.set_timestamp_key(custom.clone());
            config.validate_with_schema(namespace, &schema).unwrap();
            let timestamp = resolve_timestamp(namespace, custom.as_ref()).unwrap();
            let entry = Entry::parse(&row(9)).unwrap();
            let expected = entry.timestamp;
            let event = entry.event(namespace, timestamp.as_ref());
            let definition = output_with_timestamp(namespace, custom.as_ref())
                .schema_definition(true)
                .unwrap();
            definition.assert_valid_for_event(&event);
            assert_eq!(definition.meaning_path("timestamp"), custom.as_ref());
            let log = event.as_log();
            if let Some(target) = &custom {
                assert_eq!(log.get(target), Some(&expected.into()));
            }
            assert_eq!(log["id"], 9_i64.into());
            assert_eq!(log.namespace(), namespace);
            assert_eq!(log.get_source_type(), Some(&"redis".into()));
            assert!(log.get(event_path!("timestamp")).is_none());
            assert!(log.get(event_path!("event_time")).is_none());
        }
    }

    #[test]
    fn conflicting_timestamp_keys_only_fail_in_legacy() {
        for target in [
            OwnedTargetPath::event_root(),
            OwnedTargetPath::event(owned_value_path!("id")),
            OwnedTargetPath::event(owned_value_path!("duration_us")),
            OwnedTargetPath::event(owned_value_path!("command")),
            OwnedTargetPath::event(owned_value_path!("command", "time")),
            OwnedTargetPath::metadata_root(),
            OwnedTargetPath::metadata(owned_value_path!(0)),
            OwnedTargetPath::metadata(owned_value_path!("vector")),
            OwnedTargetPath::metadata(owned_value_path!("vector", "event_time")),
        ] {
            assert!(resolve_timestamp(LogNamespace::Legacy, Some(&target)).is_err());
            let definition = output_with_timestamp(LogNamespace::Legacy, Some(&target))
                .schema_definition(true)
                .unwrap();
            assert_eq!(definition.meaning_path("timestamp"), None);
            assert_eq!(definition.kind_at(event_path!("id")), Kind::integer());
            assert_eq!(definition.kind_at(event_path!("duration_us")), Kind::integer());
            assert_eq!(definition.kind_at(event_path!("command")), Kind::bytes());
            assert_eq!(
                resolve_timestamp(LogNamespace::Vector, Some(&target)).unwrap(),
                Some(OwnedTargetPath::event(owned_value_path!("timestamp")))
            );
        }
    }

    #[test]
    fn validation_checks_the_effective_namespace() {
        let mut config: RedisSourceConfig = serde_yaml::from_str(CONFIG).unwrap();
        for key in ["command.time", "%vector", "%vector.event_time"] {
            let schema = serde_yaml::from_str(&format!("timestamp_key: '{key}'")).unwrap();
            for (global, local, valid) in [
                (LogNamespace::Legacy, None, false),
                (LogNamespace::Legacy, Some(true), true),
                (LogNamespace::Vector, None, true),
                (LogNamespace::Vector, Some(false), false),
            ] {
                config.log_namespace = local;
                assert_eq!(config.validate_with_schema(global, &schema).is_ok(), valid);
            }
        }
    }

    #[test]
    fn events_match_schema_and_omit_arguments_and_clients() {
        let config: RedisSourceConfig = serde_yaml::from_str(CONFIG).unwrap();
        for namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
            let timestamp = timestamp_path(namespace).unwrap();
            let event = Entry::parse(&row(9))
                .unwrap()
                .event(namespace, timestamp.as_ref());
            config.outputs(namespace)[0]
                .schema_definition(true)
                .unwrap()
                .assert_valid_for_event(&event);
            let log = event.as_log();
            assert_eq!(log["id"], 9_i64.into());
            assert_eq!(log["duration_us"], 35_i64.into());
            assert_eq!(log["command"], "SET".into());
            assert_eq!(
                log["timestamp"],
                DateTime::<Utc>::from_timestamp(1_700_000_000, 0)
                    .unwrap()
                    .into()
            );
            assert_eq!(log.namespace(), namespace);
            assert_eq!(log.get_source_type(), Some(&"redis".into()));
            assert!(
                namespace
                    .get_vector_metadata(log, path!("timestamp"), path!("ingest_timestamp"))
                    .unwrap()
                    .is_timestamp()
            );
            assert!(!format!("{event:?}").contains("private-"));
        }
    }

    #[tokio::test]
    async fn config_requires_keys_only_for_lists_and_channels() {
        for kind in ["list", "channel"] {
            for key in ["", "key: ''"] {
                let config: RedisSourceConfig = serde_yaml::from_str(&format!(
                    "url: redis://localhost\ndata_type: {kind}\n{key}"
                ))
                .unwrap();
                assert!(config.validate_structure().unwrap_err()[0].contains("key"));
                let (tx, _rx) = SourceSender::new_test();
                assert!(
                    matches!(config.build(SourceContext::new_test(tx, None)).await,
                    Err(error) if error.to_string().contains("key"))
                );
            }
        }
        let config: RedisSourceConfig = serde_yaml::from_str(CONFIG).unwrap();
        config.validate_structure().unwrap();
        let (tx, _rx) = SourceSender::new_test();
        assert!(
            config
                .build(SourceContext::new_test(tx, None))
                .await
                .is_ok()
        );
        let defaults: SlowlogOptions = serde_yaml::from_str("{}").unwrap();
        assert_eq!(defaults.count.get(), 128);
        assert_eq!(defaults.interval_secs.get(), 5);
        for field in ["count", "interval_secs"] {
            assert!(
                serde_yaml::from_str::<RedisSourceConfig>(&format!(
                    "{CONFIG}slowlog:\n  {field}: 0"
                ))
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn stalled_poll_reconnects_after_timeout() {
        use tokio::{net::TcpListener, time};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config: RedisSourceConfig = serde_yaml::from_str(&format!(
            "url: redis://{}\ndata_type: slowlog\nslowlog:\n  interval_secs: 1",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let (cx, shutdown) =
            SourceContext::new_shutdown(&crate::config::ComponentKey::from("redis"), tx);
        let task = tokio::spawn(config.build(cx).await.unwrap());
        let (_stalled, _) = time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        time::pause();
        time::advance(POLL_TIMEOUT).await;
        time::resume();
        time::timeout(Duration::from_secs(3), async {
            let (_retry, _) = listener.accept().await.unwrap();
            shutdown.shutdown_all(None).await;
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn shutdown_cancels_unresponsive_redis() {
        use tokio::{net::TcpListener, time::timeout};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config: RedisSourceConfig = serde_yaml::from_str(&format!(
            "url: redis://{}\ndata_type: slowlog",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let (cx, shutdown) =
            SourceContext::new_shutdown(&crate::config::ComponentKey::from("redis"), tx);
        let task = tokio::spawn(config.build(cx).await.unwrap());
        timeout(Duration::from_secs(2), async {
            let (_socket, _) = listener.accept().await.unwrap();
            shutdown.shutdown_all(None).await;
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[cfg(all(unix, feature = "redis-integration-tests"))]
    #[tokio::test]
    #[ignore = "requires redis-server on PATH"]
    async fn isolated_redis_slowlog() {
        use futures::StreamExt;
        use tokio::time::{sleep, timeout};

        // Slow log settings affect every database. Use a private, socket-only Redis.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("redis.sock");
        let mut server = tokio::process::Command::new("redis-server")
            .current_dir(dir.path())
            .args([
                "--port",
                "0",
                "--save",
                "",
                "--slowlog-log-slower-than",
                "0",
                "--unixsocket",
            ])
            .arg(&socket)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let url = format!("redis+unix://{}", socket.display());
        let client = redis::Client::open(url.as_str()).unwrap();
        let mut conn = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(conn) = client.get_multiplexed_async_connection().await {
                    break conn;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        redis::cmd("SET")
            .arg("private-key")
            .arg(&[0xff_u8, 0][..])
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        let config: RedisSourceConfig = serde_yaml::from_str(&format!(
            "url: {url}\ndata_type: slowlog\nslowlog:\n  count: 32\n  interval_secs: 1"
        ))
        .unwrap();
        let (tx, mut rx) = SourceSender::new_test();
        let (cx, shutdown) =
            SourceContext::new_shutdown(&crate::config::ComponentKey::from("redis"), tx);
        let task = tokio::spawn(config.build(cx).await.unwrap());
        timeout(Duration::from_secs(6), async {
            let mut seen = false;
            while let Some(event) = rx.next().await {
                let log = event.as_log();
                assert!(!format!("{event:?}").contains("private-key"));
                if log["command"] == "SET".into() {
                    assert!(!seen, "replayed a retained entry");
                    seen = true;
                    redis::cmd("GET")
                        .arg("private-key")
                        .query_async::<Vec<u8>>(&mut conn)
                        .await
                        .unwrap();
                } else if log["command"] == "GET".into() {
                    assert!(seen);
                    return;
                }
            }
            panic!("source closed before both commands arrived");
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(2), async {
            shutdown.shutdown_all(None).await;
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
        server.kill().await.unwrap();
    }
}
