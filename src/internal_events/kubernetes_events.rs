use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{CounterName, InternalEvent, error_stage, error_type},
};

use crate::sources::kubernetes_events::{InvalidEventErrorCode, LeaseErrorCode, WatchErrorCode};

#[derive(Clone, Copy, Debug)]
pub(crate) enum KubernetesEventsReadErrorCode {
    Watch(WatchErrorCode),
    Lease(LeaseErrorCode),
}

impl From<KubernetesEventsReadErrorCode> for &'static str {
    fn from(code: KubernetesEventsReadErrorCode) -> Self {
        match code {
            KubernetesEventsReadErrorCode::Watch(code) => code.into(),
            KubernetesEventsReadErrorCode::Lease(code) => code.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, strum::IntoStaticStr)]
pub(crate) enum KubernetesEventsTimeoutErrorCode {
    #[strum(serialize = "watch_timed_out")]
    Watch,
    #[strum(serialize = "acquire_timed_out")]
    Acquire,
    #[strum(serialize = "renew_timed_out")]
    Renew,
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsReadError<E> {
    pub(crate) message: &'static str,
    pub(crate) error: E,
    pub(crate) error_code: KubernetesEventsReadErrorCode,
}

impl<E: std::fmt::Display> InternalEvent for KubernetesEventsReadError<E> {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = self.message,
            error = %self.error,
            error_code,
            error_type = error_type::READER_FAILED,
            stage = error_stage::RECEIVING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => error_code,
            "error_type" => error_type::READER_FAILED,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsTimeoutError {
    pub(crate) message: &'static str,
    pub(crate) error: Option<String>,
    pub(crate) error_code: KubernetesEventsTimeoutErrorCode,
}

impl InternalEvent for KubernetesEventsTimeoutError {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = self.message,
            error = self.error.as_deref(),
            error_code,
            error_type = error_type::TIMED_OUT,
            stage = error_stage::RECEIVING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => error_code,
            "error_type" => error_type::TIMED_OUT,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsSerializationError<E> {
    pub(crate) error: E,
}

impl<E: std::fmt::Display> InternalEvent for KubernetesEventsSerializationError<E> {
    fn emit(self) {
        error!(
            message = "Failed to serialize Kubernetes event.",
            error = %self.error,
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsInvalidEventError {
    pub(crate) error_code: InvalidEventErrorCode,
}

impl InternalEvent for KubernetesEventsInvalidEventError {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = "Received Kubernetes event without identity.",
            error_code,
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => error_code,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsLeaderAcquired {
    pub(crate) identity: String,
    pub(crate) lease_namespace: String,
    pub(crate) lease_name: String,
    /// Number of watch streams with a resource-version checkpoint on the Lease.
    pub(crate) checkpoint_streams: usize,
    /// How the checkpoints found on the Lease were used (for example, `resumed` or `missing`).
    pub(crate) checkpoint_status: &'static str,
}

impl InternalEvent for KubernetesEventsLeaderAcquired {
    fn emit(self) {
        info!(
            message = "Kubernetes events leadership acquired.",
            identity = %self.identity,
            lease_namespace = %self.lease_namespace,
            lease_name = %self.lease_name,
            checkpoint_streams = self.checkpoint_streams,
            checkpoint_status = self.checkpoint_status,
        );
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsLeaderLost {
    pub(crate) identity: String,
    pub(crate) reason: &'static str,
}

impl InternalEvent for KubernetesEventsLeaderLost {
    fn emit(self) {
        warn!(
            message = "Kubernetes events leadership lost.",
            identity = %self.identity,
            reason = %self.reason,
        );
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsCheckpointSkipped {
    pub(crate) size: usize,
    pub(crate) limit: usize,
}

impl InternalEvent for KubernetesEventsCheckpointSkipped {
    fn emit(self) {
        warn!(
            message = "Kubernetes events checkpoints exceed the Lease annotation size limit; continuing without persistent checkpoints.",
            size = self.size,
            limit = self.limit,
        );
    }
}
