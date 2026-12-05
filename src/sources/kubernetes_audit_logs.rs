use std::{path::PathBuf, time::Duration};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde_with::serde_as;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    file_source_common::{FingerprintStrategy, ReadFrom, ReadFromConfig},
    internal_event::emit,
    lookup::{OwnedValuePath, event_path, lookup_v2::OptionalValuePath, owned_value_path, path},
    schema::Definition,
};
use vrl::value::{Kind, Value, kind::Collection};

use super::util::file_server::{FileServerOptions, build_file_source_with_stream};
use crate::{
    config::{
        DataType, SourceAcknowledgementsConfig, SourceConfig, SourceContext, SourceOutput,
        log_schema,
    },
    event::{Event, LogEvent},
    internal_events::{
        FileEventsReceived, FileInternalMetricsConfig, KubernetesAuditLogsInvalidRecordError,
    },
};

/// Environment variable holding the current Kubernetes Node name.
const SELF_NODE_NAME_ENV_KEY: &str = "VECTOR_SELF_NODE_NAME";

/// Maximum number of bytes read from the beginning of an audit log file to compute its fingerprint.
///
/// Every Kubernetes audit record carries its `auditID` UUID within the first ~150 bytes, so a
/// 4 KiB cap uniquely identifies active and rotated files without reading multi-megabyte buffers
/// on each discovery tick.
const AUDIT_FINGERPRINT_MAX_BYTES: usize = 4096;

/// Configuration for the `kubernetes_audit_logs` source.
#[serde_as]
#[configurable_component(source(
    "kubernetes_audit_logs",
    "Collect audit logs from Kubernetes API servers."
))]
#[derive(Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct KubernetesAuditLogsConfig {
    /// Array of file patterns to include. Globbing is supported.
    #[configurable(metadata(docs::examples = "/var/log/kubernetes/audit/*.log"))]
    pub include: Vec<PathBuf>,

    /// Array of file patterns to exclude. Globbing is supported.
    ///
    /// Takes precedence over the `include` option.
    #[configurable(metadata(docs::examples = "**/excluded.log"))]
    pub exclude: Vec<PathBuf>,

    /// The name of the Kubernetes Node that is running.
    ///
    /// Configured to use an environment variable (`VECTOR_SELF_NODE_NAME`) by default,
    /// falling back to the local hostname if unset or empty.
    #[configurable(metadata(docs::examples = "control-plane-1"))]
    pub self_node_name: String,

    /// Overrides the name of the log field used to add the file path to each event.
    ///
    /// Set to `""` to suppress this key.
    #[configurable(metadata(docs::examples = "path"))]
    pub file_key: OptionalValuePath,

    /// Overrides the name of the log field used to add the current host/node name to each event.
    ///
    /// By default, the global `log_schema.host_key` option is used.
    /// Set to `""` to suppress this key.
    #[configurable(metadata(docs::examples = "hostname"))]
    pub host_key: Option<OptionalValuePath>,

    /// Overrides the name of the log field used to add the file offset to each event.
    ///
    /// Off by default; the offset is only added if this option is set.
    #[configurable(metadata(docs::examples = "offset"))]
    pub offset_key: Option<OptionalValuePath>,

    /// The directory used to persist file checkpoint positions.
    ///
    /// By default, the global `data_dir` option is used.
    /// Make sure the running user has write permissions to this directory.
    #[configurable(metadata(docs::examples = "/var/local/lib/vector/"))]
    #[configurable(metadata(docs::human_name = "Data Directory"))]
    pub data_dir: Option<PathBuf>,

    /// Configures where to start reading from within newly discovered files.
    pub read_from: ReadFromConfig,

    /// Ignore files with a data modification date older than the specified number of seconds.
    #[serde(alias = "ignore_older")]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::examples = 3600))]
    #[configurable(metadata(docs::human_name = "Ignore Older Files"))]
    pub ignore_older_secs: Option<u64>,

    /// The maximum size of a line before it is discarded.
    ///
    /// Defaults to 3 MiB (`3_145_728` bytes) to accommodate most Kubernetes API objects logged at
    /// `Request` and `RequestResponse` audit levels, though `RequestResponse` list calls can be
    /// larger and lines over this limit are discarded (losing audit records) unless you raise it
    /// or enable `kube-apiserver` truncation via `--audit-log-truncate-enabled` and
    /// `--audit-log-truncate-max-event-size`.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    pub max_line_bytes: usize,

    /// Max amount of bytes to read from a single file before switching over to the next file.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    pub max_read_bytes: usize,

    /// Prioritize draining the oldest files before moving on to read data from more recent files.
    pub oldest_first: bool,

    /// The delay between file discovery calls.
    #[serde(alias = "glob_minimum_cooldown")]
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[configurable(metadata(docs::type_unit = "milliseconds"))]
    #[configurable(metadata(docs::human_name = "Glob Minimum Cooldown"))]
    pub glob_minimum_cooldown_ms: Duration,

    /// How long to keep an open handle to a rotated log file.
    ///
    /// The default value represents no limit.
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[serde(rename = "rotate_wait_secs")]
    pub rotate_wait: Duration,

    /// The number of lines to read for generating the file checksum.
    ///
    /// Fingerprinting reads at most 4 KiB (`4096` bytes) from the start of each file regardless of
    /// line length.
    #[configurable(metadata(docs::type_unit = "lines"))]
    pub fingerprint_lines: usize,

    /// Ignore missing files when fingerprinting.
    pub ignore_not_found: bool,

    #[serde(default, deserialize_with = "crate::serde::bool_or_struct")]
    acknowledgements: SourceAcknowledgementsConfig,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    log_namespace: Option<bool>,

    internal_metrics: FileInternalMetricsConfig,
}

