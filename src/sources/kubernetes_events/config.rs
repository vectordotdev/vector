use std::{num::NonZeroUsize, path::PathBuf};

use vector_lib::{
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    lookup::owned_value_path,
    schema::{Definition, meaning},
};
use vrl::value::{Kind, kind::Collection};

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
    ///
    /// Set to `0` to disable the age filter. Without leader election, every start or reload lists
    /// the retained events again and re-emits every event younger than this age, because there is
    /// no checkpoint and the deduplication cache starts empty.
    #[serde(default = "default_max_event_age_seconds")]
    #[configurable(metadata(docs::type_unit = "seconds", docs::human_name = "Maximum Event Age"))]
    pub(super) max_event_age_seconds: u64,

    /// Keep `metadata.managedFields` in emitted events.
    ///
    /// Kubernetes uses this field to record which client manages which fields of the Event for
    /// server-side apply. It is rarely useful for analyzing events and makes each payload larger,
    /// so it is removed by default, including from `old_event` and the deduplication cache.
    #[serde(default)]
    pub(super) include_managed_fields: bool,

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
    /// The elected leader saves the last handled Kubernetes `resourceVersion` for each watch stream
    /// as an annotation on the Lease object so that another replica taking over can resume watch
    /// progress from that checkpoint. Failover is best-effort: events can age out under
    /// `max_event_age_seconds`, buffered logs may be lost if a leader stops before delivery, and
    /// duplicates can occur during failover or after watch history expires. Downstream consumers
    /// can suppress duplicates using the event's `event_uid` and `resourceVersion`. If the
    /// checkpoint data would exceed Kubernetes' total annotation size limit, Vector keeps renewing
    /// the Lease without a checkpoint and the next leader starts with a fresh list.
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

    /// Identity of this replica for leader election.
    ///
    /// When leader election is enabled and this option is omitted or empty, Vector reads the
    /// `VECTOR_SELF_POD_NAME` environment variable and falls back to `HOSTNAME` when it is unset
    /// or empty.
    ///
    /// The resolved value must be unique per replica; if two replicas share an identity, both
    /// treat the Lease as self-held and stream events simultaneously. Set an explicit value when
    /// multiple Vector processes run on the same host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[configurable(metadata(docs::examples = "vector-0"))]
    pub(super) identity: Option<String>,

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
            identity: None,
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
            include_managed_fields: false,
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
    let definition = match log_namespace {
        LogNamespace::Vector => {
            Definition::new_with_default_metadata(Kind::object(Collection::any()), [log_namespace])
        }
        LogNamespace::Legacy => Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [log_namespace],
        )
        .with_event_field(
            &owned_value_path!("event"),
            Kind::object(Collection::any()),
            None,
        ),
    };

    definition
        .with_standard_vector_source_metadata()
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            log_schema()
                .message_key()
                .cloned()
                .map(LegacyKey::Overwrite),
            &owned_value_path!("message"),
            Kind::bytes(),
            Some(meaning::MESSAGE),
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            log_schema()
                .timestamp_key()
                .cloned()
                .map(LegacyKey::Overwrite),
            &owned_value_path!("timestamp"),
            Kind::timestamp(),
            Some(meaning::TIMESTAMP),
        )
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
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::Overwrite(owned_value_path!(
                "reporting_controller"
            ))),
            &owned_value_path!("reporting_controller"),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::Overwrite(owned_value_path!(
                "reporting_instance"
            ))),
            &owned_value_path!("reporting_instance"),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_source_metadata(
            KubernetesEventsConfig::NAME,
            Some(LegacyKey::Overwrite(owned_value_path!("old_event"))),
            &owned_value_path!("old_event"),
            Kind::object(Collection::any()).or_undefined(),
            None,
        )
}

#[cfg(test)]
mod tests {
    use vector_lib::{
        configurable::component::GenerateConfig, lookup::OwnedTargetPath, schema::Requirement,
    };

    use super::*;

    #[test]
    fn generate_config_omits_leader_election_identity() {
        let generated = KubernetesEventsConfig::generate_config();
        let leader_election = generated
            .get("leader_election")
            .and_then(serde_json::Value::as_object)
            .expect("leader_election object should be present");

        assert!(
            !leader_election.contains_key("identity"),
            "generated config must not emit an identity placeholder: {leader_election:?}"
        );
    }

    #[test]
    fn schema_registers_message_and_timestamp_meanings() {
        let legacy = schema_definition(LogNamespace::Legacy);
        assert_eq!(
            legacy.meaning_path(meaning::MESSAGE),
            log_schema().message_key_target_path()
        );
        assert_eq!(
            legacy.meaning_path(meaning::TIMESTAMP),
            log_schema().timestamp_key_target_path()
        );

        let vector = schema_definition(LogNamespace::Vector);
        assert_eq!(
            vector.meaning_path(meaning::MESSAGE),
            Some(&OwnedTargetPath::metadata(owned_value_path!(
                KubernetesEventsConfig::NAME,
                "message"
            )))
        );
        assert_eq!(
            vector.meaning_path(meaning::TIMESTAMP),
            Some(&OwnedTargetPath::metadata(owned_value_path!(
                KubernetesEventsConfig::NAME,
                "timestamp"
            )))
        );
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
    fn legacy_schema_declares_event_object_and_narrows_metadata_fields() {
        let legacy = schema_definition(LogNamespace::Legacy);

        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("event"))),
            Kind::object(Collection::any())
        );
        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("verb"))),
            Kind::bytes()
        );
        assert_eq!(
            legacy.kind_at(&OwnedTargetPath::event(owned_value_path!("event_uid"))),
            Kind::bytes()
        );
        assert_eq!(
            legacy.meaning_path("verb"),
            Some(&OwnedTargetPath::event(owned_value_path!("verb")))
        );
        assert_eq!(
            legacy.meaning_path("event_uid"),
            Some(&OwnedTargetPath::event(owned_value_path!("event_uid")))
        );
    }
}
