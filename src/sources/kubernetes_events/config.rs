use std::{collections::BTreeSet, num::NonZeroUsize, path::PathBuf};

use vector_lib::{
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    lookup::{OwnedTargetPath, owned_value_path},
    schema::{Definition, meaning},
};
use vrl::{
    path::{OwnedSegment, PathPrefix},
    value::{Kind, kind::Collection},
};

pub(super) const DEFAULT_MAX_EVENT_AGE_SECS: u64 = 3600;
pub(super) const DEFAULT_DEDUPE_RETENTION_SECS: u64 = 3600;
pub(super) const DEFAULT_DEDUPE_MAX_ENTRIES: usize = 100_000;
pub(super) const DEFAULT_WATCH_TIMEOUT_SECS: u32 = 290;
pub(super) const MAX_WATCH_TIMEOUT_SECS: u32 = 294;
pub(super) const DEFAULT_IDENTITY_ENV_VAR: &str = "VECTOR_SELF_POD_NAME";
pub(super) const FALLBACK_IDENTITY_ENV_VAR: &str = "HOSTNAME";
pub(super) const POD_NAMESPACE_ENV_VAR: &str = "VECTOR_SELF_POD_NAMESPACE";
pub(super) const SERVICE_ACCOUNT_NAMESPACE_PATH: &str =
    "/var/run/secrets/kubernetes.io/serviceaccount/namespace";
pub(super) const DEFAULT_LEASE_DURATION_SECS: u64 = 15;
pub(super) const DEFAULT_RENEW_DEADLINE_SECS: u64 = 10;
pub(super) const DEFAULT_RETRY_PERIOD_SECS: u64 = 2;

/// Configuration for the `kubernetes_events` source.
#[configurable_component(source(
    "kubernetes_events",
    "Collect cluster events from the Kubernetes API."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct KubernetesEventsConfig {
    /// Path to a kubeconfig file. If omitted, in-cluster configuration or the local kubeconfig is used.
    #[configurable(metadata(docs::examples = "/path/to/kubeconfig"))]
    pub(super) kube_config_file: Option<PathBuf>,

    /// Limits the collection to the specified namespaces. If empty, all namespaces are watched.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "kube-system"))]
    pub(super) namespaces: Vec<String>,

    /// Kubernetes selectors applied to the events list and watch requests.
    #[serde(default)]
    pub(super) selectors: KubernetesEventsSelectorsConfig,

    /// Client-side filters applied to received events.
    ///
    /// An event is forwarded only if it matches every non-empty list.
    #[serde(default)]
    pub(super) include: KubernetesEventsIncludeConfig,

    /// Maximum age of an event to forward.
    #[serde(default = "default_max_event_age_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Maximum Event Age"))]
    pub(super) max_event_age_seconds: u64,

    /// Deduplication settings.
    #[serde(default)]
    pub(super) deduplication: KubernetesEventsDeduplicationConfig,

    /// Timeout applied to the Kubernetes watch call.
    ///
    /// Must be between 1 and 294 seconds.
    #[serde(default = "default_watch_timeout_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Watch Timeout"))]
    pub(super) watch_timeout_seconds: u32,

    /// Lease-based leader election settings for running multiple replicas safely.
    ///
    /// The elected leader stores the last safely handled Kubernetes `resourceVersion` for each
    /// watch stream as an annotation on the Lease object. When another replica takes over, it
    /// resumes each watch from that checkpoint. Duplicates can still occur during the failover
    /// window, so downstream consumers that require exactly-once behavior should deduplicate on
    /// the emitted `event_uid` and the event's `resourceVersion`. If the checkpoint data would
    /// exceed Kubernetes' total annotation size limit, Vector keeps renewing the Lease without a
    /// checkpoint and the next leader starts with a fresh list.
    #[serde(default)]
    pub(super) leader_election: KubernetesEventsLeaderElectionConfig,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub(super) log_namespace: Option<bool>,
}

