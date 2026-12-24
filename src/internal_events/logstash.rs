use std::time::Duration;

use vector_lib::internal_event::{CounterName, InternalEvent, error_stage, error_type};
use vector_lib::{NamedInternalEvent, counter};

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct LogstashReceiverStalledError<'a> {
    pub endpoint: &'a str,
    pub waited: Duration,
}

impl InternalEvent for LogstashReceiverStalledError<'_> {
    fn emit(self) {
        error!(
            message = "Window not acknowledged; the receiver may be stalled.",
            endpoint = %self.endpoint,
            waited_secs = self.waited.as_secs(),
            error_code = "receiver_stalled",
            error_type = error_type::TIMED_OUT,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "receiver_stalled",
            "error_type" => error_type::TIMED_OUT,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}