fn default_self_node_name_env_template() -> String {
    format!("${{{SELF_NODE_NAME_ENV_KEY}:-}}")
}

impl Default for KubernetesAuditLogsConfig {
    fn default() -> Self {
        Self {
            include: vec![PathBuf::from("/var/log/kubernetes/audit/*.log")],
            exclude: Vec::new(),
            self_node_name: default_self_node_name_env_template(),
            file_key: OptionalValuePath::from(owned_value_path!("file")),
            host_key: None,
            offset_key: None,
            data_dir: None,
            read_from: ReadFromConfig::Beginning,
            ignore_older_secs: None,
            max_line_bytes: 3 * 1024 * 1024,
            max_read_bytes: 256 * 1024,
            oldest_first: true,
            glob_minimum_cooldown_ms: Duration::from_secs(1),
            rotate_wait: Duration::from_secs(u64::MAX / 2),
            fingerprint_lines: 1,
            ignore_not_found: false,
            acknowledgements: SourceAcknowledgementsConfig::default(),
            log_namespace: None,
            internal_metrics: FileInternalMetricsConfig::default(),
        }
    }
}

impl KubernetesAuditLogsConfig {
    fn host_key(&self) -> Option<OwnedValuePath> {
        self.host_key
            .clone()
            .unwrap_or_else(|| log_schema().host_key().cloned().into())
            .path
    }
}

