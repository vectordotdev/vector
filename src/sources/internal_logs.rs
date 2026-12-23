use chrono::Utc;
use futures::{StreamExt, stream};
use tracing_subscriber::filter::LevelFilter;
use vector_lib::{
    codecs::BytesDeserializerConfig,
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    internal_event::emit,
    lookup::{OwnedValuePath, event_path, lookup_v2::OptionalValuePath, owned_value_path, path},
    schema::Definition,
};
use vrl::value::Kind;

use crate::{
    SourceSender,
    config::{DataType, SourceConfig, SourceContext, SourceOutput},
    event::{EstimatedJsonEncodedSizeOf, Event, LogEvent},
    internal_events::{InternalLogsBytesReceived, InternalLogsEventsReceived, StreamClosedError},
    shutdown::ShutdownSignal,
    trace::TraceSubscription,
};

const HOST: &str = "host";
const PID: &str = "pid";

/// Configuration for the `internal_logs` source.
#[configurable_component(source(
    "internal_logs",
    "Expose internal log messages emitted by the running Vector instance."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct InternalLogsConfig {
    /// Overrides the name of the log field used to add the current hostname to each event.
    ///
    /// By default, the [global `log_schema.host_key` option][global_host_key] is used.
    ///
    /// Set to `""` to suppress this key.
    ///
    /// [global_host_key]: https://vector.dev/docs/reference/configuration/global-options/#log_schema.host_key
    host_key: Option<OptionalValuePath>,

    /// Overrides the name of the log field used to add the current process ID to each event.
    ///
    /// By default, `"pid"` is used.
    ///
    /// Set to `""` to suppress this key.
    #[serde(default = "default_pid_key")]
    pid_key: OptionalValuePath,

    /// The maximum verbosity of log events to expose.
    ///
    /// If unset, the source receives the log events selected by the log filter Vector was
    /// started with (`VECTOR_LOG`, `--verbose`, and `--quiet`), including any target-specific
    /// directives.
    ///
    /// If set, log events at this severity level and above are delivered to this source,
    /// independently of that startup log filter.
    ///
    /// This setting takes effect once the configuration has been loaded. The few events emitted
    /// before that, during early startup, are captured at the startup log level (with a floor of
    /// `info`), so exposing `debug` or `trace` events from early startup additionally requires
    /// starting Vector with a verbose startup log level (for example, `VECTOR_LOG=debug`).
    #[serde(default)]
    level: Option<LogLevel>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,
}

/// A log verbosity level.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Expose all log events.
    Trace,

    /// Expose log events at the `DEBUG` level and above.
    Debug,

    /// Expose log events at the `INFO` level and above.
    Info,

    /// Expose log events at the `WARN` level and above.
    Warn,

    /// Expose only log events at the `ERROR` level.
    Error,
}

impl LogLevel {
    /// Parses the level recorded on internal log events at `metadata.level`.
    fn from_event_level(level: &[u8]) -> Option<Self> {
        match level {
            b"TRACE" => Some(Self::Trace),
            b"DEBUG" => Some(Self::Debug),
            b"INFO" => Some(Self::Info),
            b"WARN" => Some(Self::Warn),
            b"ERROR" => Some(Self::Error),
            _ => None,
        }
    }
}

impl From<LogLevel> for tracing::Level {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Trace => Self::TRACE,
            LogLevel::Debug => Self::DEBUG,
            LogLevel::Info => Self::INFO,
            LogLevel::Warn => Self::WARN,
            LogLevel::Error => Self::ERROR,
        }
    }
}

impl From<LogLevel> for LevelFilter {
    fn from(level: LogLevel) -> Self {
        tracing::Level::from(level).into()
    }
}

fn default_pid_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(PID))
}

impl_generate_config_from_default!(InternalLogsConfig);

impl Default for InternalLogsConfig {
    fn default() -> InternalLogsConfig {
        InternalLogsConfig {
            host_key: None,
            pid_key: default_pid_key(),
            level: None,
            log_namespace: None,
        }
    }
}

