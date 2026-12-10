//! Lease-based leader election and resource-version checkpoint persistence.
//!
//! Replicas coordinate through a `coordination.k8s.io/v1` Lease. The active leader additionally
//! records the last safely handled Kubernetes `resourceVersion` for each watch stream as an
//! annotation on the Lease. A replica taking over can therefore resume each watch from API-server
//! progress rather than guessing from event timestamps.

use std::{
    collections::BTreeMap,
    env, fs,
    future::{Future, poll_fn},
    pin::Pin,
    sync::Mutex,
    time::Duration,
};

use chrono::{DateTime, Utc};
use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta};
use k8s_openapi::jiff::Timestamp as KubeTimestamp;
use kube::{Api, Client, Error as KubeError, api::PostParams};
use serde::{Deserialize, Serialize};
use tokio::select;
use tokio::time::{Instant, Sleep, sleep, sleep_until, timeout};
use vector_lib::internal_event::emit;

use super::config::{
    self, DEFAULT_IDENTITY_ENV_VAR, FALLBACK_IDENTITY_ENV_VAR,
    KubernetesEventsLeaderElectionConfig, default_identity_env_template,
};
#[cfg(test)]
use super::kube_timestamp_to_chrono;
use crate::{
    internal_events::{
        KubernetesEventsCheckpointSkipped, KubernetesEventsLeaderElectionError,
        KubernetesEventsLeaderElectionTimeoutError,
    },
    shutdown::ShutdownSignal,
};

const CHECKPOINTS_ANNOTATION: &str = "kubernetes-events.vector.dev/resource-version-checkpoints";
const CHECKPOINTS_VERSION: u8 = 1;
// Kubernetes validates the combined byte length of all annotation keys and values against this
// limit. Keeping the calculation local avoids turning an oversized checkpoint into renewal loss.
const KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES: usize = 256 * 1024;

/// Resource versions that have been safely handled, keyed by logical watch stream.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct ResourceVersionCheckpoints {
    version: u8,
    configuration_hash: String,
    streams: BTreeMap<String, String>,
}

impl ResourceVersionCheckpoints {
    pub(super) const fn new(configuration_hash: String) -> Self {
        Self {
            version: CHECKPOINTS_VERSION,
            configuration_hash,
            streams: BTreeMap::new(),
        }
    }

    /// Resumes from the checkpoints loaded from the Lease, or starts fresh if they are missing,
    /// unreadable, written in an incompatible format version, or for a different configuration.
    fn resume(load: CheckpointLoad, configuration_hash: &str) -> (Self, CheckpointResume) {
        let status = match &load {
            CheckpointLoad::Missing => CheckpointResume::Missing,
            CheckpointLoad::InvalidJson => CheckpointResume::Invalid,
            CheckpointLoad::VersionMismatch => CheckpointResume::VersionMismatch,
            CheckpointLoad::Loaded(checkpoints)
                if checkpoints.configuration_hash != configuration_hash =>
            {
                CheckpointResume::ConfigurationChanged
            }
            CheckpointLoad::Loaded(_) => CheckpointResume::Resumed,
        };

        let checkpoints = match load {
            CheckpointLoad::Loaded(checkpoints) if status == CheckpointResume::Resumed => {
                checkpoints
            }
            _ => Self::new(configuration_hash.to_string()),
        };
        (checkpoints, status)
    }

    pub(super) fn get(&self, stream: &str) -> Option<&str> {
        self.streams.get(stream).map(String::as_str)
    }

    pub(super) fn set(&mut self, stream: String, resource_version: String) {
        if !resource_version.is_empty() {
            self.streams.insert(stream, resource_version);
        }
    }

    pub(super) fn len(&self) -> usize {
        self.streams.len()
    }
}

/// Result of reading the checkpoint annotation from a Lease.
#[derive(Debug, PartialEq, Eq)]
enum CheckpointLoad {
    Missing,
    InvalidJson,
    VersionMismatch,
    Loaded(ResourceVersionCheckpoints),
}

/// How a new leader treated the checkpoints found on the Lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckpointResume {
    /// Checkpoints were found and are used to resume the watches.
    Resumed,
    /// The Lease had no checkpoints (for example, it was just created).
    Missing,
    /// The checkpoint annotation could not be parsed.
    Invalid,
    /// The checkpoints were written in an incompatible checkpoint format version.
    VersionMismatch,
    /// The checkpoints were written for a different source configuration.
    ConfigurationChanged,
}

impl CheckpointResume {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Resumed => "resumed",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::VersionMismatch => "version_mismatch",
            Self::ConfigurationChanged => "configuration_changed",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct LeaderElectionSettings {
    pub(super) lease_name: String,
    pub(super) lease_namespace: String,
    pub(super) identity: String,
    pub(super) lease_duration: Duration,
    pub(super) renew_deadline: Duration,
    pub(super) retry_period: Duration,
}

impl LeaderElectionSettings {
    pub(super) fn from_config(
        config: &KubernetesEventsLeaderElectionConfig,
    ) -> crate::Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }

        if config.lease_duration_seconds == 0 {
            return Err("leader_election.lease_duration_seconds must be greater than 0".into());
        }
        if config.lease_duration_seconds > i32::MAX as u64 {
            return Err(format!(
                "leader_election.lease_duration_seconds must not exceed {}",
                i32::MAX
            )
            .into());
        }
        if config.renew_deadline_seconds == 0 {
            return Err("leader_election.renew_deadline_seconds must be greater than 0".into());
        }
        if config.retry_period_seconds == 0 {
            return Err("leader_election.retry_period_seconds must be greater than 0".into());
        }
        let lease_name = config
            .lease_name
            .as_deref()
            .and_then(non_empty_trimmed)
            .ok_or("leader_election.lease_name must be set when leader election is enabled")?;
        if config.renew_deadline_seconds >= config.lease_duration_seconds {
            return Err(
                "leader_election.renew_deadline_seconds must be less than lease_duration_seconds"
                    .into(),
            );
        }
        if config.retry_period_seconds >= config.renew_deadline_seconds {
            return Err(
                "leader_election.retry_period_seconds must be less than renew_deadline_seconds"
                    .into(),
            );
        }

        Ok(Some(Self {
            lease_name,
            lease_namespace: resolve_lease_namespace(config.lease_namespace.as_deref()),
            identity: resolve_identity(&config.identity)?,
            lease_duration: Duration::from_secs(config.lease_duration_seconds),
            renew_deadline: Duration::from_secs(config.renew_deadline_seconds),
            retry_period: Duration::from_secs(config.retry_period_seconds),
        }))
    }
}

pub(super) struct LeaseCoordinator {
    api: Api<Lease>,
    pub(super) settings: LeaderElectionSettings,
    observed_lease: Mutex<Option<ObservedLease>>,
}

struct ObservedLease {
    spec: LeaseSpec,
    observed_at: Instant,
}

impl LeaseCoordinator {
    pub(super) fn new(client: Client, settings: LeaderElectionSettings) -> Self {
        let api = Api::namespaced(client, &settings.lease_namespace);
        Self {
            api,
            settings,
            observed_lease: Mutex::new(None),
        }
    }

    pub(super) async fn wait_for_leadership(
        &self,
        shutdown: &mut ShutdownSignal,
        checkpoint_configuration_hash: &str,
    ) -> Option<AcquiredLeadership> {
        loop {
            // The Lease is written with the time the attempt started, so that is when the lease
            // term begins. Bounding the request by the renew deadline keeps a stalled API call
            // from returning a lease that has already expired, and selecting on shutdown keeps
            // it from blocking shutdown.
            let started = Instant::now();
            let attempt = timeout(
                self.settings.renew_deadline,
                self.try_acquire_or_renew(None),
            );
            let result = select! {
                _ = &mut *shutdown => return None,
                result = attempt => result,
            };

            match result {
                Ok(Ok(LeaseUpdate::Held { prior_checkpoints })) => {
                    let (checkpoints, checkpoint_resume) = ResourceVersionCheckpoints::resume(
                        prior_checkpoints,
                        checkpoint_configuration_hash,
                    );
                    return Some(AcquiredLeadership {
                        checkpoints,
                        checkpoint_resume,
                        acquired_at: started,
                    });
                }
                Ok(Ok(LeaseUpdate::HeldByOther)) => {}
                Ok(Err(error)) => emit(KubernetesEventsLeaderElectionError {
                    error,
                    error_code: LeaseErrorCode::AcquireFailed,
                }),
                Err(_) => emit(KubernetesEventsLeaderElectionTimeoutError {
                    error_code: LeaseErrorCode::AcquireTimedOut,
                }),
            }

            select! {
                _ = &mut *shutdown => return None,
                () = sleep(self.settings.retry_period) => {}
            }
        }
    }