impl_generate_config_from_default!(KubernetesAuditLogsConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "kubernetes_audit_logs")]
impl SourceConfig for KubernetesAuditLogsConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let data_dir = cx
            .globals
            .resolve_and_make_data_subdir(self.data_dir.as_ref(), cx.key.id())?;
        let acknowledgements = cx.do_acknowledgements(self.acknowledgements);
        let log_namespace = cx.log_namespace(self.log_namespace);
        let include_file_metric_tag = self.internal_metrics.include_file_tag;

        let metadata = AuditEventMetadata {
            node_name: resolve_node_name_with(
                &self.self_node_name,
                |key| std::env::var(key).ok(),
                || crate::get_hostname().ok(),
            ),
            host_key: self.host_key(),
            file_key: self.file_key.clone().path,
            offset_key: self.offset_key.clone().and_then(|k| k.path),
        };

        let options = FileServerOptions {
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            ignore_checkpoints: false,
            read_from: ReadFrom::from(self.read_from),
            ignore_older_secs: self.ignore_older_secs,
            max_line_bytes: self.max_line_bytes,
            fingerprint_max_bytes: AUDIT_FINGERPRINT_MAX_BYTES,
            max_read_bytes: self.max_read_bytes,
            glob_minimum_cooldown: self.glob_minimum_cooldown_ms,
            fingerprint: FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: self.fingerprint_lines,
            },
            ignore_not_found: self.ignore_not_found,
            oldest_first: self.oldest_first,
            remove_after_secs: None,
            line_delimiter: Bytes::from_static(b"\n"),
            rotate_wait: self.rotate_wait,
            include_file_metric_tag,
        };

        build_file_source_with_stream(
            options,
            data_dir,
            cx.shutdown,
            cx.out,
            acknowledgements,
            |rx| rx,
            move |line| parse_audit_line(&line, &metadata, log_namespace, include_file_metric_tag),
        )
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let file_key = self.file_key.clone().path.map(LegacyKey::Overwrite);
        let host_key = self.host_key().map(LegacyKey::Overwrite);
        let offset_key = self
            .offset_key
            .clone()
            .and_then(|k| k.path)
            .map(LegacyKey::Overwrite);
        let (timestamp_key, timestamp_kind) = match log_namespace {
            LogNamespace::Legacy => (
                log_schema()
                    .timestamp_key()
                    .cloned()
                    .map(LegacyKey::Overwrite),
                Kind::timestamp(),
            ),
            LogNamespace::Vector => (None, Kind::timestamp().or_undefined()),
        };

        let base_definition = match log_namespace {
            LogNamespace::Legacy => {
                Definition::empty_legacy_namespace().unknown_fields(Kind::json())
            }
            LogNamespace::Vector => Definition::new_with_default_metadata(
                Kind::object(Collection::empty().with_unknown(Kind::json())),
                [log_namespace],
            ),
        };

        let schema_definition = base_definition
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                Self::NAME,
                timestamp_key,
                &owned_value_path!("timestamp"),
                timestamp_kind,
                Some("timestamp"),
            )
            .with_source_metadata(
                Self::NAME,
                host_key,
                &owned_value_path!("host"),
                Kind::bytes().or_undefined(),
                Some("host"),
            )
            .with_source_metadata(
                Self::NAME,
                offset_key,
                &owned_value_path!("offset"),
                Kind::integer(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                file_key,
                &owned_value_path!("file"),
                Kind::bytes(),
                None,
            );

        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

struct AuditEventMetadata {
    node_name: Option<String>,
    host_key: Option<OwnedValuePath>,
    file_key: Option<OwnedValuePath>,
    offset_key: Option<OwnedValuePath>,
}

fn resolve_node_name_with<E, H>(
    configured: &str,
    env_lookup: E,
    hostname_lookup: H,
) -> Option<String>
where
    E: FnOnce(&str) -> Option<String>,
    H: FnOnce() -> Option<String>,
{
    if configured.is_empty() || configured == default_self_node_name_env_template() {
        env_lookup(SELF_NODE_NAME_ENV_KEY)
            .filter(|value| !value.is_empty())
            .or_else(hostname_lookup)
    } else {
        Some(configured.to_owned())
    }
}

fn extract_audit_timestamp(event: &LogEvent) -> Option<DateTime<Utc>> {
    for field in [
        event_path!("stageTimestamp"),
        event_path!("requestReceivedTimestamp"),
    ] {
        if let Some(ts_str) = event.get(field).and_then(Value::to_str)
            && let Ok(dt) = DateTime::parse_from_rfc3339(ts_str)
        {
            return Some(dt.with_timezone(&Utc));
        }
    }
    None
}

fn parse_audit_line(
    line: &vector_lib::file_source::file_server::Line,
    meta: &AuditEventMetadata,
    log_namespace: LogNamespace,
    include_file_metric_tag: bool,
) -> Option<LogEvent> {
    if line.text.trim_ascii().is_empty() {
        return None;
    }

    let event_result = serde_json::from_slice::<serde_json::Value>(&line.text)
        .map_err(Into::into)
        .and_then(|json| match json {
            json @ serde_json::Value::Object(_) => Event::from_json_value(json, log_namespace),
            _ => Err("Expected a JSON object for Kubernetes audit log record.".into()),
        })
        .map(Event::into_log);
    let mut event = match event_result {
        Ok(event) => event,
        Err(error) => {
            emit(KubernetesAuditLogsInvalidRecordError {
                error: &error,
                file: &line.filename,
            });
            return None;
        }
    };

    let now = Utc::now();
    log_namespace.insert_vector_metadata(
        &mut event,
        log_schema().source_type_key(),
        path!("source_type"),
        Value::from_static_str(KubernetesAuditLogsConfig::NAME),
    );
    log_namespace.insert_vector_metadata(
        &mut event,
        log_schema().timestamp_key(),
        path!("ingest_timestamp"),
        now,
    );

    // The legacy `timestamp` field must always be a timestamp, so fall back to the ingest time
    // and overwrite any non-timestamp `timestamp` field from the audit record.
    if let Some(ts) = extract_audit_timestamp(&event)
        .or_else(|| (log_namespace == LogNamespace::Legacy).then_some(now))
    {
        log_namespace.insert_source_metadata(
            KubernetesAuditLogsConfig::NAME,
            &mut event,
            log_schema().timestamp_key().map(LegacyKey::Overwrite),
            path!("timestamp"),
            ts,
        );
    }

    if let Some(node_name) = &meta.node_name {
        log_namespace.insert_source_metadata(
            KubernetesAuditLogsConfig::NAME,
            &mut event,
            meta.host_key.as_ref().map(LegacyKey::Overwrite),
            path!("host"),
            node_name.clone(),
        );
    }

    log_namespace.insert_source_metadata(
        KubernetesAuditLogsConfig::NAME,
        &mut event,
        meta.offset_key.as_ref().map(LegacyKey::Overwrite),
        path!("offset"),
        line.start_offset,
    );

    log_namespace.insert_source_metadata(
        KubernetesAuditLogsConfig::NAME,
        &mut event,
        meta.file_key.as_ref().map(LegacyKey::Overwrite),
        path!("file"),
        line.filename.as_str(),
    );

    emit(FileEventsReceived {
        count: 1,
        file: &line.filename,
        byte_size: event.estimated_json_encoded_size_of(),
        include_file_metric_tag,
    });

    Some(event)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs::{self, File},
        future::Future,
        io::Write,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use futures::StreamExt;
    use indoc::indoc;
    use similar_asserts::assert_eq;
    use tempfile::tempdir;
    use tokio::time::timeout;
    use vector_lib::{
        event::MetricValue,
        event_test_util::{clear_recorded_events, contains_name_once},
        file_source::file_server::{CheckpointBarrier, Line},
        file_source_common::FileFingerprint,
        lookup::OwnedTargetPath,
        metrics::Controller,
    };

    use super::*;
    use crate::{
        SourceSender,
        config::{GenerateConfig, loading::interpolate_config_map_with_env_vars},
        event::EventStatus,
        shutdown::ShutdownSignal,
        test_util::{
            components::{
                COMPONENT_ERROR_TAGS, FILE_SOURCE_TAGS, assert_source_compliance,
                assert_source_error,
            },
            wait_for_atomic_usize_timeout_ms,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<KubernetesAuditLogsConfig>();
    }

    #[test]
    fn yaml_deserialization() {
        let parsed: KubernetesAuditLogsConfig = serde_yaml::from_str(indoc! {
            r"
            include:
              - /custom/audit/*.log
            ignore_older_secs: 3600
            rotate_wait_secs: 5
            self_node_name: control-plane-1
            ",
        })
        .unwrap();
        assert_eq!(
            parsed,
            KubernetesAuditLogsConfig {
                include: vec![PathBuf::from("/custom/audit/*.log")],
                ignore_older_secs: Some(3600),
                rotate_wait: Duration::from_secs(5),
                self_node_name: "control-plane-1".to_owned(),
                ..KubernetesAuditLogsConfig::default()
            }
        );
    }

    #[test]
    fn resolves_self_node_name_with_hostname_fallback() {
        assert_eq!(
            resolve_node_name_with(
                "explicit-node",
                |_| Some("env-node".to_owned()),
                || Some("host-fallback".to_owned())
            ),
            Some("explicit-node".to_owned())
        );
        assert_eq!(
            resolve_node_name_with(
                "${VECTOR_SELF_NODE_NAME:-}",
                |_| Some("env-node".to_owned()),
                || Some("host-fallback".to_owned())
            ),
            Some("env-node".to_owned())
        );
        assert_eq!(
            resolve_node_name_with(
                "${VECTOR_SELF_NODE_NAME:-}",
                |_| Some(String::new()),
                || Some("host-fallback".to_owned())
            ),
            Some("host-fallback".to_owned())
        );
        assert_eq!(
            resolve_node_name_with("", |_| None, || Some("host-fallback".to_owned())),
            Some("host-fallback".to_owned())
        );
    }

    #[test]
    fn generated_config_interpolates_without_self_node_name_env() {
        let generated = KubernetesAuditLogsConfig::generate_config();
        let config_map = generated.as_object().unwrap();

        let fallback_map = interpolate_config_map_with_env_vars(config_map, &HashMap::new())
            .expect("generated config must interpolate when VECTOR_SELF_NODE_NAME is unset");
        let fallback_config: KubernetesAuditLogsConfig =
            serde_json::from_value(serde_json::Value::Object(fallback_map)).unwrap();
        assert_eq!(fallback_config.self_node_name, "");
        assert_eq!(
            resolve_node_name_with(
                &fallback_config.self_node_name,
                |_| None,
                || Some("host-fallback".to_owned()),
            ),
            Some("host-fallback".to_owned())
        );

        let env = HashMap::from([(
            SELF_NODE_NAME_ENV_KEY.to_owned(),
            "control-plane-1".to_owned(),
        )]);
        let env_map = interpolate_config_map_with_env_vars(config_map, &env)
            .expect("generated config must interpolate when VECTOR_SELF_NODE_NAME is set");
        let env_config: KubernetesAuditLogsConfig =
            serde_json::from_value(serde_json::Value::Object(env_map)).unwrap();
        assert_eq!(env_config.self_node_name, "control-plane-1");
        assert_eq!(
            resolve_node_name_with(
                &env_config.self_node_name,
                |_| None,
                || Some("host-fallback".to_owned()),
            ),
            Some("control-plane-1".to_owned())
        );
    }

    #[test]
    fn output_schema_definition_legacy_and_vector_namespaces() {
        let config = KubernetesAuditLogsConfig::default();

        let legacy = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true)
            .unwrap();
        assert_eq!(
            legacy.event_kind().as_object().unwrap().unknown_kind(),
            Kind::json().or_undefined()
        );
        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("timestamp"))),
            Kind::timestamp()
        );
        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("host"))),
            Kind::bytes().or_undefined()
        );
        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("file"))),
            Kind::bytes()
        );
        assert_eq!(
            legacy.meaning_path("timestamp"),
            Some(&OwnedTargetPath::event(owned_value_path!("timestamp")))
        );
        assert_eq!(
            legacy.meaning_path("host"),
            Some(&OwnedTargetPath::event(owned_value_path!("host")))
        );

        let vector = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true)
            .unwrap();
        assert_eq!(
            vector,
            Definition::new_with_default_metadata(
                Kind::object(Collection::empty().with_unknown(Kind::json())),
                [LogNamespace::Vector]
            )
            .with_metadata_field(
                &owned_value_path!("vector", "source_type"),
                Kind::bytes(),
                None
            )
            .with_metadata_field(
                &owned_value_path!("vector", "ingest_timestamp"),
                Kind::timestamp(),
                None
            )
            .with_metadata_field(
                &owned_value_path!("kubernetes_audit_logs", "timestamp"),
                Kind::timestamp().or_undefined(),
                Some("timestamp")
            )
            .with_metadata_field(
                &owned_value_path!("kubernetes_audit_logs", "host"),
                Kind::bytes().or_undefined(),
                Some("host")
            )
            .with_metadata_field(
                &owned_value_path!("kubernetes_audit_logs", "offset"),
                Kind::integer(),
                None
            )
            .with_metadata_field(
                &owned_value_path!("kubernetes_audit_logs", "file"),
                Kind::bytes(),
                None
            )
        );
    }

    #[tokio::test]
    async fn build_rejects_empty_include_and_invalid_glob() {
        let dir = tempdir().unwrap();

        let (tx, _rx) = SourceSender::new_test();
        let empty_include = KubernetesAuditLogsConfig {
            include: Vec::new(),
            ..test_audit_config(&dir, LogNamespace::Legacy)
        };
        assert!(empty_include.can_acknowledge());
        assert!(
            empty_include
                .build(SourceContext::new_test(tx, None))
                .await
                .is_err()
        );

        let (tx, _rx) = SourceSender::new_test();
        let invalid_include = KubernetesAuditLogsConfig {
            include: vec![PathBuf::from("/var/log/kubernetes/audit/[unclosed.log")],
            ..test_audit_config(&dir, LogNamespace::Legacy)
        };
        let error = invalid_include
            .build(SourceContext::new_test(tx, None))
            .await
            .err()
            .expect("invalid include glob must fail build");
        assert!(error.to_string().contains("[unclosed.log"), "{error}");

        let (tx, _rx) = SourceSender::new_test();
        let invalid_exclude = KubernetesAuditLogsConfig {
            exclude: vec![PathBuf::from("/var/log/kubernetes/audit/[bad-exclude.log")],
            ..test_audit_config(&dir, LogNamespace::Legacy)
        };
        let error = invalid_exclude
            .build(SourceContext::new_test(tx, None))
            .await
            .err()
            .expect("invalid exclude glob must fail build");
        assert!(error.to_string().contains("[bad-exclude.log"), "{error}");
    }

    #[test]
    fn rejects_empty_invalid_and_non_object_json_lines() {
        let meta = AuditEventMetadata {
            node_name: Some("control-plane-1".to_owned()),
            host_key: Some(owned_value_path!("host")),
            file_key: Some(owned_value_path!("file")),
            offset_key: Some(owned_value_path!("offset")),
        };

        for ns in [LogNamespace::Legacy, LogNamespace::Vector] {
            for blank_input in [b"".as_slice(), b"   \t\r"] {
                clear_recorded_events();
                let line = Line {
                    text: Bytes::copy_from_slice(blank_input),
                    filename: "/var/log/kubernetes/audit/audit.log".to_owned(),
                    file_id: FileFingerprint::DevInode(1, 2),
                    start_offset: 0,
                    end_offset: blank_input.len() as u64,
                    checkpoint_barrier: CheckpointBarrier::new(),
                };
                assert!(
                    parse_audit_line(&line, &meta, ns, false).is_none(),
                    "expected blank line `{}` to be skipped in {ns:?}",
                    String::from_utf8_lossy(blank_input)
                );
                let err = contains_name_once("")
                    .expect_err("blank line must not emit any internal event");
                assert!(
                    err.starts_with("Missing event"),
                    "expected no recorded events for blank line `{}` in {ns:?}, got: {err}",
                    String::from_utf8_lossy(blank_input)
                );
            }

            for bad_input in [
                b"not valid json{".as_slice(),
                b"{\"auditID\":\"\xff\"}",
                b"[1, 2, 3]",
                b"\"just a string\"",
                b"42",
                b"true",
                b"null",
            ] {
                clear_recorded_events();
                let line = Line {
                    text: Bytes::copy_from_slice(bad_input),
                    filename: "/var/log/kubernetes/audit/audit.log".to_owned(),
                    file_id: FileFingerprint::DevInode(1, 2),
                    start_offset: 0,
                    end_offset: bad_input.len() as u64,
                    checkpoint_barrier: CheckpointBarrier::new(),
                };
                assert!(
                    parse_audit_line(&line, &meta, ns, false).is_none(),
                    "expected line `{}` to be rejected in {ns:?}",
                    String::from_utf8_lossy(bad_input)
                );
                contains_name_once("KubernetesAuditLogsInvalidRecordError").unwrap_or_else(|err| {
                    panic!(
                        "expected invalid-record error for `{}` in {ns:?}: {err}",
                        String::from_utf8_lossy(bad_input)
                    )
                });
            }
        }
    }

    #[test]
    fn normalizes_legacy_fallback_timestamp_only_in_legacy_namespace() {
        let meta = AuditEventMetadata {
            node_name: None,
            host_key: None,
            file_key: None,
            offset_key: None,
        };
        let text = Bytes::from_static(br#"{"auditID":"x","timestamp":123}"#);
        let line = Line {
            end_offset: text.len() as u64,
            text,
            filename: "/var/log/kubernetes/audit/audit.log".to_owned(),
            file_id: FileFingerprint::DevInode(1, 2),
            start_offset: 0,
            checkpoint_barrier: CheckpointBarrier::new(),
        };

        let legacy = parse_audit_line(&line, &meta, LogNamespace::Legacy, false).unwrap();
        assert!(
            matches!(legacy["timestamp"], Value::Timestamp(_)),
            "expected legacy `timestamp` to be normalized, got {:?}",
            legacy["timestamp"]
        );

        let vector = parse_audit_line(&line, &meta, LogNamespace::Vector, false).unwrap();
        assert_eq!(vector["timestamp"], Value::Integer(123));
        assert_eq!(
            vector.get(&OwnedTargetPath::metadata(owned_value_path!(
                "kubernetes_audit_logs",
                "timestamp"
            ))),
            None
        );
        assert!(matches!(
            vector.get(&OwnedTargetPath::metadata(owned_value_path!(
                "vector",
                "ingest_timestamp"
            ))),
            Some(Value::Timestamp(_))
        ));
    }

    #[derive(Clone, Copy, Eq, PartialEq)]
    enum AckingMode {
        NoAcks,
        Unfinalized,
        Acks,
    }

    fn test_audit_config(
        dir: &tempfile::TempDir,
        log_namespace: LogNamespace,
    ) -> KubernetesAuditLogsConfig {
        let data_dir = dir.path().join(".data");
        fs::create_dir_all(&data_dir).unwrap();
        KubernetesAuditLogsConfig {
            include: vec![dir.path().join("*.log")],
            self_node_name: "control-plane-1".to_owned(),
            data_dir: Some(data_dir),
            glob_minimum_cooldown_ms: Duration::from_millis(100),
            log_namespace: Some(log_namespace == LogNamespace::Vector),
            internal_metrics: FileInternalMetricsConfig {
                include_file_tag: true,
            },
            ..Default::default()
        }
    }

    async fn run_audit_source(
        config: &KubernetesAuditLogsConfig,
        acking_mode: AckingMode,
        event_counter: Option<Arc<AtomicUsize>>,
        assert_compliance: bool,
        inner: impl Future<Output = ()>,
    ) -> Vec<Event> {
        let run = async move {
            let (tx, mut rx): (
                SourceSender,
                Box<dyn futures::Stream<Item = Event> + Send + Unpin>,
            ) = match acking_mode {
                AckingMode::Acks => {
                    let (tx, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
                    (tx, Box::new(rx))
                }
                AckingMode::Unfinalized => {
                    let (tx, rx) = SourceSender::new_test_finalize(EventStatus::Rejected);
                    (tx, Box::new(rx))
                }
                AckingMode::NoAcks => {
                    let (tx, rx) = SourceSender::new_test();
                    (tx, Box::new(rx))
                }
            };

            let (trigger_shutdown, shutdown, _) = ShutdownSignal::new_wired();
            let mut cx = SourceContext::new_test(tx, None);
            cx.shutdown = shutdown;
            cx.acknowledgements = !matches!(acking_mode, AckingMode::NoAcks);

            let source_fut = config.build(cx).await.unwrap();
            let source = tokio::spawn(source_fut);

            let result = if let Some(counter) = event_counter {
                let (relay_tx, mut relay_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
                tokio::spawn(async move {
                    while let Some(event) = rx.next().await {
                        counter.fetch_add(1, Ordering::SeqCst);
                        relay_tx.send(event).ok();
                    }
                });

                inner.await;
                drop(trigger_shutdown);

                timeout(Duration::from_secs(5), async move {
                    let mut events = Vec::new();
                    while let Some(event) = relay_rx.recv().await {
                        events.push(event);
                    }
                    events
                })
                .await
                .expect("Timed out waiting for audit events")
            } else {
                inner.await;
                drop(trigger_shutdown);

                timeout(Duration::from_secs(5), rx.collect::<Vec<_>>())
                    .await
                    .expect("Timed out waiting for audit stream to close")
            };

            timeout(Duration::from_secs(5), source)
                .await
                .expect("Audit source did not shut down")
                .expect("Audit source panicked")
                .expect("Audit source failed");

            result
        };

        if assert_compliance {
            assert_source_compliance(&FILE_SOURCE_TAGS, run).await
        } else {
            run.await
        }
    }

    #[tokio::test]
    async fn collects_audit_events_with_stage_and_fallback_timestamps() {
        let dir = tempdir().unwrap();
        let config = test_audit_config(&dir, LogNamespace::Legacy);
        let audit_path = dir.path().join("audit.log");
        let counter = Arc::new(AtomicUsize::new(0));

        let received = run_audit_source(
            &config,
            AckingMode::NoAcks,
            Some(Arc::clone(&counter)),
            true,
            async {
            let mut file = File::create(&audit_path).unwrap();
            writeln!(
                file,
                r#"{{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"Metadata","auditID":"a1","stage":"ResponseComplete","verb":"list","requestReceivedTimestamp":"2026-01-01T10:00:00Z","stageTimestamp":"2026-01-01T10:00:02.500Z"}}"#
            )
            .unwrap();
            writeln!(
                file,
                r#"{{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"Metadata","auditID":"a2","stage":"RequestReceived","verb":"get","requestReceivedTimestamp":"2026-01-01T10:05:00Z"}}"#
            )
            .unwrap();
            file.flush().unwrap();
            wait_for_atomic_usize_timeout_ms(&counter, |v| v == 2, 5000).await;
        })
        .await;

        assert_eq!(received.len(), 2);

        let first = received[0].as_log();
        assert_eq!(first["auditID"], "a1".into());
        assert_eq!(first["verb"], "list".into());
        assert_eq!(first["source_type"], "kubernetes_audit_logs".into());
        assert_eq!(first["host"], "control-plane-1".into());
        assert_eq!(first["file"], audit_path.to_string_lossy().as_ref().into());
        assert_eq!(first["stageTimestamp"], "2026-01-01T10:00:02.500Z".into());
        assert_eq!(
            first["timestamp"],
            DateTime::parse_from_rfc3339("2026-01-01T10:00:02.500Z")
                .unwrap()
                .with_timezone(&Utc)
                .into()
        );

        let second = received[1].as_log();
        assert_eq!(second["auditID"], "a2".into());
        assert_eq!(
            second["timestamp"],
            DateTime::parse_from_rfc3339("2026-01-01T10:05:00Z")
                .unwrap()
                .with_timezone(&Utc)
                .into()
        );
    }

    async fn large_request_response_and_malformed_lines(acking_mode: AckingMode) {
        let dir = tempdir().unwrap();
        let config = test_audit_config(&dir, LogNamespace::Vector);
        let audit_path = dir.path().join("audit.log");
        let counter = Arc::new(AtomicUsize::new(0));
        let large_payload = "x".repeat(200 * 1024);

        let audit_run = run_audit_source(
            &config,
            acking_mode,
            Some(Arc::clone(&counter)),
            true,
            async {
                let mut file = File::create(&audit_path).unwrap();
                writeln!(file, "corrupt-line").unwrap();
                writeln!(file, "[\"not-an-object\"]").unwrap();
                file.write_all(b"{\"auditID\":\"\xff\"}\n").unwrap();
                writeln!(file).unwrap();
                writeln!(
                    file,
                    r#"{{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"RequestResponse","auditID":"large-1","stageTimestamp":"2026-02-01T00:00:00Z","requestObject":{{"data":"{large_payload}"}}}}"#
                )
                .unwrap();
                file.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 1, 5000).await;
            },
        );
        let received = assert_source_error(&COMPONENT_ERROR_TAGS, audit_run).await;

        let metrics = Controller::get().unwrap().capture_metrics();
        assert!(
            metrics.iter().any(|metric| {
                metric.name() == "component_errors_total"
                    && matches!(metric.value(), MetricValue::Counter { value } if *value >= 3.0)
                    && metric.tags().is_some_and(|tags| {
                        tags.get("error_code") == Some("invalid_json")
                            && tags.get("error_type") == Some("parser_failed")
                            && tags.get("stage") == Some("processing")
                            && tags.get("file").is_none()
                    })
            }),
            "expected component_errors_total counter with error_code=invalid_json"
        );

        assert_eq!(received.len(), 1);
        let log = received[0].as_log();
        assert_eq!(log["auditID"], "large-1".into());
        assert_eq!(log["requestObject.data"], large_payload.into());
        assert_eq!(
            log.get(&OwnedTargetPath::metadata(owned_value_path!(
                "vector",
                "source_type"
            ))),
            Some(&Value::from("kubernetes_audit_logs"))
        );
        assert!(
            log.get(&OwnedTargetPath::metadata(owned_value_path!(
                "vector",
                "ingest_timestamp"
            )))
            .is_some()
        );
        assert_eq!(
            log.get(&OwnedTargetPath::metadata(owned_value_path!(
                "kubernetes_audit_logs",
                "host"
            ))),
            Some(&Value::from("control-plane-1"))
        );
        assert_eq!(
            log.get(&OwnedTargetPath::metadata(owned_value_path!(
                "kubernetes_audit_logs",
                "timestamp"
            ))),
            Some(&Value::from(
                DateTime::parse_from_rfc3339("2026-02-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            ))
        );

        if acking_mode == AckingMode::Acks {
            // Skipped malformed lines before `large-1` must have resolved as Delivered so the
            // checkpoint advanced past them and restarting yields zero duplicates.
            let restarted = run_audit_source(&config, AckingMode::Acks, None, false, async {
                tokio::time::sleep(Duration::from_millis(250)).await;
            })
            .await;
            assert_eq!(restarted, [] as [Event; 0]);
        }
    }

    #[tokio::test]
    async fn handles_large_request_response_and_malformed_lines() {
        large_request_response_and_malformed_lines(AckingMode::NoAcks).await;
    }

    #[tokio::test]
    async fn handles_large_request_response_and_malformed_lines_acknowledged() {
        large_request_response_and_malformed_lines(AckingMode::Acks).await;
    }

    #[tokio::test]
    async fn fingerprints_large_first_audit_record_across_restart() {
        let dir = tempdir().unwrap();
        let config = test_audit_config(&dir, LogNamespace::Legacy);
        let audit_path = dir.path().join("audit.log");
        let large_payload = "y".repeat(200 * 1024);

        // First line exceeds AUDIT_FINGERPRINT_MAX_BYTES (4096) so the fingerprint is
        // computed from its prefix containing auditID.
        let counter = Arc::new(AtomicUsize::new(0));
        let first_run = run_audit_source(
            &config,
            AckingMode::Acks,
            Some(Arc::clone(&counter)),
            true,
            async {
                let mut file = File::create(&audit_path).unwrap();
                writeln!(
                    file,
                    r#"{{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"RequestResponse","auditID":"first-large","stageTimestamp":"2026-02-01T00:00:00Z","requestObject":{{"data":"{large_payload}"}}}}"#
                )
                .unwrap();
                file.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 1, 5000).await;
            },
        )
        .await;
        assert_eq!(first_run.len(), 1);
        assert_eq!(first_run[0].as_log()["auditID"], "first-large".into());

        // Restarting and appending another event must resume from the checkpoint without
        // re-reading the large first record.
        let counter = Arc::new(AtomicUsize::new(0));
        let second_run = run_audit_source(
            &config,
            AckingMode::Acks,
            Some(Arc::clone(&counter)),
            true,
            async {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&audit_path)
                    .unwrap();
                writeln!(
                    file,
                    r#"{{"kind":"Event","apiVersion":"audit.k8s.io/v1","level":"Metadata","auditID":"second-small","stageTimestamp":"2026-02-01T00:01:00Z"}}"#
                )
                .unwrap();
                file.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 1, 5000).await;
            },
        )
        .await;
        assert_eq!(second_run.len(), 1);
        assert_eq!(second_run[0].as_log()["auditID"], "second-small".into());
    }

    #[tokio::test]
    async fn respects_acknowledgements_and_rotation_checkpoints() {
        let dir = tempdir().unwrap();
        let config = KubernetesAuditLogsConfig {
            include: vec![dir.path().join("audit*.log")],
            ..test_audit_config(&dir, LogNamespace::Legacy)
        };
        let active_path = dir.path().join("audit.log");
        let rotated_path = dir.path().join("audit-2026-01-01.log");

        // Rejected batch must not advance checkpoint.
        let counter = Arc::new(AtomicUsize::new(0));
        let first_run = run_audit_source(
            &config,
            AckingMode::Unfinalized,
            Some(Arc::clone(&counter)),
            true,
            async {
                let mut file = File::create(&active_path).unwrap();
                writeln!(
                    file,
                    r#"{{"auditID":"retry-me","stageTimestamp":"2026-01-01T00:00:00Z"}}"#
                )
                .unwrap();
                file.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 1, 5000).await;
            },
        )
        .await;
        assert_eq!(first_run.len(), 1);

        // Rotate file before restart; Delivered ack should replay and commit checkpoint.
        fs::rename(&active_path, &rotated_path).unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let second_run = run_audit_source(
            &config,
            AckingMode::Acks,
            Some(Arc::clone(&counter)),
            true,
            async {
                let mut active = File::create(&active_path).unwrap();
                writeln!(
                    active,
                    r#"{{"auditID":"after-rotate","stageTimestamp":"2026-01-01T00:01:00Z"}}"#
                )
                .unwrap();
                active.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 2, 5000).await;
            },
        )
        .await;
        assert_eq!(second_run.len(), 2);

        // Third run with Delivered checkpoint must yield zero duplicate events.
        let third_run = run_audit_source(&config, AckingMode::Acks, None, false, async {
            tokio::time::sleep(Duration::from_millis(250)).await;
        })
        .await;
        assert_eq!(third_run, [] as [Event; 0]);
    }

    #[tokio::test]
    async fn rejected_audit_event_followed_by_skipped_lines_replays_after_restart() {
        let dir = tempdir().unwrap();
        let config = test_audit_config(&dir, LogNamespace::Legacy);
        let audit_path = dir.path().join("audit.log");

        // Skipped lines resolve as Delivered right away. They must not move the checkpoint past
        // the rejected `retry-me` event. Waiting for both events ensures the skipped lines in
        // between have been acknowledged too.
        let counter = Arc::new(AtomicUsize::new(0));
        let first_run = run_audit_source(
            &config,
            AckingMode::Unfinalized,
            Some(Arc::clone(&counter)),
            false,
            async {
                let mut file = File::create(&audit_path).unwrap();
                writeln!(
                    file,
                    r#"{{"auditID":"retry-me","stageTimestamp":"2026-01-01T00:00:00Z"}}"#
                )
                .unwrap();
                writeln!(file).unwrap();
                writeln!(file, "not valid json{{").unwrap();
                writeln!(
                    file,
                    r#"{{"auditID":"after-skipped","stageTimestamp":"2026-01-01T00:01:00Z"}}"#
                )
                .unwrap();
                file.flush().unwrap();
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 2, 5000).await;
            },
        )
        .await;
        assert_eq!(first_run.len(), 2);

        let counter = Arc::new(AtomicUsize::new(0));
        let second_run = run_audit_source(
            &config,
            AckingMode::Acks,
            Some(Arc::clone(&counter)),
            false,
            async {
                wait_for_atomic_usize_timeout_ms(&counter, |v| v == 2, 5000).await;
            },
        )
        .await;
        let audit_ids = second_run
            .iter()
            .map(|event| event.as_log()["auditID"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            audit_ids,
            [Value::from("retry-me"), Value::from("after-skipped")]
        );
    }
}