/// Kubernetes selectors applied to the events list and watch requests.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct KubernetesEventsSelectorsConfig {
    /// [Field selector][field_selector] applied to the events list and watch requests.
    ///
    /// [field_selector]: https://kubernetes.io/docs/concepts/overview/working-with-objects/field-selectors/
    #[configurable(metadata(docs::examples = "regarding.kind=Pod"))]
    pub(super) field: Option<String>,

    /// [Label selector][label_selector] applied to the events list and watch requests.
    ///
    /// This matches the labels of the Event objects themselves, not the labels of the objects they
    /// refer to. Most Kubernetes components emit Events without labels.
    ///
    /// [label_selector]: https://kubernetes.io/docs/concepts/overview/working-with-objects/labels/#label-selectors
    #[configurable(metadata(docs::examples = "app.kubernetes.io/managed-by=helm"))]
    pub(super) label: Option<String>,
}

/// Client-side filters applied to received events.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct KubernetesEventsIncludeConfig {
    /// Restricts the source to the specified event types (for example, `Warning`). Empty means all types.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "Warning"))]
    pub(super) types: Vec<String>,

    /// Restricts the source to the specified reasons. Empty means all reasons.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "FailedScheduling"))]
    pub(super) reasons: Vec<String>,

    /// Restricts the source to the specified involved object kinds. Empty means all kinds.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "Pod"))]
    pub(super) involved_object_kinds: Vec<String>,
}

/// Deduplication settings.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct KubernetesEventsDeduplicationConfig {
    /// Retention window for deduplication state.
    ///
    /// Must be greater than zero. This should be at least as large as `max_event_age_seconds`;
    /// otherwise a watch restart can re-emit events that are older than the retention window but
    /// still within the maximum age.
    #[serde(default = "default_dedupe_retention_seconds")]
    #[configurable(metadata(
        docs::type_unit = "seconds",
        docs::human_name = "Deduplication Retention"
    ))]
    pub(super) retention_seconds: u64,

    /// Maximum number of events tracked in the deduplication cache.
    ///
    /// When the cache is full, the least recently seen event is evicted. An evicted event can be
    /// emitted again if the watch restarts and lists it, and an update to it is emitted without
    /// `old_event`.
    #[serde(default = "default_dedupe_max_entries")]
    #[configurable(metadata(docs::type_unit = "events"))]
    pub(super) max_entries: NonZeroUsize,

    /// When enabled, the previous version of the event is included in the emitted payload on updates.
    ///
    /// This keeps a full copy of each tracked event in the deduplication cache, which increases
    /// memory usage.
    #[serde(default)]
    pub(super) include_previous_event: bool,
}

impl Default for KubernetesEventsDeduplicationConfig {
    fn default() -> Self {
        Self {
            retention_seconds: DEFAULT_DEDUPE_RETENTION_SECS,
            max_entries: default_dedupe_max_entries(),
            include_previous_event: false,
        }
    }
}

