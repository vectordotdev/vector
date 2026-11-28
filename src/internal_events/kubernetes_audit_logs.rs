use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{CounterName, InternalEvent, error_stage, error_type},
};

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct KubernetesAuditLogsInvalidRecordError<'a> {
    pub error: &'a crate::Error,
    pub file: &'a str,
}

impl InternalEvent for KubernetesAuditLogsInvalidRecordError<'_> {
    fn emit(self) {
        error!(
            message = "Invalid Kubernetes audit log record, discarding.",
            error = %self.error,
            file = %self.file,
            error_code = "invalid_json",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "invalid_json",
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}
