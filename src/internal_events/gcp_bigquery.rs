use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{
        ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
        error_type,
    },
};

/// A request that failed with a transient error and exhausted its retries.
///
/// The events are finalized as `Errored` so they can be redelivered by acknowledging sources.
#[derive(NamedInternalEvent)]
pub(crate) struct GcpBigqueryRetriesExhaustedError {
    pub reason: String,
    pub count: usize,
}

impl InternalEvent for GcpBigqueryRetriesExhaustedError {
    fn emit(self) {
        emit_send_error(
            "BigQuery request failed after exhausting retries.",
            &self.reason,
            self.count,
        );
    }
}

/// Rows BigQuery reported errors for. They're finalized as `Rejected`, and the other rows in the
/// request are retried.
#[derive(NamedInternalEvent)]
pub(crate) struct GcpBigqueryRowsRejectedError {
    pub reason: String,
    pub count: usize,
}

impl InternalEvent for GcpBigqueryRowsRejectedError {
    fn emit(self) {
        emit_send_error("BigQuery rejected rows.", &self.reason, self.count);
    }
}

fn emit_send_error(message: &'static str, error: &str, count: usize) {
    error!(
        message,
        error,
        error_type = error_type::REQUEST_FAILED,
        stage = error_stage::SENDING,
    );
    counter!(
        CounterName::ComponentErrorsTotal,
        "error_type" => error_type::REQUEST_FAILED,
        "stage" => error_stage::SENDING,
    )
    .increment(1);
    emit(ComponentEventsDropped::<UNINTENTIONAL> {
        count,
        reason: message,
    });
}