impl InternalLogsConfig {
    /// Generates the `schema::Definition` for this component.
    fn schema_definition(&self, log_namespace: LogNamespace) -> Definition {
        let host_key = self
            .host_key
            .clone()
            .unwrap_or(log_schema().host_key().cloned().into())
            .path
            .map(LegacyKey::Overwrite);
        let pid_key = self.pid_key.clone().path.map(LegacyKey::Overwrite);

        // There is a global and per-source `log_namespace` config.
        // The source config overrides the global setting and is merged here.
        BytesDeserializerConfig
            .schema_definition(log_namespace)
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                InternalLogsConfig::NAME,
                host_key,
                &owned_value_path!(HOST),
                Kind::bytes().or_undefined(),
                Some(HOST),
            )
            .with_source_metadata(
                InternalLogsConfig::NAME,
                pid_key,
                &owned_value_path!(PID),
                Kind::integer(),
                None,
            )
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "internal_logs")]
impl SourceConfig for InternalLogsConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let host_key = self
            .host_key
            .clone()
            .unwrap_or(log_schema().host_key().cloned().into())
            .path;
        let pid_key = self.pid_key.clone().path;

        // The broadcast channel feeding all `internal_logs` sources is filtered at the most
        // verbose level registered by any running source; events below this source's own level
        // are dropped from its stream in `run`. The registration lives as long as the source, so
        // that removing or reconfiguring the source through a reload lowers the level again.
        let broadcast_registration =
            crate::trace::register_broadcast_level(self.level.map(Into::into));

        let subscription = TraceSubscription::subscribe();

        let level = self.level;
        let log_namespace = cx.log_namespace(self.log_namespace);

        Ok(crate::sources::source_with_error(async move {
            let _broadcast_registration = broadcast_registration;
            run(
                host_key,
                pid_key,
                level,
                subscription,
                cx.out,
                cx.shutdown,
                log_namespace,
            )
            .await
        }))
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let schema_definition =
            self.schema_definition(global_log_namespace.merge(self.log_namespace));

        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

/// Checks whether a log event is at `max_level` or above in severity. Events whose level is
/// missing or unrecognised are passed through.
fn within_max_level(log: &LogEvent, max_level: Option<LogLevel>) -> bool {
    let Some(level) = log
        .get(event_path!("metadata", "level"))
        .and_then(|value| value.as_bytes())
        .and_then(|bytes| LogLevel::from_event_level(bytes))
        .map(tracing::Level::from)
    else {
        return true;
    };
    match max_level {
        Some(max) => level <= tracing::Level::from(max),
        // Records bridged from the `log` crate carry the `log` target in their metadata, and their
        // original target in the `log.target` field.
        None => log
            .get(event_path!("log.target"))
            .or_else(|| log.get(event_path!("metadata", "target")))
            .map(|value| value.to_string_lossy())
            .is_none_or(|target| crate::trace::startup_filter_enables(&target, level)),
    }
}

/// Checks whether a log event is TRACE instrumentation emitted under an `internal_logs` source's
/// own span, such as the output's `EventsSent` or the buffer's per-item logs. Forwarding an event
/// emits more of these, so at `trace` verbosity they would be forwarded indefinitely.
fn is_own_trace_instrumentation(log: &LogEvent) -> bool {
    let is_trace = log
        .get(event_path!("metadata", "level"))
        .and_then(|value| value.as_bytes())
        .is_some_and(|level| level.as_ref() == b"TRACE");

    is_trace
        && log
            .get(event_path!("vector", "component_type"))
            .and_then(|value| value.as_bytes())
            .is_some_and(|component_type| {
                component_type.as_ref() == InternalLogsConfig::NAME.as_bytes()
            })
}

