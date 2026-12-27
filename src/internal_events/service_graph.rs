use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{
        ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
        error_type,
    },
};

#[derive(NamedInternalEvent)]
pub(crate) struct ServiceGraphConversionError {
    pub error_code: &'static str,
    pub reason: &'static str,
}

impl InternalEvent for ServiceGraphConversionError {
    fn emit(self) {
        error!(
            message = self.reason,
            error_code = self.error_code,
            error_type = error_type::CONVERSION_FAILED,
            stage = error_stage::PROCESSING,
            internal_log_rate_limit = true,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => self.error_code,
            "error_type" => error_type::CONVERSION_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count: 1,
            reason: self.reason,
        });
    }
}