/// Configuration for Kubernetes Lease-based leader election.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct KubernetesEventsLeaderElectionConfig {
    /// Enables Lease-based leader election.
    #[serde(default)]
    pub(super) enabled: bool,

    /// Name of the Kubernetes Lease object used for coordination.
    ///
    /// This is required when leader election is enabled. All replicas of the same logical source
    /// must use the same name, and separate sources in the same Lease namespace must use different
    /// names.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "vector-kubernetes-events"))]
    pub(super) lease_name: Option<String>,

    /// Namespace containing the Kubernetes Lease object.
    ///
    /// If omitted, Vector uses `VECTOR_SELF_POD_NAMESPACE`, then the in-cluster service account
    /// namespace file, then `default`.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "observability"))]
    pub(super) lease_namespace: Option<String>,

    /// Environment variable containing this replica's leader election identity.
    ///
    /// Vector reads this environment variable and falls back to `HOSTNAME` if it is unset or
    /// empty.
    ///
    /// The resolved value must be unique per replica; if two replicas share an identity, both
    /// treat the Lease as self-held and stream events simultaneously. In Kubernetes, expose
    /// `metadata.name` via the Downward API as `VECTOR_SELF_POD_NAME`, or point
    /// `identity_env_var` at another environment variable with a unique per-replica value (for
    /// example, when running multiple Vector processes on the same host).
    #[serde(default = "default_identity_env_var")]
    #[configurable(metadata(docs::examples = "VECTOR_SELF_POD_NAME"))]
    pub(super) identity_env_var: String,

    /// Lease duration.
    ///
    /// Must be greater than `renew_deadline_seconds`.
    #[serde(default = "default_lease_duration_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Lease Duration"))]
    pub(super) lease_duration_seconds: u64,

    /// Maximum time this replica will continue as leader without a successful renewal.
    ///
    /// Must be greater than `retry_period_seconds` and less than `lease_duration_seconds`.
    #[serde(default = "default_renew_deadline_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Renew Deadline"))]
    pub(super) renew_deadline_seconds: u64,

    /// Time between leader election acquire and renew attempts.
    ///
    /// Must be greater than zero and less than `renew_deadline_seconds`.
    #[serde(default = "default_retry_period_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Retry Period"))]
    pub(super) retry_period_seconds: u64,
}

impl Default for KubernetesEventsLeaderElectionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            lease_name: None,
            lease_namespace: None,
            identity_env_var: DEFAULT_IDENTITY_ENV_VAR.to_string(),
            lease_duration_seconds: DEFAULT_LEASE_DURATION_SECS,
            renew_deadline_seconds: DEFAULT_RENEW_DEADLINE_SECS,
            retry_period_seconds: DEFAULT_RETRY_PERIOD_SECS,
        }
    }
}

impl Default for KubernetesEventsConfig {
    fn default() -> Self {
        Self {
            kube_config_file: None,
            namespaces: Vec::new(),
            selectors: KubernetesEventsSelectorsConfig::default(),
            include: KubernetesEventsIncludeConfig::default(),
            max_event_age_seconds: DEFAULT_MAX_EVENT_AGE_SECS,
            deduplication: KubernetesEventsDeduplicationConfig::default(),
            watch_timeout_seconds: DEFAULT_WATCH_TIMEOUT_SECS,
            leader_election: KubernetesEventsLeaderElectionConfig::default(),
            log_namespace: None,
        }
    }
}

impl_generate_config_from_default!(KubernetesEventsConfig);

const fn default_max_event_age_seconds() -> u64 {
    DEFAULT_MAX_EVENT_AGE_SECS
}

const fn default_dedupe_retention_seconds() -> u64 {
    DEFAULT_DEDUPE_RETENTION_SECS
}

const fn default_dedupe_max_entries() -> NonZeroUsize {
    NonZeroUsize::new(DEFAULT_DEDUPE_MAX_ENTRIES).expect("static non-zero number")
}

const fn default_watch_timeout_seconds() -> u32 {
    DEFAULT_WATCH_TIMEOUT_SECS
}

fn default_identity_env_var() -> String {
    DEFAULT_IDENTITY_ENV_VAR.to_string()
}

const fn default_lease_duration_seconds() -> u64 {
    DEFAULT_LEASE_DURATION_SECS
}

const fn default_renew_deadline_seconds() -> u64 {
    DEFAULT_RENEW_DEADLINE_SECS
}

const fn default_retry_period_seconds() -> u64 {
    DEFAULT_RETRY_PERIOD_SECS
}

pub(super) fn schema_definition(log_namespace: LogNamespace) -> Definition {
    schema_definition_for_paths(
        log_namespace,
        log_schema().message_key_target_path(),
        log_schema().timestamp_key_target_path(),
    )
}

const RESERVED_EVENT_FIELDS: [&str; 4] = [
    "event",
    "old_event",
    "reporting_controller",
    "reporting_instance",
];
const RESERVED_METADATA_FIELDS: [&str; 2] = ["vector", KubernetesEventsConfig::NAME];