    async fn try_acquire_or_renew(
        &self,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> Result<LeaseUpdate, KubeError> {
        let now = Utc::now();
        match self.api.get(&self.settings.lease_name).await {
            Ok(lease) => self.update_existing_lease(lease, now, checkpoints).await,
            Err(KubeError::Api(status)) if status.is_not_found() => {
                match self.create_lease(now, checkpoints).await {
                    Ok(_) => Ok(LeaseUpdate::Held {
                        prior_checkpoints: CheckpointLoad::Missing,
                    }),
                    Err(KubeError::Api(status))
                        if status.is_already_exists() || status.is_conflict() =>
                    {
                        Ok(LeaseUpdate::HeldByOther)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn create_lease(
        &self,
        now: DateTime<Utc>,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> Result<Lease, KubeError> {
        let mut metadata = ObjectMeta {
            name: Some(self.settings.lease_name.clone()),
            namespace: Some(self.settings.lease_namespace.clone()),
            ..ObjectMeta::default()
        };
        if let Some(checkpoints) = checkpoints {
            set_checkpoint_annotation(&mut metadata, checkpoints);
        }

        let lease = Lease {
            metadata,
            spec: Some(LeaseSpec {
                acquire_time: Some(kube_micro_time(now)),
                holder_identity: Some(self.settings.identity.clone()),
                lease_duration_seconds: Some(duration_as_i32(self.settings.lease_duration)),
                lease_transitions: Some(0),
                renew_time: Some(kube_micro_time(now)),
                strategy: None,
                preferred_holder: None,
            }),
        };

        let created = self.api.create(&PostParams::default(), &lease).await?;
        self.observe_lease(&created);
        Ok(created)
    }

    async fn update_existing_lease(
        &self,
        lease: Lease,
        now: DateTime<Utc>,
        checkpoints: Option<&ResourceVersionCheckpoints>,
    ) -> Result<LeaseUpdate, KubeError> {
        let prior_checkpoints = lease_checkpoints(&lease);
        let locally_expired = lease
            .spec
            .as_ref()
            .is_some_and(|spec| self.observed_lease_is_expired(spec));
        let Some(updated) =
            prepare_lease_update(lease, &self.settings, now, locally_expired, checkpoints)
        else {
            return Ok(LeaseUpdate::HeldByOther);
        };

        let replaced = match self
            .api
            .replace(&self.settings.lease_name, &PostParams::default(), &updated)
            .await
        {
            Ok(replaced) => replaced,
            // Standbys racing for the same expired Lease all read the same resourceVersion, so
            // all but one of their writes lose the compare-and-swap. While acquiring, that is
            // ordinary contention rather than a failure: the next tick retries. A renewal is the
            // leader's own lease, so a conflict there is a real error that must stay retryable.
            Err(KubeError::Api(status)) if status.is_conflict() && checkpoints.is_none() => {
                return Ok(LeaseUpdate::HeldByOther);
            }
            Err(error) => return Err(error),
        };
        self.observe_lease(&replaced);
        Ok(LeaseUpdate::Held { prior_checkpoints })
    }

    fn observed_lease_is_expired(&self, spec: &LeaseSpec) -> bool {
        let mut observed = self
            .observed_lease
            .lock()
            .expect("lease observation mutex should not be poisoned");
        locally_observed_lease_is_expired(
            &mut observed,
            spec,
            Instant::now(),
            self.settings.lease_duration,
        )
    }

    fn observe_lease(&self, lease: &Lease) {
        if let Some(spec) = lease.spec.clone() {
            *self
                .observed_lease
                .lock()
                .expect("lease observation mutex should not be poisoned") = Some(ObservedLease {
                spec,
                observed_at: Instant::now(),
            });
        }
    }

    /// Releases the Lease during graceful shutdown, mirroring client-go's `ReleaseOnCancel`.
    ///
    /// The outgoing leader writes its final checkpoints and clears the holder so that another
    /// replica can take over immediately instead of waiting for `lease_duration` to expire.
    /// The write is only attempted while the local fence still holds: past `fence_deadline`
    /// another replica may already be leading, and a late release could clear its hold.
    pub(super) async fn release(
        &self,
        checkpoints: &ResourceVersionCheckpoints,
        fence_deadline: Instant,
    ) {
        let remaining = fence_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            debug!(
                message =
                    "Skipping Kubernetes events Lease release after the leadership fence expired.",
                lease_namespace = self.settings.lease_namespace.as_str(),
                lease_name = self.settings.lease_name.as_str(),
            );
            return;
        }

        // A failed release is not data loss: the Lease simply expires as it would without this
        // write, and the next leader replays events since the last renewal. Never let it delay
        // shutdown past the point where another replica may lead.
        let budget = remaining.min(self.settings.renew_deadline);
        match timeout(budget, self.write_release(checkpoints)).await {
            Ok(Ok(ReleaseOutcome::Released)) => {
                debug!(
                    message = "Released the Kubernetes events Lease.",
                    lease_namespace = self.settings.lease_namespace.as_str(),
                    lease_name = self.settings.lease_name.as_str(),
                    checkpoint_streams = checkpoints.len(),
                );
            }
            Ok(Ok(ReleaseOutcome::NotHolder)) => {
                debug!(
                    message =
                        "Another replica holds the Kubernetes events Lease; not releasing it.",
                    lease_namespace = self.settings.lease_namespace.as_str(),
                    lease_name = self.settings.lease_name.as_str(),
                );
            }
            Ok(Err(error)) => {
                warn!(
                    message = "Failed to release the Kubernetes events Lease.",
                    %error,
                    lease_namespace = self.settings.lease_namespace.as_str(),
                    lease_name = self.settings.lease_name.as_str(),
                );
            }
            Err(_) => {
                warn!(
                    message = "Timed out releasing the Kubernetes events Lease.",
                    lease_namespace = self.settings.lease_namespace.as_str(),
                    lease_name = self.settings.lease_name.as_str(),
                );
            }
        }
    }

    /// Clears the holder on a Lease this replica still holds, recording the final checkpoints in
    /// the same compare-and-swap write. Returns without writing when another replica holds it.
    async fn write_release(
        &self,
        checkpoints: &ResourceVersionCheckpoints,
    ) -> Result<ReleaseOutcome, KubeError> {
        let mut lease = self.api.get(&self.settings.lease_name).await?;
        let held_by_self = lease
            .spec
            .as_ref()
            .and_then(|spec| spec.holder_identity.as_deref())
            .is_some_and(|holder| holder == self.settings.identity);
        if !held_by_self {
            return Ok(ReleaseOutcome::NotHolder);
        }

        let mut spec = lease.spec.take().unwrap_or_default();
        // Like client-go's `ReleaseOnCancel`, an empty holder with a one-second duration makes the
        // Lease immediately available while `acquireTime` and `leaseTransitions` keep their history.
        spec.holder_identity = Some(String::new());
        spec.lease_duration_seconds = Some(1);
        spec.renew_time = Some(kube_micro_time(Utc::now()));
        lease.spec = Some(spec);
        set_checkpoint_annotation(&mut lease.metadata, checkpoints);

        self.api
            .replace(&self.settings.lease_name, &PostParams::default(), &lease)
            .await?;
        Ok(ReleaseOutcome::Released)
    }
}

/// Whether a graceful shutdown wrote the Lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseOutcome {
    Released,
    NotHolder,
}

/// Bounded `error_code` tags for Lease request failures.
#[derive(Clone, Copy, Debug, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum LeaseErrorCode {
    AcquireFailed,
    AcquireTimedOut,
    RenewFailed,
    RenewTimedOut,
}

#[derive(Debug, PartialEq, Eq)]
enum LeaseUpdate {
    Held { prior_checkpoints: CheckpointLoad },
    HeldByOther,
}

/// The state observed on the Lease at the moment leadership was acquired.
pub(super) struct AcquiredLeadership {
    pub(super) checkpoints: ResourceVersionCheckpoints,
    pub(super) checkpoint_resume: CheckpointResume,
    /// When the successful acquisition attempt started; the renew deadline counts from here.
    pub(super) acquired_at: Instant,
}

pub(super) enum LeadershipEnd {
    Shutdown,
    Lost(&'static str),
    RestartWatch,
}

type RenewalFuture<'a> =
    Pin<Box<dyn Future<Output = (Instant, Result<LeaseUpdate, KubeError>)> + Send + 'a>>;

/// Drives periodic Lease renewals concurrently with event processing and sends while enforcing
/// the absolute `last_renewal + renew_deadline` fence.
pub(super) struct LeadershipRenewer<'a> {
    coordinator: &'a LeaseCoordinator,
    last_renewal: Instant,
    deadline: Pin<Box<Sleep>>,
    retry_sleep: Pin<Box<Sleep>>,
    in_flight: Option<RenewalFuture<'a>>,
}

impl<'a> LeadershipRenewer<'a> {
    pub(super) fn new(coordinator: &'a LeaseCoordinator, acquired_at: Instant) -> Self {
        Self {
            coordinator,
            last_renewal: acquired_at,
            deadline: Box::pin(sleep_until(
                acquired_at + coordinator.settings.renew_deadline,
            )),
            retry_sleep: Box::pin(sleep_until(acquired_at + coordinator.settings.retry_period)),
            in_flight: None,
        }
    }

    /// The instant after which this replica must stop acting as leader.
    pub(super) fn deadline_at(&self) -> Instant {
        self.last_renewal + self.coordinator.settings.renew_deadline
    }

    fn expire(&mut self) -> LeadershipEnd {
        if self.in_flight.take().is_some() {
            emit(KubernetesEventsLeaderElectionTimeoutError {
                error_code: LeaseErrorCode::RenewTimedOut,
            });
        }
        LeadershipEnd::Lost("renew_deadline_exceeded")
    }

    /// Cancellation-safe step for `select!` alongside shutdown, watch streams, and sends.
    pub(super) async fn step(
        &mut self,
        checkpoints: &ResourceVersionCheckpoints,
    ) -> Option<LeadershipEnd> {
        if Instant::now() >= self.deadline_at() {
            return Some(self.expire());
        }

        select! {
            biased;

            () = self.deadline.as_mut() => Some(self.expire()),
            outcome = poll_fn(|cx| {
                self.in_flight.as_mut().expect("guarded").as_mut().poll(cx)
            }), if self.in_flight.is_some() => {
                self.in_flight = None;
                self.handle_outcome(outcome)
            }
            () = self.retry_sleep.as_mut(), if self.in_flight.is_none() => {
                let started = Instant::now();
                let coordinator = self.coordinator;
                let snapshot = checkpoints.clone();
                self.in_flight = Some(Box::pin(async move {
                    (started, coordinator.try_acquire_or_renew(Some(&snapshot)).await)
                }));
                None
            }
        }
    }

    fn handle_outcome(
        &mut self,
        (started, result): (Instant, Result<LeaseUpdate, KubeError>),
    ) -> Option<LeadershipEnd> {
        let now = Instant::now();
        let retry_period = self.coordinator.settings.retry_period;
        match result {
            Ok(LeaseUpdate::Held { .. }) => {
                self.last_renewal = started;
                let new_deadline = self.deadline_at();
                if now >= new_deadline {
                    return Some(LeadershipEnd::Lost("renew_deadline_exceeded"));
                }
                self.deadline.as_mut().reset(new_deadline);
                let remaining = new_deadline.saturating_duration_since(now);
                let delay = retry_period
                    .min(remaining / 2)
                    .max(Duration::from_millis(1));
                self.retry_sleep
                    .as_mut()
                    .reset((now + delay).min(new_deadline));
                None
            }
            Ok(LeaseUpdate::HeldByOther) => {
                Some(LeadershipEnd::Lost("lease_taken_by_another_holder"))
            }
            Err(error) => {
                emit(KubernetesEventsLeaderElectionError {
                    error,
                    error_code: LeaseErrorCode::RenewFailed,
                });
                if now >= self.deadline_at() {
                    Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
                } else {
                    self.retry_sleep.as_mut().reset(now + retry_period);
                    None
                }
            }
        }
    }
}

fn resolve_identity(configured: &str) -> crate::Result<String> {
    resolve_identity_from(configured, |name| env::var(name).ok()).map_err(Into::into)
}

fn resolve_identity_from(
    configured: &str,
    mut get_env: impl FnMut(&str) -> Option<String>,
) -> Result<String, String> {
    if let Some(identity) = non_empty_trimmed(configured)
        && identity != default_identity_env_template()
    {
        return Ok(identity);
    }

    if let Some(identity) = get_env(DEFAULT_IDENTITY_ENV_VAR).and_then(non_empty_trimmed) {
        return Ok(identity);
    }

    if let Some(identity) = get_env(FALLBACK_IDENTITY_ENV_VAR).and_then(non_empty_trimmed) {
        return Ok(identity);
    }

    Err(format!(
        "leader election is enabled but neither {DEFAULT_IDENTITY_ENV_VAR} nor {FALLBACK_IDENTITY_ENV_VAR} is set"
    ))
}

fn resolve_lease_namespace(configured: Option<&str>) -> String {
    resolve_lease_namespace_from(
        configured,
        |name| env::var(name).ok(),
        || fs::read_to_string(config::SERVICE_ACCOUNT_NAMESPACE_PATH).ok(),
    )
}

fn resolve_lease_namespace_from(
    configured: Option<&str>,
    mut get_env: impl FnMut(&str) -> Option<String>,
    read_service_account_namespace: impl FnOnce() -> Option<String>,
) -> String {
    configured
        .and_then(non_empty_trimmed)
        .or_else(|| get_env(config::POD_NAMESPACE_ENV_VAR).and_then(non_empty_trimmed))
        .or_else(|| read_service_account_namespace().and_then(non_empty_trimmed))
        .unwrap_or_else(|| "default".to_string())
}

fn non_empty_trimmed(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn prepare_lease_update(
    mut lease: Lease,
    settings: &LeaderElectionSettings,
    now: DateTime<Utc>,
    locally_expired: bool,
    checkpoints: Option<&ResourceVersionCheckpoints>,
) -> Option<Lease> {
    let spec = lease.spec.get_or_insert_with(LeaseSpec::default);
    let held_by_self = spec
        .holder_identity
        .as_deref()
        .is_some_and(|holder| holder == settings.identity);

    let held_by_other = spec
        .holder_identity
        .as_deref()
        .is_some_and(|holder| !holder.is_empty() && holder != settings.identity);

    if held_by_other && !locally_expired {
        return None;
    }

    if !held_by_self {
        spec.acquire_time = Some(kube_micro_time(now));
        spec.lease_transitions = Some(spec.lease_transitions.unwrap_or(0) + 1);
    }

    spec.holder_identity = Some(settings.identity.clone());
    spec.lease_duration_seconds = Some(duration_as_i32(settings.lease_duration));
    spec.renew_time = Some(kube_micro_time(now));

    if let Some(checkpoints) = checkpoints {
        set_checkpoint_annotation(&mut lease.metadata, checkpoints);
    }

    Some(lease)
}

/// The leading fields of the checkpoint annotation, read before parsing the full payload.
#[derive(Deserialize)]
struct CheckpointHeader {
    version: u8,
}

fn lease_checkpoints(lease: &Lease) -> CheckpointLoad {
    let Some(raw) = lease
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(CHECKPOINTS_ANNOTATION))
    else {
        return CheckpointLoad::Missing;
    };

    let Ok(header) = serde_json::from_str::<CheckpointHeader>(raw) else {
        return CheckpointLoad::InvalidJson;
    };
    if header.version != CHECKPOINTS_VERSION {
        return CheckpointLoad::VersionMismatch;
    }

    serde_json::from_str(raw).map_or(CheckpointLoad::InvalidJson, CheckpointLoad::Loaded)
}

fn serialize_checkpoints(checkpoints: &ResourceVersionCheckpoints) -> String {
    serde_json::to_string(checkpoints)
        .expect("resource-version checkpoints contain only serializable values")
}

fn set_checkpoint_annotation(metadata: &mut ObjectMeta, checkpoints: &ResourceVersionCheckpoints) {
    let serialized = serialize_checkpoints(checkpoints);
    let other_annotations_size = metadata
        .annotations
        .as_ref()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.as_str() != CHECKPOINTS_ANNOTATION)
        .map(|(key, value)| key.len() + value.len())
        .sum::<usize>();
    let size = other_annotations_size + CHECKPOINTS_ANNOTATION.len() + serialized.len();

    let annotations = metadata.annotations.get_or_insert_with(Default::default);
    if size <= KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES {
        annotations.insert(CHECKPOINTS_ANNOTATION.to_string(), serialized);
    } else {
        annotations.remove(CHECKPOINTS_ANNOTATION);
        emit(KubernetesEventsCheckpointSkipped {
            size,
            limit: KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES,
        });
    }

    if annotations.is_empty() {
        metadata.annotations = None;
    }
}

fn locally_observed_lease_is_expired(
    observed: &mut Option<ObservedLease>,
    spec: &LeaseSpec,
    now: Instant,
    fallback_duration: Duration,
) -> bool {
    if observed
        .as_ref()
        .is_none_or(|observed| observed.spec != *spec)
    {
        *observed = Some(ObservedLease {
            spec: spec.clone(),
            observed_at: now,
        });
    }

    let lease_duration = spec
        .lease_duration_seconds
        .and_then(|duration| u64::try_from(duration).ok())
        .filter(|duration| *duration > 0)
        .map_or(fallback_duration, Duration::from_secs);

    observed.as_ref().is_some_and(|observed| {
        now.saturating_duration_since(observed.observed_at) >= lease_duration
    })
}

fn duration_as_i32(duration: Duration) -> i32 {
    i32::try_from(duration.as_secs())
        .expect("leader election durations are bounded by i32::MAX in from_config")
}

fn kube_micro_time(timestamp: DateTime<Utc>) -> MicroTime {
    MicroTime(
        KubeTimestamp::from_microsecond(timestamp.timestamp_micros())
            .expect("timestamp should fit in Kubernetes timestamp range"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone};
    use http::{Request, Response, StatusCode, header::CONTENT_TYPE};
    use kube::client::Body;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::service_fn;

    fn json_response(status: StatusCode, value: impl Into<Vec<u8>>) -> Response<Body> {
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(value.into()))
            .unwrap()
    }

    fn stalled_coordinator() -> LeaseCoordinator {
        let service = service_fn(|_request: Request<Body>| {
            futures::future::pending::<Result<Response<Body>, std::io::Error>>()
        });
        LeaseCoordinator::new(Client::new(service, "default"), leader_settings("vector-0"))
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_renewal_is_bounded_by_renew_deadline() {
        let coordinator = stalled_coordinator();
        let checkpoints = checkpoints("config", &[]);
        let last_renewal_before = Instant::now();
        let mut renewer = LeadershipRenewer::new(&coordinator, last_renewal_before);

        // First step starts the stalled renewal at retry_period; second step hits renew_deadline.
        assert!(renewer.step(&checkpoints).await.is_none());
        let end = renewer.step(&checkpoints).await;

        assert!(matches!(
            end,
            Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
        ));
        assert_eq!(
            renewer.last_renewal, last_renewal_before,
            "a timed out renewal must not extend leadership"
        );
        assert_eq!(
            last_renewal_before.elapsed(),
            coordinator.settings.renew_deadline
        );
    }

    #[tokio::test]
    async fn renewal_after_renew_deadline_is_not_attempted() {
        let coordinator = stalled_coordinator();
        let checkpoints = checkpoints("config", &[]);
        let last_renewal = Instant::now()
            .checked_sub(coordinator.settings.renew_deadline)
            .expect("renew deadline fits before the current instant");
        let mut renewer = LeadershipRenewer::new(&coordinator, last_renewal);

        let end = renewer.step(&checkpoints).await;

        assert!(matches!(
            end,
            Some(LeadershipEnd::Lost("renew_deadline_exceeded"))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_acquisition_is_cancelled_on_shutdown() {
        let coordinator = stalled_coordinator();
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        tokio::spawn(async move {
            sleep(Duration::from_secs(1)).await;
            drop(trigger);
        });

        let started = Instant::now();
        assert!(
            coordinator
                .wait_for_leadership(&mut shutdown, "config")
                .await
                .is_none()
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(1),
            "shutdown must cancel the stalled acquisition request instead of waiting out \
             renew_deadline"
        );
    }

    fn leader_settings(identity: &str) -> LeaderElectionSettings {
        LeaderElectionSettings {
            lease_name: "events".to_string(),
            lease_namespace: "default".to_string(),
            identity: identity.to_string(),
            lease_duration: Duration::from_secs(15),
            renew_deadline: Duration::from_secs(10),
            retry_period: Duration::from_secs(2),
        }
    }

    fn make_lease(
        holder: Option<&str>,
        renew_time: Option<DateTime<Utc>>,
        transitions: Option<i32>,
    ) -> Lease {
        Lease {
            metadata: ObjectMeta {
                name: Some("events".to_string()),
                namespace: Some("default".to_string()),
                resource_version: Some("1".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(LeaseSpec {
                holder_identity: holder.map(ToString::to_string),
                lease_duration_seconds: Some(15),
                renew_time: renew_time.map(kube_micro_time),
                lease_transitions: transitions,
                ..LeaseSpec::default()
            }),
        }
    }

    fn checkpoints(configuration: &str, entries: &[(&str, &str)]) -> ResourceVersionCheckpoints {
        let mut checkpoints = ResourceVersionCheckpoints::new(configuration.to_string());
        for (stream, resource_version) in entries {
            checkpoints.set((*stream).to_string(), (*resource_version).to_string());
        }
        checkpoints
    }

    fn annotate_checkpoints(lease: &mut Lease, checkpoints: &ResourceVersionCheckpoints) {
        lease
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(
                CHECKPOINTS_ANNOTATION.to_string(),
                serialize_checkpoints(checkpoints),
            );
    }

    #[test]
    fn leader_election_requires_an_explicit_lease_name() {
        let config = KubernetesEventsLeaderElectionConfig {
            enabled: true,
            ..KubernetesEventsLeaderElectionConfig::default()
        };

        let error = LeaderElectionSettings::from_config(&config)
            .expect_err("an enabled election must identify its logical source");

        assert_eq!(
            error.to_string(),
            "leader_election.lease_name must be set when leader election is enabled"
        );
    }

    #[test]
    fn leader_election_rejects_retry_period_equal_to_renew_deadline() {
        let config = KubernetesEventsLeaderElectionConfig {
            enabled: true,
            lease_name: Some("events".to_string()),
            renew_deadline_seconds: 10,
            retry_period_seconds: 10,
            ..KubernetesEventsLeaderElectionConfig::default()
        };

        let error = LeaderElectionSettings::from_config(&config)
            .expect_err("the schedule must leave time for a retry before the deadline");

        assert_eq!(
            error.to_string(),
            "leader_election.retry_period_seconds must be less than renew_deadline_seconds"
        );
    }

    #[test]
    fn leader_election_rejects_lease_duration_beyond_kubernetes_range() {
        let config = KubernetesEventsLeaderElectionConfig {
            enabled: true,
            lease_name: Some("events".to_string()),
            lease_duration_seconds: i32::MAX as u64 + 1,
            ..KubernetesEventsLeaderElectionConfig::default()
        };

        let error = LeaderElectionSettings::from_config(&config)
            .expect_err("the Lease API rejects durations beyond i32::MAX");

        assert_eq!(
            error.to_string(),
            format!(
                "leader_election.lease_duration_seconds must not exceed {}",
                i32::MAX
            )
        );
    }

    /// An enabled election refuses every invalid schedule instead of silently running with a
    /// different cadence or an unnamed Lease.
    #[test]
    fn leader_election_rejects_invalid_settings() {
        let valid = KubernetesEventsLeaderElectionConfig {
            enabled: true,
            lease_name: Some("events".to_string()),
            ..KubernetesEventsLeaderElectionConfig::default()
        };
        let cases = [
            (
                "zero lease duration",
                KubernetesEventsLeaderElectionConfig {
                    lease_duration_seconds: 0,
                    ..valid.clone()
                },
                "leader_election.lease_duration_seconds must be greater than 0",
            ),
            (
                "zero renew deadline",
                KubernetesEventsLeaderElectionConfig {
                    renew_deadline_seconds: 0,
                    ..valid.clone()
                },
                "leader_election.renew_deadline_seconds must be greater than 0",
            ),
            (
                "zero retry period",
                KubernetesEventsLeaderElectionConfig {
                    retry_period_seconds: 0,
                    ..valid.clone()
                },
                "leader_election.retry_period_seconds must be greater than 0",
            ),
            (
                "renew deadline covering the whole lease",
                KubernetesEventsLeaderElectionConfig {
                    lease_duration_seconds: 15,
                    renew_deadline_seconds: 15,
                    ..valid.clone()
                },
                "leader_election.renew_deadline_seconds must be less than lease_duration_seconds",
            ),
            (
                "retry period longer than the renew deadline",
                KubernetesEventsLeaderElectionConfig {
                    renew_deadline_seconds: 10,
                    retry_period_seconds: 11,
                    ..valid.clone()
                },
                "leader_election.retry_period_seconds must be less than renew_deadline_seconds",
            ),
            (
                "whitespace only lease name",
                KubernetesEventsLeaderElectionConfig {
                    lease_name: Some("   ".to_string()),
                    ..valid
                },
                "leader_election.lease_name must be set when leader election is enabled",
            ),
        ];

        for (case, config, expected) in cases {
            let error = match LeaderElectionSettings::from_config(&config) {
                Ok(settings) => panic!("leader election must reject {case}, accepted {settings:?}"),
                Err(error) => error,
            };

            assert_eq!(
                error.to_string(),
                expected,
                "wrong rejection reason for {case}"
            );
        }
    }

    #[test]
    fn leader_election_identity_uses_configured_value() {
        let identity =
            resolve_identity_from(" vector-0 ", |_| None).expect("identity should resolve");

        assert_eq!(identity, "vector-0");
    }

    #[test]
    fn leader_election_identity_resolves_env_var_for_blank_or_default_value() {
        let default = default_identity_env_template();
        for configured in ["", "  ", default.as_str()] {
            let identity = resolve_identity_from(configured, |name| match name {
                DEFAULT_IDENTITY_ENV_VAR => Some("vector-0".to_string()),
                FALLBACK_IDENTITY_ENV_VAR => Some("vector-hostname".to_string()),
                _ => None,
            })
            .expect("identity should resolve");

            assert_eq!(identity, "vector-0");
        }
    }

    #[test]
    fn leader_election_identity_falls_back_to_hostname() {
        let identity = resolve_identity_from(&default_identity_env_template(), |name| match name {
            FALLBACK_IDENTITY_ENV_VAR => Some("vector-hostname".to_string()),
            _ => None,
        })
        .expect("identity should resolve");

        assert_eq!(identity, "vector-hostname");
    }

    #[test]
    fn leader_election_identity_errors_when_missing() {
        let error = resolve_identity_from(&default_identity_env_template(), |_| None)
            .expect_err("identity should be required");

        assert!(error.contains(DEFAULT_IDENTITY_ENV_VAR));
        assert!(error.contains(FALLBACK_IDENTITY_ENV_VAR));
    }

    #[test]
    fn leader_election_namespace_prefers_config() {
        let namespace = resolve_lease_namespace_from(
            Some(" configured "),
            |_| Some("env".to_string()),
            || Some("service-account".to_string()),
        );

        assert_eq!(namespace, "configured");
    }

    #[test]
    fn leader_election_namespace_falls_back_to_service_account() {
        let namespace = resolve_lease_namespace_from(
            None,
            |_| None,
            || Some(" service-account \n".to_string()),
        );

        assert_eq!(namespace, "service-account");
    }

    /// The pod namespace environment variable outranks the mounted service account namespace, so
    /// an injected namespace keeps the Lease next to the pods instead of in the default namespace.
    #[test]
    fn leader_election_namespace_prefers_pod_namespace_env_over_service_account() {
        for configured in [None, Some("  ")] {
            let namespace = resolve_lease_namespace_from(
                configured,
                |name| (name == config::POD_NAMESPACE_ENV_VAR).then(|| " env \n".to_string()),
                || Some("service-account".to_string()),
            );

            assert_eq!(
                namespace, "env",
                "{configured:?} must still defer to the pod namespace environment variable"
            );
        }
    }

    #[test]
    fn leader_election_namespace_defaults_when_missing() {
        let namespace = resolve_lease_namespace_from(None, |_| None, || None);

        assert_eq!(namespace, "default");
    }

    #[test]
    fn leader_election_renews_lease_held_by_self() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let lease = make_lease(
            Some("vector-0"),
            Some(now - ChronoDuration::seconds(5)),
            Some(2),
        );
        let prepared = prepare_lease_update(lease, &leader_settings("vector-0"), now, false, None)
            .expect("self-held lease should renew");
        let spec = prepared.spec.expect("lease spec should be set");

        assert_eq!(spec.holder_identity.as_deref(), Some("vector-0"));
        assert_eq!(spec.lease_transitions, Some(2));
        assert_eq!(
            spec.renew_time
                .and_then(|time| kube_timestamp_to_chrono(time.0)),
            Some(now)
        );
    }

    #[test]
    fn leader_election_does_not_take_unexpired_lease_held_by_other() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let lease = make_lease(
            Some("vector-1"),
            Some(now - ChronoDuration::seconds(5)),
            Some(2),
        );

        assert!(
            prepare_lease_update(lease, &leader_settings("vector-0"), now, false, None).is_none()
        );
    }

    #[test]
    fn leader_election_takes_expired_lease_held_by_other() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let lease = make_lease(
            Some("vector-1"),
            Some(now - ChronoDuration::seconds(16)),
            Some(2),
        );
        let prepared = prepare_lease_update(lease, &leader_settings("vector-0"), now, true, None)
            .expect("expired lease should be acquired");
        let spec = prepared.spec.expect("lease spec should be set");

        assert_eq!(spec.holder_identity.as_deref(), Some("vector-0"));
        assert_eq!(spec.lease_transitions, Some(3));
        assert_eq!(
            spec.acquire_time
                .and_then(|time| kube_timestamp_to_chrono(time.0)),
            Some(now)
        );
    }

    #[test]
    fn leader_election_lease_expiry_uses_local_observation_time() {
        let remote_now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let mut spec = make_lease(
            Some("vector-1"),
            Some(remote_now - ChronoDuration::hours(1)),
            Some(2),
        )
        .spec
        .expect("lease spec should be set");
        let mut observed = None;
        let first_observation = Instant::now();
        let lease_duration = Duration::from_secs(15);

        assert!(
            !locally_observed_lease_is_expired(
                &mut observed,
                &spec,
                first_observation,
                lease_duration,
            ),
            "an old remote timestamp must not make a newly observed lease expire"
        );
        assert!(!locally_observed_lease_is_expired(
            &mut observed,
            &spec,
            first_observation
                + lease_duration
                    .checked_sub(Duration::from_millis(1))
                    .unwrap(),
            lease_duration,
        ));
        assert!(locally_observed_lease_is_expired(
            &mut observed,
            &spec,
            first_observation + lease_duration,
            lease_duration,
        ));

        spec.renew_time = Some(kube_micro_time(remote_now + ChronoDuration::hours(1)));
        assert!(
            !locally_observed_lease_is_expired(
                &mut observed,
                &spec,
                first_observation + lease_duration,
                lease_duration,
            ),
            "a changed lease spec must reset the local observation time"
        );
    }

    #[test]
    fn leader_election_takes_lease_without_holder() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let lease = make_lease(None, None, None);
        let prepared = prepare_lease_update(lease, &leader_settings("vector-0"), now, false, None)
            .expect("empty lease should be acquired");
        let spec = prepared.spec.expect("lease spec should be set");

        assert_eq!(spec.holder_identity.as_deref(), Some("vector-0"));
        assert_eq!(spec.lease_transitions, Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_conflict_is_retryable_within_deadline() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let request_count = Arc::clone(&request_count);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let body = if request_number == 0 {
                    serde_json::to_vec(&make_lease(Some("vector-0"), Some(Utc::now()), Some(1)))
                        .unwrap()
                } else {
                    serde_json::to_vec(&serde_json::json!({
                        "apiVersion": "v1",
                        "kind": "Status",
                        "status": "Failure",
                        "message": "the object has been modified",
                        "reason": "Conflict",
                        "code": 409,
                    }))
                    .unwrap()
                };
                let status = if request_number == 0 {
                    StatusCode::OK
                } else {
                    StatusCode::CONFLICT
                };
                async move { Ok::<_, std::io::Error>(json_response(status, body)) }
            })
        };
        let coordinator =
            LeaseCoordinator::new(Client::new(service, "default"), leader_settings("vector-0"));
        let checkpoints = checkpoints("config", &[("all", "123")]);
        let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());

        assert!(renewer.step(&checkpoints).await.is_none());
        let end = renewer.step(&checkpoints).await;
        assert!(
            end.is_none(),
            "a replace conflict must be retried until the renewal deadline"
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
    }

    /// A renewal whose read shows another replica holding the Lease ends leadership with the
    /// dedicated loss reason instead of retrying against a Lease someone else won.
    #[tokio::test(start_paused = true)]
    async fn renewal_reports_loss_when_the_lease_names_another_holder() {
        let lease = make_lease(Some("vector-1"), Some(Utc::now()), Some(2));
        let (coordinator, requests) = recording_coordinator(lease);
        let checkpoints = checkpoints("config", &[("all", "123")]);
        let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());

        // The first step schedules the renewal; the second observes the holder read by its GET.
        assert!(
            renewer.step(&checkpoints).await.is_none(),
            "starting a renewal must not end leadership"
        );
        let end = renewer.step(&checkpoints).await;
        let reason = match end {
            Some(LeadershipEnd::Lost(reason)) => reason,
            Some(LeadershipEnd::Shutdown) => {
                panic!("a renewal that reads another holder must not report shutdown")
            }
            Some(LeadershipEnd::RestartWatch) => {
                panic!("a renewal that reads another holder must not restart the watch")
            }
            None => panic!("a renewal that reads another holder must end leadership"),
        };

        assert_eq!(
            reason, "lease_taken_by_another_holder",
            "a renewal that reads a Lease held by another replica must report that loss"
        );

        let methods = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned")
            .iter()
            .map(|(method, _, _, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [http::Method::GET],
            "renewing a Lease another replica holds must not replace it"
        );
    }

    /// A Lease API request as observed by the mock, with the instant it arrived.
    type RecordedRequest = (http::Method, String, Instant, Vec<u8>);
    type RecordedRequests = std::sync::Mutex<Vec<RecordedRequest>>;

    async fn record_lease_request(request: Request<Body>) -> RecordedRequest {
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let body = request
            .into_body()
            .collect_bytes()
            .await
            .expect("lease client requests should have a readable body")
            .to_vec();
        (method, path, Instant::now(), body)
    }

    fn record(requests: &RecordedRequests, request: RecordedRequest) {
        requests
            .lock()
            .expect("recorded requests mutex should not be poisoned")
            .push(request);
    }

    /// A Lease API that always reports `lease` on reads and echoes writes back, the way the real
    /// API answers a successful create or compare-and-swap replace.
    fn echoing_lease_client(lease: Lease, requests: Arc<RecordedRequests>) -> Client {
        let service = service_fn(move |request: Request<Body>| {
            let requests = Arc::clone(&requests);
            let lease = lease.clone();
            async move {
                let recorded = record_lease_request(request).await;
                let method = recorded.0.clone();
                let body = recorded.3.clone();
                record(&requests, recorded);
                let response = if method == http::Method::GET {
                    serde_json::to_vec(&lease).expect("lease should serialize")
                } else {
                    body
                };
                Ok::<_, std::io::Error>(json_response(StatusCode::OK, response))
            }
        });
        Client::new(service, "default")
    }

    fn status_response(status: StatusCode, reason: &str, code: u16) -> Response<Body> {
        json_response(
            status,
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "Status",
                "status": "Failure",
                "message": reason,
                "reason": reason,
                "code": code,
            })
            .to_string()
            .into_bytes(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_persists_checkpoints_on_the_lease() {
        let prior = checkpoints("config", &[("all", "100")]);
        let mut lease = make_lease(Some("vector-0"), Some(Utc::now()), Some(1));
        annotate_checkpoints(&mut lease, &prior);
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let coordinator = LeaseCoordinator::new(
            echoing_lease_client(lease, Arc::clone(&requests)),
            leader_settings("vector-0"),
        );
        let checkpoints = checkpoints("config", &[("all", "123"), ("namespace/default", "120")]);
        let mut renewer = LeadershipRenewer::new(&coordinator, Instant::now());

        // The first step schedules the renewal; the second drives it to completion.
        assert!(
            renewer.step(&checkpoints).await.is_none(),
            "starting a renewal must not end leadership"
        );
        assert!(
            renewer.step(&checkpoints).await.is_none(),
            "a successful renewal must not end leadership"
        );

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        assert_eq!(
            requests.len(),
            2,
            "one renewal is one read followed by one replace"
        );
        assert_eq!(requests[0].0, http::Method::GET);
        assert_eq!(requests[1].0, http::Method::PUT);
        assert!(
            requests[0].1.ends_with("/namespaces/default/leases/events")
                && requests[1].1.ends_with("/namespaces/default/leases/events"),
            "a renewal must read and replace the named Lease, but used {} and {}",
            requests[0].1,
            requests[1].1
        );

        let renewed_lease: Lease =
            serde_json::from_slice(&requests[1].3).expect("the replace body should be a Lease");
        let annotation = renewed_lease
            .metadata
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get(CHECKPOINTS_ANNOTATION))
            .expect("a renewal must carry the in-memory checkpoints on the Lease");
        assert_eq!(
            serde_json::from_str::<ResourceVersionCheckpoints>(annotation)
                .expect("the checkpoint annotation should deserialize"),
            checkpoints,
            "a renewal must replace the persisted checkpoints with the ones handed to step"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_extends_leadership_past_the_deadline() {
        let lease = make_lease(Some("vector-0"), Some(Utc::now()), Some(1));
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let coordinator = LeaseCoordinator::new(
            echoing_lease_client(lease, Arc::clone(&requests)),
            leader_settings("vector-0"),
        );
        let checkpoints = checkpoints("config", &[("all", "123")]);
        let acquired_at = Instant::now();
        let mut renewer = LeadershipRenewer::new(&coordinator, acquired_at);
        let initial_deadline = renewer.deadline_at();
        let past_two_deadlines = acquired_at + 2 * coordinator.settings.renew_deadline;

        for _ in 0..64 {
            assert!(
                renewer.step(&checkpoints).await.is_none(),
                "renewing a Lease this replica holds must keep leadership past its first deadline"
            );
            if Instant::now() >= past_two_deadlines {
                break;
            }
        }

        assert!(
            Instant::now() >= past_two_deadlines,
            "the renewal loop should cover two renew deadlines"
        );
        assert!(
            renewer.last_renewal > acquired_at + coordinator.settings.renew_deadline,
            "successful renewals must move the leadership fence beyond the initial deadline"
        );
        assert!(
            renewer.deadline_at() > initial_deadline,
            "the fence must move forward with each renewal"
        );
        assert!(
            renewer.deadline_at() > Instant::now(),
            "the replica must still hold a live lease"
        );
        assert!(
            requests
                .lock()
                .expect("recorded requests mutex should not be poisoned")
                .iter()
                .filter(|(method, _, _, _)| *method == http::Method::PUT)
                .count()
                > 1,
            "leadership must have been renewed more than once"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_waits_a_full_lease_duration_of_local_observation() {
        let persisted = checkpoints("config", &[("all", "123"), ("namespace/default", "120")]);
        let mut lease = make_lease(Some("vector-1"), Some(Utc::now()), Some(2));
        annotate_checkpoints(&mut lease, &persisted);
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let coordinator = LeaseCoordinator::new(
            echoing_lease_client(lease, Arc::clone(&requests)),
            leader_settings("vector-0"),
        );
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

        let started = Instant::now();
        let acquired = coordinator
            .wait_for_leadership(&mut shutdown, "config")
            .await
            .expect("an expired lease held by another replica should be taken over");

        assert_eq!(acquired.checkpoint_resume, CheckpointResume::Resumed);
        assert_eq!(
            acquired.checkpoints, persisted,
            "a takeover must resume from the checkpoints persisted on the Lease"
        );

        let lease_duration = coordinator.settings.lease_duration;
        let retry_period = coordinator.settings.retry_period;
        let ticks = lease_duration.as_secs().div_ceil(retry_period.as_secs());
        let first_tick_after_expiry =
            retry_period * u32::try_from(ticks).expect("the tick count fits in u32");

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        let writes = requests
            .iter()
            .filter(|(method, _, _, _)| *method == http::Method::PUT)
            .collect::<Vec<_>>();
        assert_eq!(
            writes.len(),
            1,
            "taking over must replace the Lease exactly once"
        );
        assert_eq!(
            requests.last().map(|request| request.0.clone()),
            Some(http::Method::PUT),
            "the takeover must end with the successful replace"
        );

        let first_write_after = writes[0].2.duration_since(started);
        assert!(
            first_write_after >= lease_duration,
            "another replica's Lease must be observed unchanged for the full lease duration \
             before takeover, but the takeover write came after only {first_write_after:?}"
        );
        assert_eq!(
            first_write_after, first_tick_after_expiry,
            "takeover should happen at the first retry tick after the Lease expired"
        );
        assert_eq!(
            acquired.acquired_at.duration_since(started),
            first_tick_after_expiry
        );
        assert!(
            writes[0].1.ends_with("/namespaces/default/leases/events"),
            "unexpected takeover path: {}",
            writes[0].1
        );
    }

    /// A replica that restarts keeps leadership through its own Lease: no expiry wait is needed
    /// and the checkpoints written before the restart are resumed.
    #[tokio::test(start_paused = true)]
    async fn restart_with_the_same_identity_resumes_on_the_first_attempt() {
        let persisted = checkpoints("config", &[("all", "123"), ("namespace/default", "120")]);
        let mut lease = make_lease(Some("vector-0"), Some(Utc::now()), Some(1));
        annotate_checkpoints(&mut lease, &persisted);
        let (coordinator, requests) = recording_coordinator(lease);
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

        let started = Instant::now();
        let acquired = timeout(
            Duration::from_secs(60),
            coordinator.wait_for_leadership(&mut shutdown, "config"),
        )
        .await
        .expect("a Lease held by this replica's own identity must be adopted without waiting")
        .expect("a self-held Lease must yield leadership");

        assert_eq!(acquired.checkpoint_resume, CheckpointResume::Resumed);
        assert_eq!(
            acquired.checkpoints, persisted,
            "a restarted replica must resume from the checkpoints persisted on the Lease"
        );
        assert_eq!(
            acquired.acquired_at, started,
            "adopting a Lease this identity already holds must not wait for its lease duration"
        );

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        let methods = requests
            .iter()
            .map(|(method, _, _, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [http::Method::GET, http::Method::PUT],
            "adopting a self-held Lease must be one read and one replace"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn missing_lease_is_created_to_acquire_leadership() {
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let requests = Arc::clone(&requests);
                async move {
                    let recorded = record_lease_request(request).await;
                    let method = recorded.0.clone();
                    let body = recorded.3.clone();
                    record(&requests, recorded);
                    let response = if method == http::Method::GET {
                        status_response(StatusCode::NOT_FOUND, "NotFound", 404)
                    } else {
                        json_response(StatusCode::CREATED, body)
                    };
                    Ok::<_, std::io::Error>(response)
                }
            })
        };
        let coordinator =
            LeaseCoordinator::new(Client::new(service, "default"), leader_settings("vector-0"));
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

        let acquired = coordinator
            .wait_for_leadership(&mut shutdown, "config")
            .await
            .expect("a missing Lease should be created to acquire leadership");

        assert_eq!(acquired.checkpoint_resume, CheckpointResume::Missing);
        assert_eq!(acquired.checkpoints.len(), 0);

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        let methods = requests
            .iter()
            .map(|(method, _, _, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(methods, [http::Method::GET, http::Method::POST]);
        assert!(
            requests[1].1.ends_with("/namespaces/default/leases"),
            "a missing Lease must be created in the collection, but was posted to {}",
            requests[1].1
        );

        let created: Lease =
            serde_json::from_slice(&requests[1].3).expect("the create body should be a Lease");
        assert_eq!(
            created
                .spec
                .and_then(|spec| spec.holder_identity)
                .as_deref(),
            Some("vector-0")
        );
        assert!(
            created
                .metadata
                .annotations
                .as_ref()
                .is_none_or(|annotations| !annotations.contains_key(CHECKPOINTS_ANNOTATION)),
            "a newly created Lease has no checkpoints to persist"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_create_race_returns_to_waiting() {
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let requests = Arc::clone(&requests);
                async move {
                    let recorded = record_lease_request(request).await;
                    let method = recorded.0.clone();
                    record(&requests, recorded);
                    let response = if method == http::Method::GET {
                        status_response(StatusCode::NOT_FOUND, "NotFound", 404)
                    } else {
                        status_response(StatusCode::CONFLICT, "AlreadyExists", 409)
                    };
                    Ok::<_, std::io::Error>(response)
                }
            })
        };
        let coordinator =
            LeaseCoordinator::new(Client::new(service, "default"), leader_settings("vector-0"));
        let (trigger, mut shutdown, _done) = ShutdownSignal::new_wired();
        tokio::spawn(async move {
            sleep(Duration::from_secs(3)).await;
            drop(trigger);
        });

        assert!(
            coordinator
                .wait_for_leadership(&mut shutdown, "config")
                .await
                .is_none(),
            "losing the create race must not report leadership"
        );

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        let methods = requests
            .iter()
            .map(|(method, _, _, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [
                http::Method::GET,
                http::Method::POST,
                http::Method::GET,
                http::Method::POST
            ],
            "losing the create race must return to waiting and retry the acquisition"
        );
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn lost_acquisition_race_is_silent_and_retried() {
        use crate::event::Metric;
        use vector_lib::{event::MetricValue, metrics::Controller};

        fn error_count(controller: &Controller) -> f64 {
            controller
                .capture_metrics()
                .into_iter()
                .filter(|metric: &Metric| metric.name() == "component_errors_total")
                .filter_map(|metric| match metric.value() {
                    MetricValue::Counter { value } => Some(*value),
                    _ => None,
                })
                .sum()
        }

        vector_lib::metrics::init_test();
        let controller = Controller::get().unwrap();
        controller.reset();

        // A lease held by another replica, already past its duration. The spec is fixed so the
        // replica's local observation of it keeps aging across requests.
        let expired_lease = serde_json::to_vec(&make_lease(
            Some("vector-1"),
            Some(Utc::now() - ChronoDuration::seconds(16)),
            Some(2),
        ))
        .unwrap();
        let put_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let put_count = Arc::clone(&put_count);
            service_fn(move |request: Request<Body>| {
                let response = if request.method() == http::Method::PUT {
                    put_count.fetch_add(1, Ordering::SeqCst);
                    json_response(
                        StatusCode::CONFLICT,
                        serde_json::json!({
                            "apiVersion": "v1",
                            "kind": "Status",
                            "status": "Failure",
                            "message": "the object has been modified",
                            "reason": "Conflict",
                            "code": 409,
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else {
                    json_response(StatusCode::OK, expired_lease.clone())
                };
                async move { Ok::<_, std::io::Error>(response) }
            })
        };
        let coordinator =
            LeaseCoordinator::new(Client::new(service, "default"), leader_settings("vector-0"));
        let (_trigger, mut shutdown, _done) = ShutdownSignal::new_wired();

        // Observe the lease once; only after the lease duration has passed locally may this
        // replica treat it as expired and try to take it.
        assert_eq!(
            coordinator
                .try_acquire_or_renew(None)
                .await
                .expect("observing another replica's lease is not an error"),
            LeaseUpdate::HeldByOther
        );
        tokio::time::advance(coordinator.settings.lease_duration).await;

        // The takeover write loses the compare-and-swap to whichever replica won the race.
        assert!(
            timeout(
                Duration::from_secs(1),
                coordinator.wait_for_leadership(&mut shutdown, "config"),
            )
            .await
            .is_err(),
            "a lost acquisition race must keep waiting for leadership"
        );

        assert_eq!(
            put_count.load(Ordering::SeqCst),
            1,
            "the takeover must reach the conflicting replace"
        );
        assert_eq!(
            error_count(controller),
            0.0,
            "losing an acquisition race must not count as a leader election error"
        );
    }

    #[test]
    fn lease_checkpoints_round_trip_through_annotation() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let expected = checkpoints("config", &[("all", "123"), ("namespace/default", "120")]);
        let mut lease = make_lease(Some("vector-0"), Some(now), Some(1));
        annotate_checkpoints(&mut lease, &expected);

        assert_eq!(lease_checkpoints(&lease), CheckpointLoad::Loaded(expected));
    }

    #[test]
    fn lease_checkpoints_ignore_missing_or_invalid_annotation() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let lease = make_lease(Some("vector-0"), Some(now), Some(1));
        assert_eq!(lease_checkpoints(&lease), CheckpointLoad::Missing);

        let mut lease = make_lease(Some("vector-0"), Some(now), Some(1));
        lease
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(CHECKPOINTS_ANNOTATION.to_string(), "not-json".into());
        assert_eq!(lease_checkpoints(&lease), CheckpointLoad::InvalidJson);
    }

    #[test]
    fn lease_checkpoints_reports_version_mismatch_before_parsing_streams() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let mut lease = make_lease(Some("vector-0"), Some(now), Some(1));
        lease
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(
                CHECKPOINTS_ANNOTATION.to_string(),
                r#"{"version":0,"configuration_hash":"config","streams":[]}"#.into(),
            );

        assert_eq!(lease_checkpoints(&lease), CheckpointLoad::VersionMismatch);
    }

    #[test]
    fn checkpoint_resume_requires_matching_configuration_and_version() {
        let persisted = checkpoints("config-a", &[("all", "123")]);
        assert_eq!(
            ResourceVersionCheckpoints::resume(
                CheckpointLoad::Loaded(persisted.clone()),
                "config-a"
            ),
            (persisted.clone(), CheckpointResume::Resumed)
        );

        let (reset, status) =
            ResourceVersionCheckpoints::resume(CheckpointLoad::Loaded(persisted), "config-b");
        assert_eq!(reset.get("all"), None);
        assert_eq!(status, CheckpointResume::ConfigurationChanged);

        let (reset, status) =
            ResourceVersionCheckpoints::resume(CheckpointLoad::VersionMismatch, "config-a");
        assert_eq!(reset.get("all"), None);
        assert_eq!(status, CheckpointResume::VersionMismatch);

        for (load, expected) in [
            (CheckpointLoad::Missing, CheckpointResume::Missing),
            (CheckpointLoad::InvalidJson, CheckpointResume::Invalid),
        ] {
            let (fresh, status) = ResourceVersionCheckpoints::resume(load, "config-a");
            assert_eq!(fresh.len(), 0);
            assert_eq!(status, expected);
        }
    }

    #[test]
    fn lease_update_preserves_checkpoints_on_acquisition() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let expected = checkpoints("config", &[("all", "123")]);
        let mut lease = make_lease(
            Some("vector-1"),
            Some(now - ChronoDuration::seconds(16)),
            Some(2),
        );
        annotate_checkpoints(&mut lease, &expected);

        let prepared = prepare_lease_update(lease, &leader_settings("vector-0"), now, true, None)
            .expect("expired lease should be acquired");

        assert_eq!(
            lease_checkpoints(&prepared),
            CheckpointLoad::Loaded(expected),
            "acquiring a lease must not discard the previous holder's checkpoints"
        );
    }

    #[test]
    fn lease_update_replaces_checkpoints_on_renewal() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let old = checkpoints("config", &[("all", "100")]);
        let updated = checkpoints("config", &[("all", "123")]);
        let mut lease = make_lease(
            Some("vector-0"),
            Some(now - ChronoDuration::seconds(2)),
            Some(1),
        );
        annotate_checkpoints(&mut lease, &old);

        let prepared = prepare_lease_update(
            lease,
            &leader_settings("vector-0"),
            now,
            false,
            Some(&updated),
        )
        .expect("self-held lease should renew");

        assert_eq!(
            lease_checkpoints(&prepared),
            CheckpointLoad::Loaded(updated)
        );
    }

    #[test]
    fn lease_update_omits_checkpoints_that_exceed_annotation_limit() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let mut lease = make_lease(Some("vector-0"), Some(now), Some(1));
        lease
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert("example.com/other".to_string(), "keep-me".to_string());

        let oversized = checkpoints(
            "config",
            &[("all", &"x".repeat(KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES))],
        );
        let prepared = prepare_lease_update(
            lease,
            &leader_settings("vector-0"),
            now,
            false,
            Some(&oversized),
        )
        .expect("an oversized checkpoint must not prevent lease renewal");
        let annotations = prepared
            .metadata
            .annotations
            .expect("unrelated annotations should remain");

        assert!(!annotations.contains_key(CHECKPOINTS_ANNOTATION));
        assert_eq!(
            annotations.get("example.com/other").map(String::as_str),
            Some("keep-me")
        );
        assert_eq!(
            prepared
                .spec
                .and_then(|spec| spec.renew_time)
                .and_then(|time| kube_timestamp_to_chrono(time.0)),
            Some(now)
        );
    }

    /// Checkpoints that fill the annotation budget byte for byte are persisted, and a single byte
    /// more is dropped, so the boundary between renewing and losing a checkpoint has no slack.
    #[test]
    fn checkpoint_annotation_is_written_at_exactly_the_size_limit() {
        // The resource version carries the padding; each character adds exactly one byte to the
        // serialized payload, so derive the padding from the real size instead of hard-coding it.
        let serialized_len = |padding: usize| {
            serialize_checkpoints(&checkpoints("config", &[("all", &"7".repeat(padding))])).len()
        };
        let padding = KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES
            - CHECKPOINTS_ANNOTATION.len()
            - serialized_len(1)
            + 1;
        let at_limit = checkpoints("config", &[("all", &"7".repeat(padding))]);
        assert_eq!(
            CHECKPOINTS_ANNOTATION.len() + serialize_checkpoints(&at_limit).len(),
            KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES
        );

        let mut metadata = ObjectMeta::default();
        set_checkpoint_annotation(&mut metadata, &at_limit);
        assert_eq!(
            metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(CHECKPOINTS_ANNOTATION)),
            Some(&serialize_checkpoints(&at_limit)),
            "checkpoints that exactly fill the annotation budget must be persisted"
        );

        let over_limit = checkpoints("config", &[("all", &"7".repeat(padding + 1))]);
        let mut metadata = ObjectMeta::default();
        set_checkpoint_annotation(&mut metadata, &over_limit);
        assert!(
            metadata
                .annotations
                .as_ref()
                .is_none_or(|annotations| !annotations.contains_key(CHECKPOINTS_ANNOTATION)),
            "checkpoints one byte past the annotation budget must not be persisted"
        );
    }

    /// An oversized checkpoint clears the checkpoint annotation, so the next leader starts from
    /// `Missing` instead of resuming from a stale resource version.
    #[test]
    fn oversized_checkpoints_clear_the_persisted_checkpoint_annotation() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let prior = checkpoints("config", &[("all", "100")]);
        let mut lease = make_lease(
            Some("vector-0"),
            Some(now - ChronoDuration::seconds(2)),
            Some(1),
        );
        annotate_checkpoints(&mut lease, &prior);
        assert_eq!(lease_checkpoints(&lease), CheckpointLoad::Loaded(prior));

        let oversized = checkpoints(
            "config",
            &[("all", &"x".repeat(KUBERNETES_ANNOTATIONS_SIZE_LIMIT_BYTES))],
        );
        let prepared = prepare_lease_update(
            lease,
            &leader_settings("vector-0"),
            now,
            false,
            Some(&oversized),
        )
        .expect("an oversized checkpoint must not prevent lease renewal");

        assert_eq!(
            lease_checkpoints(&prepared),
            CheckpointLoad::Missing,
            "an oversized checkpoint must remove the previous leader's checkpoint annotation"
        );
    }

    #[test]
    fn lease_update_keeps_unrelated_annotations() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let mut lease = make_lease(
            Some("vector-0"),
            Some(now - ChronoDuration::seconds(2)),
            Some(1),
        );
        lease
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert("example.com/other".to_string(), "keep-me".to_string());
        let updated = checkpoints("config", &[("all", "123")]);

        let prepared = prepare_lease_update(
            lease,
            &leader_settings("vector-0"),
            now,
            false,
            Some(&updated),
        )
        .expect("self-held lease should renew");

        assert_eq!(
            prepared
                .metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get("example.com/other"))
                .map(String::as_str),
            Some("keep-me")
        );
    }

    fn recording_coordinator(lease: Lease) -> (LeaseCoordinator, Arc<RecordedRequests>) {
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let client = echoing_lease_client(lease, Arc::clone(&requests));
        let coordinator = LeaseCoordinator::new(client, leader_settings("vector-0"));
        (coordinator, requests)
    }

    /// A Lease API that serves `lease` on reads and rejects every replace with a conflict.
    fn conflicting_replace_client(lease: Lease, requests: Arc<RecordedRequests>) -> Client {
        let service = service_fn(move |request: Request<Body>| {
            let requests = Arc::clone(&requests);
            let lease = lease.clone();
            async move {
                let recorded = record_lease_request(request).await;
                let replaces = recorded.0 == http::Method::PUT;
                record(&requests, recorded);
                let response = if replaces {
                    status_response(StatusCode::CONFLICT, "Conflict", 409)
                } else {
                    json_response(
                        StatusCode::OK,
                        serde_json::to_vec(&lease).expect("lease should serialize"),
                    )
                };
                Ok::<_, std::io::Error>(response)
            }
        });
        Client::new(service, "default")
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_release_clears_holder_and_writes_checkpoints() {
        let now = Utc::now();
        let acquire_time = now - ChronoDuration::seconds(30);
        let mut lease = make_lease(
            Some("vector-0"),
            Some(now - ChronoDuration::seconds(2)),
            Some(3),
        );
        let lease_spec = lease.spec.get_or_insert_with(LeaseSpec::default);
        lease_spec.acquire_time = Some(kube_micro_time(acquire_time));
        annotate_checkpoints(&mut lease, &checkpoints("config", &[("all", "100")]));
        let (coordinator, requests) = recording_coordinator(lease);
        let latest = checkpoints("config", &[("all", "123"), ("namespace/default", "120")]);

        coordinator
            .release(&latest, Instant::now() + Duration::from_secs(5))
            .await;

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        assert_eq!(requests.len(), 2, "release must GET and then replace once");
        assert_eq!(requests[0].0, http::Method::GET);
        assert_eq!(requests[1].0, http::Method::PUT);

        let released: Lease =
            serde_json::from_slice(&requests[1].3).expect("replace body should be a Lease");
        let spec = released
            .spec
            .clone()
            .expect("released lease should have a spec");
        assert_eq!(
            spec.holder_identity.as_deref(),
            Some(""),
            "the release must clear the holder so another replica can take over"
        );
        assert_eq!(spec.lease_duration_seconds, Some(1));
        assert_eq!(
            spec.lease_transitions,
            Some(3),
            "release must preserve the lease transition history"
        );
        assert_eq!(
            spec.acquire_time
                .and_then(|time| kube_timestamp_to_chrono(time.0)),
            Some(acquire_time),
            "release must preserve the acquisition time"
        );
        assert_eq!(
            released.metadata.resource_version.as_deref(),
            Some("1"),
            "the replace must carry the resource version read by the GET"
        );
        assert_eq!(
            lease_checkpoints(&released),
            CheckpointLoad::Loaded(latest),
            "release must persist the checkpoints of the last successfully sent event"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_release_skips_lease_held_by_another_identity() {
        let lease = make_lease(Some("vector-1"), Some(Utc::now()), Some(2));
        let (coordinator, requests) = recording_coordinator(lease);

        coordinator
            .release(
                &checkpoints("config", &[("all", "123")]),
                Instant::now() + Duration::from_secs(5),
            )
            .await;

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        assert_eq!(
            requests.len(),
            1,
            "a replica that does not hold the Lease must not replace it"
        );
        assert_eq!(requests[0].0, http::Method::GET);
    }

    #[tokio::test(start_paused = true)]
    async fn released_lease_is_taken_without_waiting_for_expiry() {
        let lease = make_lease(Some("vector-0"), Some(Utc::now()), Some(2));
        let (coordinator, requests) = recording_coordinator(lease);

        coordinator
            .release(
                &checkpoints("config", &[("all", "123")]),
                Instant::now() + Duration::from_secs(5),
            )
            .await;

        let released = {
            let requests = requests
                .lock()
                .expect("recorded requests mutex should not be poisoned");
            serde_json::from_slice::<Lease>(&requests[1].3).expect("replace body should be a Lease")
        };
        let takes_over_at = Utc::now();
        let prepared = prepare_lease_update(
            released,
            &leader_settings("vector-1"),
            takes_over_at,
            false,
            None,
        )
        .expect("a released Lease must be acquirable without waiting for expiry");
        let spec = prepared.spec.expect("lease spec should be set");

        assert_eq!(spec.holder_identity.as_deref(), Some("vector-1"));
        assert_eq!(
            spec.lease_transitions,
            Some(3),
            "taking over a released Lease is a transition"
        );
        assert_eq!(
            spec.acquire_time
                .and_then(|time| kube_timestamp_to_chrono(time.0)),
            Some(takes_over_at)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_release_is_skipped_past_the_renew_deadline() {
        let lease = make_lease(Some("vector-0"), Some(Utc::now()), Some(1));
        let (coordinator, requests) = recording_coordinator(lease);

        coordinator
            .release(&checkpoints("config", &[]), Instant::now())
            .await;

        assert!(
            requests
                .lock()
                .expect("recorded requests mutex should not be poisoned")
                .is_empty(),
            "a replica whose leadership fence expired must not write the Lease"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_release_is_bounded_by_the_fence_and_renew_deadline() {
        let coordinator = stalled_coordinator();
        let checkpoints = checkpoints("config", &[]);

        let short_fence = Instant::now();
        coordinator
            .release(&checkpoints, short_fence + Duration::from_secs(3))
            .await;
        assert_eq!(
            short_fence.elapsed(),
            Duration::from_secs(3),
            "a release must not outlive the remaining fence time"
        );

        let long_fence = Instant::now();
        coordinator
            .release(&checkpoints, long_fence + Duration::from_secs(60))
            .await;
        assert_eq!(
            long_fence.elapsed(),
            coordinator.settings.renew_deadline,
            "a release must not outlive renew_deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_release_does_not_retry_a_conflicting_replace() {
        let requests = Arc::new(RecordedRequests::new(Vec::new()));
        let client = conflicting_replace_client(
            make_lease(Some("vector-0"), Some(Utc::now()), Some(1)),
            Arc::clone(&requests),
        );
        let coordinator = LeaseCoordinator::new(client, leader_settings("vector-0"));

        coordinator
            .release(
                &checkpoints("config", &[("all", "123")]),
                Instant::now() + Duration::from_secs(5),
            )
            .await;

        let requests = requests
            .lock()
            .expect("recorded requests mutex should not be poisoned");
        assert_eq!(
            requests.len(),
            2,
            "a conflicting release must fail without retrying"
        );
        assert_eq!(requests[1].0, http::Method::PUT);
    }
}