async fn run(
    host_key: Option<OwnedValuePath>,
    pid_key: Option<OwnedValuePath>,
    max_level: Option<LogLevel>,
    mut subscription: TraceSubscription,
    mut out: SourceSender,
    shutdown: ShutdownSignal,
    log_namespace: LogNamespace,
) -> vector_lib::source_sender::SendResult {
    let hostname = crate::get_hostname();
    let pid = std::process::id();

    // Chain any log events that were captured during early buffering to the front,
    // and then continue with the normal stream of internal log events.
    let buffered_events = subscription.buffered_events().await;
    let mut rx = stream::iter(buffered_events.into_iter().flatten())
        .chain(subscription.into_stream())
        .take_until(shutdown);

    // Note: This loop, or anything called within it, MUST NOT generate
    // any logs that don't break the loop, as that could cause an
    // infinite loop since it receives all such logs. Broadcast lag is
    // reported by `TraceSubscription::into_stream` itself, after an event
    // has been received, so its log cannot lag the receiver again.
    while let Some(mut log) = rx.next().await {
        // The broadcast channel is shared by all `internal_logs` sources and carries events for
        // the most verbose of them, so events below this source's level must be dropped here.
        if !within_max_level(&log, max_level) || is_own_trace_instrumentation(&log) {
            continue;
        }

        // TODO: Should this actually be in memory size?
        let byte_size = log.estimated_json_encoded_size_of().get();
        let json_byte_size = log.estimated_json_encoded_size_of();
        // This event doesn't emit any log
        emit(InternalLogsBytesReceived { byte_size });
        emit(InternalLogsEventsReceived {
            count: 1,
            byte_size: json_byte_size,
        });

        if let Ok(hostname) = &hostname {
            let legacy_host_key = host_key.as_ref().map(LegacyKey::Overwrite);
            log_namespace.insert_source_metadata(
                InternalLogsConfig::NAME,
                &mut log,
                legacy_host_key,
                path!(HOST),
                hostname.to_owned(),
            );
        }

        let legacy_pid_key = pid_key.as_ref().map(LegacyKey::Overwrite);
        log_namespace.insert_source_metadata(
            InternalLogsConfig::NAME,
            &mut log,
            legacy_pid_key,
            path!(PID),
            pid,
        );

        log_namespace.insert_standard_vector_source_metadata(
            &mut log,
            InternalLogsConfig::NAME,
            Utc::now(),
        );

        if let Err(error) = out.send_event(Event::from(log)).await {
            // this wont trigger any infinite loop considering it stops the component
            emit(StreamClosedError { count: 1 });
            return Err(error);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use futures::Stream;
    use tokio::time::{Duration, sleep};
    use vector_lib::{SpanField, event::Value, lookup::OwnedTargetPath};
    use vrl::value::kind::Collection;

    use serial_test::serial;
    use vrl::event_path;

    use super::*;
    use crate::{
        event::Event,
        test_util::{
            collect_ready,
            components::{SOURCE_TAGS, assert_source_compliance},
        },
        trace,
    };
    #[cfg(feature = "sources-socket")]
    use {
        crate::{
            sources::socket::SocketConfig,
            test_util::{addr::next_addr, wait_for_tcp},
        },
        socket2::SockRef,
        tokio::{
            io::AsyncWriteExt,
            net::{TcpStream, UdpSocket},
            time::timeout,
        },
        tracing_subscriber::filter::LevelFilter,
    };

    #[test]
    fn generates_config() {
        crate::test_util::test_generate_config::<InternalLogsConfig>();
    }

    // This test is fairly overloaded with different cases.
    //
    // Unfortunately, this can't be easily split out into separate test
    // cases because `consume_early_buffer` (called within the
    // `start_source` helper) panics when called more than once.
    #[tokio::test]
    #[serial]
    async fn receives_logs() {
        trace::init(false, false, "debug", 10, None);
        trace::reset_early_buffer();

        assert_source_compliance(&SOURCE_TAGS, run_test()).await;
    }

    // Register test-specific span fields so they appear in the SPAN_FIELDS allowlist.
    inventory::submit!(SpanField("component_new_field"));
    inventory::submit!(SpanField("component_numerical_field"));

    async fn run_test() {
        let test_id: u8 = rand::random();
        let start = chrono::Utc::now();

        error!(message = "Before source started without span.", %test_id);

        let span = error_span!(
            "source",
            component_kind = "source",
            component_id = "foo",
            component_type = "internal_logs",
        );
        let enter = span.enter();

        error!(message = "Before source started.", %test_id);

        drop(enter); // don't hold the span guard across an await point

        let rx = start_source().await;

        let enter = span.enter();

        error!(message = "After source started.", %test_id);

        {
            let nested_span = error_span!(
                "nested span",
                component_kind = "bar",
                component_new_field = "baz",
                component_numerical_field = 1,
                ignored_field = "foobarbaz",
            );
            let _enter = nested_span.enter();
            error!(message = "In a nested span.", %test_id);
        }

        drop(enter);

        sleep(Duration::from_millis(1)).await;
        let mut events = collect_ready(rx);
        let test_id = Value::from(test_id.to_string());
        events.retain(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id));

        let end = chrono::Utc::now();

        assert_eq!(events.len(), 4);

        assert_eq!(
            events[0].as_log()["message"],
            "Before source started without span.".into()
        );
        assert_eq!(
            events[1].as_log()["message"],
            "Before source started.".into()
        );
        assert_eq!(
            events[2].as_log()["message"],
            "After source started.".into()
        );
        assert_eq!(events[3].as_log()["message"], "In a nested span.".into());

        for (i, event) in events.iter().enumerate() {
            let log = event.as_log();
            let timestamp = *log["timestamp"]
                .as_timestamp()
                .expect("timestamp isn't a timestamp");
            assert!(timestamp >= start);
            assert!(timestamp <= end);
            assert_eq!(log["metadata.kind"], "event".into());
            assert_eq!(log["metadata.level"], "ERROR".into());
            // The first log event occurs outside our custom span
            if i == 0 {
                assert!(log.get(event_path!("vector", "component_id")).is_none());
                assert!(log.get(event_path!("vector", "component_kind")).is_none());
                assert!(log.get(event_path!("vector", "component_type")).is_none());
            } else if i < 3 {
                assert_eq!(log["vector.component_id"], "foo".into());
                assert_eq!(log["vector.component_kind"], "source".into());
                assert_eq!(log["vector.component_type"], "internal_logs".into());
            } else {
                // The last event occurs in a nested span. Here, we expect
                // parent fields to be preserved (unless overwritten), new
                // fields to be added, and filtered fields to not exist.
                assert_eq!(log["vector.component_id"], "foo".into());
                assert_eq!(log["vector.component_kind"], "bar".into());
                assert_eq!(log["vector.component_type"], "internal_logs".into());
                assert_eq!(log["vector.component_new_field"], "baz".into());
                assert_eq!(log["vector.component_numerical_field"], 1.into());
                assert!(log.get(event_path!("vector", "ignored_field")).is_none());
            }
        }
    }

    async fn start_source() -> impl Stream<Item = Event> + Unpin {
        start_source_with_config(InternalLogsConfig::default()).await
    }

    async fn start_source_with_config(
        config: InternalLogsConfig,
    ) -> impl Stream<Item = Event> + Unpin {
        let (tx, rx) = SourceSender::new_test();

        let source = config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);
        sleep(Duration::from_millis(1)).await;
        trace::stop_early_buffering();
        rx
    }

    // The console log level is set to `debug` here, so during the startup window debug events
    // are captured into the early buffer, and the source's `level` of `info` must drop the
    // buffered debug event from its output. Once the source is running, the broadcast level
    // falls to the source's `info`, keeping later debug events out as well.
    #[tokio::test]
    #[serial]
    async fn drops_events_below_configured_level() {
        trace::init(false, false, "debug", 10, None);
        trace::reset_early_buffer();

        let test_id: u8 = rand::random();
        debug!(message = "Buffered debug message.", %test_id);

        let config = InternalLogsConfig {
            level: Some(LogLevel::Info),
            ..Default::default()
        };
        let rx = start_source_with_config(config).await;

        debug!(message = "Debug message.", %test_id);
        info!(message = "Info message.", %test_id);

        sleep(Duration::from_millis(50)).await;
        let mut events = collect_ready(rx);
        let test_id = Value::from(test_id.to_string());
        events.retain(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id));

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].as_log()["message"], "Info message.".into());
    }

    // The console log level is set to `info` here, so trace events would normally not even be
    // generated, but a source configured with `level: trace` must raise the broadcast level and
    // receive them.
    #[tokio::test]
    #[serial]
    async fn receives_events_below_console_level_when_configured() {
        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let config = InternalLogsConfig {
            level: Some(LogLevel::Trace),
            ..Default::default()
        };
        let rx = start_source_with_config(config).await;

        let test_id: u8 = rand::random();
        trace!(message = "Trace message.", %test_id);
        info!(message = "Info message.", %test_id);

        sleep(Duration::from_millis(50)).await;
        let mut events = collect_ready(rx);
        let test_id = Value::from(test_id.to_string());
        events.retain(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id));

        assert_eq!(events.len(), 2);
        assert_eq!(events[0].as_log()["message"], "Trace message.".into());
        assert_eq!(events[1].as_log()["message"], "Info message.".into());
    }

    async fn messages_for(rx: impl Stream<Item = Event> + Unpin, test_id: u8) -> Vec<String> {
        sleep(Duration::from_millis(50)).await;
        let test_id = Value::from(test_id.to_string());
        collect_ready(rx)
            .into_iter()
            .filter(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id))
            .map(|event| event.as_log()["message"].to_string_lossy().into_owned())
            .collect()
    }

    // An omitted `level` inherits the startup filter, so `VECTOR_LOG=off` forwards nothing.
    #[tokio::test]
    #[serial]
    async fn omitted_level_inherits_off_startup_filter() {
        trace::init(false, false, "off", 10, None);
        trace::reset_early_buffer();

        let test_id: u8 = rand::random();
        error!(message = "Buffered error.", %test_id);

        let rx = start_source().await;

        error!(message = "Error.", %test_id);
        info!(message = "Info.", %test_id);

        assert!(messages_for(rx, test_id).await.is_empty());
    }

    // An omitted `level` honours target-specific directives in the startup filter.
    #[tokio::test]
    #[serial]
    async fn omitted_level_inherits_target_specific_startup_filter() {
        trace::init(
            false,
            false,
            "off,internal_logs_test_target=debug",
            10,
            None,
        );
        trace::reset_early_buffer();

        let rx = start_source().await;

        let test_id: u8 = rand::random();
        debug!(target: "internal_logs_test_target", message = "Allowed target.", %test_id);
        trace!(target: "internal_logs_test_target", message = "Allowed target, too verbose.", %test_id);
        error!(target: "internal_logs_other_target", message = "Other target.", %test_id);

        assert_eq!(messages_for(rx, test_id).await, ["Allowed target."]);
    }

    // An explicit `level` filters independently of the startup filter and of other sources.
    #[tokio::test]
    #[serial]
    async fn explicit_level_is_independent_per_source() {
        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let (inherit_tx, inherit_rx) = SourceSender::new_test();
        let (debug_tx, debug_rx) = SourceSender::new_test();
        let debug_config = InternalLogsConfig {
            level: Some(LogLevel::Debug),
            ..Default::default()
        };
        for (config, tx) in [
            (InternalLogsConfig::default(), inherit_tx),
            (debug_config, debug_tx),
        ] {
            let source = config
                .build(SourceContext::new_test(tx, None))
                .await
                .unwrap();
            tokio::spawn(source);
        }
        sleep(Duration::from_millis(1)).await;
        trace::stop_early_buffering();

        let test_id: u8 = rand::random();
        debug!(message = "Debug.", %test_id);
        info!(message = "Info.", %test_id);

        assert_eq!(messages_for(inherit_rx, test_id).await, ["Info."]);
        assert_eq!(messages_for(debug_rx, test_id).await, ["Debug.", "Info."]);
    }

    // Forwarding an event emits TRACE logs from within the source's own span; at `level: trace`
    // those must not be forwarded again, or the source feeds itself indefinitely.
    #[tokio::test]
    #[serial]
    async fn trace_level_does_not_forward_its_own_instrumentation() {
        use tracing::Instrument;

        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let (tx, rx) = SourceSender::new_test();
        let config = InternalLogsConfig {
            level: Some(LogLevel::Trace),
            ..Default::default()
        };
        let source = config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        let span = error_span!(
            "source",
            component_kind = "source",
            component_id = "internal_logs_self_loop",
            component_type = "internal_logs",
        );
        tokio::spawn(source.instrument(span));
        sleep(Duration::from_millis(1)).await;
        trace::stop_early_buffering();

        let test_id: u8 = rand::random();
        info!(message = "Trigger.", %test_id);

        sleep(Duration::from_millis(200)).await;
        let events = collect_ready(rx);
        let own: Vec<_> = events
            .iter()
            .filter(|event| {
                event.as_log().get(event_path!("vector", "component_id"))
                    == Some(&Value::from("internal_logs_self_loop"))
            })
            .collect();
        assert!(own.is_empty(), "forwarded own events: {own:?}");
    }

    // A component spawned while no `internal_logs` source is running keeps its span across a
    // reload that adds one, so the span's fields must have been captured regardless.
    #[tokio::test]
    #[serial]
    async fn captures_span_fields_created_before_source_started() {
        assert_captures_span_fields_created_before_source_started("info").await;
    }

    #[tokio::test]
    #[serial]
    async fn captures_span_fields_created_before_source_started_when_logging_is_off() {
        assert_captures_span_fields_created_before_source_started("off").await;
    }

    async fn assert_captures_span_fields_created_before_source_started(levels: &str) {
        trace::init(false, false, levels, 10, None);
        trace::reset_early_buffer();
        trace::stop_early_buffering();

        let span = error_span!(
            "source",
            component_kind = "source",
            component_id = "foo",
            component_type = "file",
        );

        let (tx, rx) = SourceSender::new_test();
        let config = InternalLogsConfig {
            level: Some(LogLevel::Info),
            ..Default::default()
        };
        let source = config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);
        sleep(Duration::from_millis(1)).await;

        let test_id: u8 = rand::random();
        {
            let _enter = span.enter();
            error!(message = "In pre-existing span.", %test_id);
        }

        sleep(Duration::from_millis(50)).await;
        let test_id = Value::from(test_id.to_string());
        let events: Vec<_> = collect_ready(rx)
            .into_iter()
            .filter(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id))
            .collect();

        assert_eq!(events.len(), 1);
        let log = events[0].as_log();
        assert_eq!(log["vector.component_id"], "foo".into());
        assert_eq!(log["vector.component_kind"], "source".into());
        assert_eq!(log["vector.component_type"], "file".into());
    }

    // Records bridged from the `log` crate must be filtered by their original target.
    #[tokio::test]
    #[serial]
    async fn omitted_level_filters_bridged_records_by_original_target() {
        trace::init(false, false, "off,internal_logs_test_dep=debug", 10, None);
        trace::reset_early_buffer();

        let rx = start_source().await;

        let message = format!("Bridged record {}.", rand::random::<u64>());
        tracing_log::log::debug!(target: "internal_logs_test_dep", "{message}");

        sleep(Duration::from_millis(50)).await;
        let matching = collect_ready(rx)
            .into_iter()
            .filter(|event| event.as_log()["message"] == message.as_str().into())
            .count();
        assert_eq!(matching, 1);
    }

    // An explicit `level` more verbose than the startup filter must also raise the `log` crate's
    // ceiling, or bridged records are discarded before reaching `tracing`.
    #[tokio::test]
    #[serial]
    async fn explicit_level_raises_log_crate_ceiling() {
        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let config = InternalLogsConfig {
            level: Some(LogLevel::Debug),
            ..Default::default()
        };
        let rx = start_source_with_config(config).await;

        let message = format!("Bridged debug record {}.", rand::random::<u64>());
        tracing_log::log::debug!(target: "internal_logs_test_dep", "{message}");

        sleep(Duration::from_millis(50)).await;
        let matching = collect_ready(rx)
            .into_iter()
            .filter(|event| event.as_log()["message"] == message.as_str().into())
            .count();
        assert_eq!(matching, 1);
    }

    #[cfg(feature = "sources-socket")]
    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn tcp_framing_error_includes_peer_addr() {
        // Source and connection tasks share this test thread and its subscriber.
        let _subscriber = tracing::subscriber::set_default(trace::internal_logs_test_subscriber(
            LevelFilter::WARN,
        ));
        trace::reset_early_buffer();
        let logs = start_source_with_config(InternalLogsConfig {
            level: Some(LogLevel::Warn),
            ..Default::default()
        })
        .await;

        let (guard, addr) = next_addr();
        let (tx, mut events) = SourceSender::new_test();
        let source = SocketConfig::make_basic_tcp_config(addr)
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);
        wait_for_tcp(addr).await;
        drop(guard);

        let mut client = TcpStream::connect(addr).await.unwrap();
        let peer_addr = client.local_addr().unwrap();
        client.write_all(b"ready\npartial").await.unwrap();
        timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap();

        // Reset with an incomplete frame in the decoder so it reports a framing error.
        SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(client);

        let error_code = Value::from("decoder_frame");
        let mut logs = logs.filter(|event| {
            futures::future::ready(
                event.as_log().get(event_path!("error_code")) == Some(&error_code),
            )
        });
        let event = timeout(Duration::from_secs(5), logs.next())
            .await
            .unwrap()
            .unwrap();
        let log = event.as_log();
        assert_eq!(log["peer_addr"], peer_addr.to_string().into());
        assert_eq!(log["metadata.target"], "codecs::internal_events".into());
    }

    #[cfg(feature = "sources-socket")]
    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn udp_datagram_logs_include_sender() {
        let _subscriber = tracing::subscriber::set_default(trace::internal_logs_test_subscriber(
            LevelFilter::INFO,
        ));
        trace::reset_early_buffer();
        let mut logs = start_source_with_config(InternalLogsConfig {
            level: Some(LogLevel::Info),
            ..Default::default()
        })
        .await
        .filter(|event| {
            futures::future::ready(event.as_log().get(event_path!("message")).is_some_and(
                |message| {
                    matches!(
                        message.to_string_lossy().as_ref(),
                        "Listening."
                            | "Failed deserializing frame."
                            | "Discarding frame larger than max_length."
                    )
                },
            ))
        });

        let (guard, addr) = next_addr();
        let config: SocketConfig = serde_yaml::from_str(&format!(
            "mode: udp\naddress: {addr}\nmax_length: 2\ndecoding:\n  codec: json"
        ))
        .unwrap();
        let (tx, _events) = SourceSender::new_test();
        let source = config
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);

        let wait = Duration::from_secs(5);
        let listening = timeout(wait, logs.next()).await.unwrap().unwrap();
        let log = listening.as_log();
        assert_eq!(log["message"], "Listening.".into());
        assert_eq!(log["address"], addr.to_string().into());
        assert!(log.get(event_path!("peer_addr")).is_none());
        drop(guard);

        let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for (sender, payload, message) in [
            (&first, &b"x"[..], "Failed deserializing frame."),
            (&second, &b"y"[..], "Failed deserializing frame."),
            (
                &second,
                &b"{} "[..],
                "Discarding frame larger than max_length.",
            ),
        ] {
            sender.send_to(payload, addr).await.unwrap();
            let event = timeout(wait, logs.next()).await.unwrap().unwrap();
            let log = event.as_log();
            assert_eq!(log["message"], message.into());
            assert_eq!(
                log["peer_addr"],
                sender.local_addr().unwrap().to_string().into()
            );
        }
    }

    // Register a span field through the same macro downstream crates would use, then verify
    // that emitting a log inside a span carrying that field captures it onto the log event.
    // This is the regression check for `register_extra_span_field!` extending the
    // `SpanFields::record` allowlist beyond the built-in `component_*` prefix.
    vector_lib::register_extra_span_field!("internal_logs_test_extra_field");

    #[tokio::test]
    #[serial]
    async fn registered_extra_span_field_is_captured() {
        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let test_id: u8 = rand::random();
        let rx = start_source().await;

        {
            let span = error_span!(
                "extras",
                component_id = "foo",
                internal_logs_test_extra_field = "captured",
                some_other_field = "dropped",
            );
            let _enter = span.enter();
            error!(message = "With extra field.", %test_id);
        }

        sleep(Duration::from_millis(1)).await;
        let mut events = collect_ready(rx);
        let test_id_value = Value::from(test_id.to_string());
        events.retain(|event| event.as_log().get(event_path!("test_id")) == Some(&test_id_value));

        assert_eq!(events.len(), 1);
        let log = events[0].as_log();
        assert_eq!(
            log["vector.internal_logs_test_extra_field"],
            "captured".into()
        );
        // The unregistered span field is still filtered out.
        assert!(log.get(event_path!("vector", "some_other_field")).is_none());
    }

    // NOTE: This test requires #[serial] because it directly interacts with global tracing state.
    // This is a pre-existing limitation around tracing initialization in tests.
    #[tokio::test]
    #[serial]
    async fn repeated_logs_are_not_rate_limited() {
        trace::init(false, false, "info", 10, None);
        trace::reset_early_buffer();

        let rx = start_source().await;

        // Generate 20 identical log messages with the same component_id
        for _ in 0..20 {
            info!(component_id = "test", "Repeated test message.");
        }

        sleep(Duration::from_millis(50)).await;
        let events = collect_ready(rx);

        // Filter to only our test messages
        let test_events: Vec<_> = events
            .iter()
            .filter(|e| {
                e.as_log()
                    .get(event_path!("message"))
                    .is_some_and(|m| m.to_string_lossy() == "Repeated test message.")
            })
            .collect();

        // We should receive all 20 messages, no rate limiting.
        assert_eq!(
            test_events.len(),
            20,
            "internal_logs source should capture all repeated messages without rate limiting"
        );
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = InternalLogsConfig::default();

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_meaning(OwnedTargetPath::event_root(), "message")
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(InternalLogsConfig::NAME, "pid"),
                    Kind::integer(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(InternalLogsConfig::NAME, "host"),
                    Kind::bytes().or_undefined(),
                    Some("host"),
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let mut config = InternalLogsConfig::default();

        let pid_key = "pid_a_pid_a_pid_pid_pid";

        config.pid_key = OptionalValuePath::from(owned_value_path!(pid_key));

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(
            &owned_value_path!("message"),
            Kind::bytes(),
            Some("message"),
        )
        .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
        .with_event_field(&owned_value_path!(pid_key), Kind::integer(), None)
        .with_event_field(&owned_value_path!("timestamp"), Kind::timestamp(), None)
        .with_event_field(
            &owned_value_path!("host"),
            Kind::bytes().or_undefined(),
            Some("host"),
        );

        assert_eq!(definitions, Some(expected_definition));
    }

    // Verify that broadcast lag is surfaced via `component_discarded_events_total` rather
    // than being silently swallowed.
    //
    // Strategy: run inside a single-threaded tokio runtime (the default for `#[tokio::test]`).
    // While the current task holds the CPU without yielding, no other tokio tasks are scheduled.
    // We flood the broadcast channel (capacity 99) with more events than it can hold. The source
    // task cannot poll between emits, so the broadcast overflows and records a lag count. After
    // we yield, the source observes the lag and emits `ComponentEventsDropped`.
    #[tokio::test]
    #[serial]
    async fn broadcast_lag_increments_discarded_metric() {
        trace::init(false, false, "error", 10, None);
        vector_lib::metrics::init_test();
        trace::reset_early_buffer();

        // The downstream receiver is kept alive but never polled, so the source does not stop
        // on a closed output and no events are consumed downstream before we check the metric.
        let (tx, _rx) = SourceSender::new_test();
        let source = InternalLogsConfig::default()
            .build(SourceContext::new_test(tx, None))
            .await
            .unwrap();
        tokio::spawn(source);

        // Yield so the source task subscribes and starts polling the broadcast, then stop early
        // buffering so new events go to the live broadcast.
        tokio::task::yield_now().await;
        trace::stop_early_buffering();
        tokio::task::yield_now().await;

        let controller =
            vector_lib::metrics::Controller::get().expect("metrics controller must be initialized");
        controller.reset();

        // Emit more events than the broadcast capacity (99) without yielding. In a
        // single-threaded runtime this guarantees the source task cannot poll between emits,
        // so the broadcast overflows and accumulates a lag count.
        for i in 0usize..200 {
            error!(message = "Broadcast lag test.", i);
        }

        // Yield enough times for the source task to observe the lag and emit
        // `ComponentEventsDropped`.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        let discarded_any = controller
            .capture_metrics()
            .into_iter()
            .any(|m| m.name() == "component_discarded_events_total");

        assert!(
            discarded_any,
            "expected component_discarded_events_total to be emitted when broadcast lags"
        );
    }

    // After a lag, the broadcast receiver points at the oldest slot of a full buffer. Any log
    // emitted before the next receive, such as the `ComponentEventsDropped` error, overwrites
    // that slot and lags the receiver again. Verify the source still delivers the newest event of
    // the burst instead of repeating that cycle.
    #[tokio::test]
    #[serial]
    async fn recovers_after_broadcast_lag() {
        trace::init(false, false, "error", 10, None);
        trace::reset_early_buffer();

        let mut rx = start_source().await;

        // Overflow the broadcast (capacity 99) without yielding, so the source lags on its next
        // receive. The last event is the newest one retained by the broadcast.
        for i in 0usize..200 {
            error!(message = "Broadcast lag test.", i);
        }
        error!(message = "Last event after lag.");

        let last = Value::from("Last event after lag.");
        let delivered = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.next().await {
                if event.as_log().get(event_path!("message")) == Some(&last) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);

        assert!(
            delivered,
            "source did not deliver events after broadcast lag"
        );
    }
}