fn validate_log_schema_path(name: &str, path: &OwnedTargetPath) -> Result<(), String> {
    let Some(OwnedSegment::Field(first)) = path.path.segments.first() else {
        return Err(format!(
            "invalid `{name}` target path `{path}`: must start with an object field"
        ));
    };

    match path.prefix {
        PathPrefix::Event if RESERVED_EVENT_FIELDS.contains(&first.as_str()) => Err(format!(
            "invalid `{name}` target path `{path}`: conflicts with reserved `kubernetes_events` field `.{first}`"
        )),
        PathPrefix::Metadata if RESERVED_METADATA_FIELDS.contains(&first.as_str()) => Err(format!(
            "invalid `{name}` target path `{path}`: conflicts with reserved metadata field `%{first}`"
        )),
        _ => Ok(()),
    }
}

pub(super) fn validate_log_schema_paths(
    message_path: Option<&OwnedTargetPath>,
    timestamp_path: Option<&OwnedTargetPath>,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for (name, path) in [
        ("log_schema.message_key", message_path),
        ("log_schema.timestamp_key", timestamp_path),
    ] {
        if let Some(path) = path
            && let Err(error) = validate_log_schema_path(name, path)
        {
            errors.push(error);
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn schema_definition_for_paths(
    log_namespace: LogNamespace,
    message_path: Option<&OwnedTargetPath>,
    timestamp_path: Option<&OwnedTargetPath>,
) -> Definition {
    let mut namespaces = BTreeSet::new();
    namespaces.insert(log_namespace);

    // The log always carries the Kubernetes note as the message (empty string when absent) and
    // the event time as the timestamp, at the global log schema paths, regardless of the log
    // namespace.
    let mut definition =
        Definition::new_with_default_metadata(Kind::object(Collection::any()), namespaces);
    if let Some(message_path) = message_path
        && validate_log_schema_path("log_schema.message_key", message_path).is_ok()
    {
        definition = definition.with_field(message_path, Kind::bytes(), Some(meaning::MESSAGE));
    }
    if let Some(timestamp_path) = timestamp_path
        && validate_log_schema_path("log_schema.timestamp_key", timestamp_path).is_ok()
    {
        definition =
            definition.with_field(timestamp_path, Kind::timestamp(), Some(meaning::TIMESTAMP));
    }
    definition
        .with_standard_vector_source_metadata()
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::InsertIfEmpty(owned_value_path!("namespace"))),
            &owned_value_path!("namespace"),
            Kind::bytes().or_undefined(),
            Some("namespace"),
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::InsertIfEmpty(owned_value_path!("verb"))),
            &owned_value_path!("verb"),
            Kind::bytes(),
            Some("verb"),
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::InsertIfEmpty(owned_value_path!("event_uid"))),
            &owned_value_path!("event_uid"),
            Kind::bytes(),
            Some("event_uid"),
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::InsertIfEmpty(owned_value_path!("reason"))),
            &owned_value_path!("reason"),
            Kind::bytes().or_undefined(),
            Some("reason"),
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::InsertIfEmpty(owned_value_path!("type"))),
            &owned_value_path!("type"),
            Kind::bytes().or_undefined(),
            Some("event_type"),
        )
}

#[cfg(test)]
mod tests {
    use vector_lib::schema::Requirement;

    use super::*;

