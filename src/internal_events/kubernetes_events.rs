use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{CounterName, InternalEvent, error_stage, error_type},
};

use crate::sources::kubernetes_events::{InvalidEventErrorCode, LeaseErrorCode, WatchErrorCode};

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsWatchError<E> {
    pub(crate) error: E,
    pub(crate) error_code: WatchErrorCode,
}

impl<E: std::fmt::Display> InternalEvent for KubernetesEventsWatchError<E> {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = "Kubernetes events watcher error.",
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
pub(crate) struct KubernetesEventsWatchTimeoutError<E> {
    pub(crate) error: E,
}

impl<E: std::fmt::Display> InternalEvent for KubernetesEventsWatchTimeoutError<E> {
    fn emit(self) {
        error!(
            message = "Kubernetes events watcher request timed out.",
            error = %self.error,
            error_code = "watch_timed_out",
            error_type = error_type::TIMED_OUT,
            stage = error_stage::RECEIVING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "watch_timed_out",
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

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesEventsLeaderElectionError<E> {
    pub(crate) error: E,
    pub(crate) error_code: LeaseErrorCode,
}

impl<E: std::fmt::Display> InternalEvent for KubernetesEventsLeaderElectionError<E> {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = "Kubernetes events leader election error.",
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
pub(crate) struct KubernetesEventsLeaderElectionTimeoutError {
    pub(crate) error_code: LeaseErrorCode,
}

impl InternalEvent for KubernetesEventsLeaderElectionTimeoutError {
    fn emit(self) {
        let error_code: &'static str = self.error_code.into();
        error!(
            message = "Kubernetes events Lease request timed out.",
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