    #[test]
    fn schema_registers_message_and_timestamp_meanings() {
        for log_namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
            let definition = schema_definition(log_namespace);

            assert_eq!(
                definition.meaning_path(meaning::MESSAGE),
                log_schema().message_key_target_path(),
                "{log_namespace:?}"
            );
            assert_eq!(
                definition.meaning_path(meaning::TIMESTAMP),
                log_schema().timestamp_key_target_path(),
                "{log_namespace:?}"
            );
        }
    }

    #[test]
    fn schema_validates_against_typed_message_sinks() {
        let definition = schema_definition(LogNamespace::Vector);
        let requirement = Requirement::empty()
            .optional_meaning(meaning::MESSAGE, Kind::bytes())
            .optional_meaning(meaning::TIMESTAMP, Kind::timestamp());

        assert_eq!(requirement.validate(&definition, true), Ok(()));

        let required_bytes = Requirement::empty().required_meaning(meaning::MESSAGE, Kind::bytes());
        assert_eq!(required_bytes.validate(&definition, true), Ok(()));
    }

    #[test]
    fn schema_registers_metadata_target_paths_with_prefix() {
        let message_path = OwnedTargetPath::metadata(owned_value_path!("note"));
        let timestamp_path = OwnedTargetPath::metadata(owned_value_path!("occurred_at"));
        let definition = schema_definition_for_paths(
            LogNamespace::Vector,
            Some(&message_path),
            Some(&timestamp_path),
        );

        assert_eq!(
            definition.meaning_path(meaning::MESSAGE),
            Some(&message_path)
        );
        assert_eq!(
            definition.meaning_path(meaning::TIMESTAMP),
            Some(&timestamp_path)
        );

        let requirement = Requirement::empty()
            .required_meaning(meaning::MESSAGE, Kind::bytes())
            .required_meaning(meaning::TIMESTAMP, Kind::timestamp());
        assert_eq!(requirement.validate(&definition, true), Ok(()));
    }

    #[test]
    fn rejects_root_and_index_first_log_schema_paths_without_panicking() {
        let invalid_paths = [
            OwnedTargetPath::event_root(),
            OwnedTargetPath::metadata_root(),
            OwnedTargetPath::event(owned_value_path!(0)),
            OwnedTargetPath::metadata(owned_value_path!(0)),
        ];

        for invalid in &invalid_paths {
            assert!(validate_log_schema_paths(Some(invalid), None).is_err());
            assert!(validate_log_schema_paths(None, Some(invalid)).is_err());

            // outputs() runs during config validation even after validate_structure() reports
            // errors, so schema construction must not panic on invalid paths.
            for log_namespace in [LogNamespace::Legacy, LogNamespace::Vector] {
                let _ = schema_definition_for_paths(log_namespace, Some(invalid), None);
                let _ = schema_definition_for_paths(log_namespace, None, Some(invalid));
            }
        }

        let valid_paths = [
            OwnedTargetPath::event(owned_value_path!("message")),
            OwnedTargetPath::metadata(owned_value_path!("note")),
            OwnedTargetPath::metadata(owned_value_path!("nested", 0)),
        ];
        for valid in &valid_paths {
            assert_eq!(validate_log_schema_paths(Some(valid), Some(valid)), Ok(()));
        }
    }

    #[test]
    fn rejects_log_schema_paths_overlapping_reserved_fields() {
        let conflicting = [
            OwnedTargetPath::event(owned_value_path!("event")),
            OwnedTargetPath::event(owned_value_path!("event", "original")),
            OwnedTargetPath::event(owned_value_path!("old_event", "note")),
            OwnedTargetPath::event(owned_value_path!("reporting_controller")),
            OwnedTargetPath::event(owned_value_path!("reporting_instance")),
            OwnedTargetPath::metadata(owned_value_path!("vector", "source_type")),
            OwnedTargetPath::metadata(owned_value_path!("kubernetes_events", "verb")),
        ];

        for path in &conflicting {
            assert!(
                validate_log_schema_paths(Some(path), None).is_err(),
                "{path} should be rejected for message_key"
            );
            assert!(
                validate_log_schema_paths(None, Some(path)).is_err(),
                "{path} should be rejected for timestamp_key"
            );
        }

        // Metadata paths named `event` do not collide with the `.event` payload field.
        let metadata_event = OwnedTargetPath::metadata(owned_value_path!("event", "original"));
        assert_eq!(
            validate_log_schema_paths(Some(&metadata_event), None),
            Ok(())
        );
    }
}
