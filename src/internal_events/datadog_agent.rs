use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{CounterName, InternalEvent, error_stage, error_type},
};

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct DatadogAgentJsonParseError<'a> {
    pub error: &'a serde_json::Error,
}

impl InternalEvent for DatadogAgentJsonParseError<'_> {
    fn emit(self) {
        error!(
            message = "Failed to parse JSON body.",
            error = ?self.error,
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct DatadogAgentUnsupportedMetricTypeError<'a> {
    pub metric_name: &'a str,
    pub metric_type: i32,
    pub point_count: usize,
}

impl InternalEvent for DatadogAgentUnsupportedMetricTypeError<'_> {
    fn emit(self) {
        error!(
            message = "Dropped metric series with an unspecified or unknown type.",
            metric_name = self.metric_name,
            metric_type = self.metric_type,
            point_count = self.point_count,
            error_code = "unsupported_metric_type",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
            "error_code" => "unsupported_metric_type",
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct DatadogAgentUnsupportedTracePayloadError {
    pub error_code: &'static str,
}

impl InternalEvent for DatadogAgentUnsupportedTracePayloadError {
    fn emit(self) {
        error!(
            message = "Unsupported Datadog Agent trace payload shape.",
            error_code = self.error_code,
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
            "error_code" => self.error_code,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct DatadogAgentInvalidIdxStringRefError {
    pub index: u32,
}

impl InternalEvent for DatadogAgentInvalidIdxStringRefError {
    fn emit(self) {
        error!(
            message = "Datadog Agent idx trace payload has an invalid string table ref.",
            error_code = "idx_invalid_string_ref",
            index = self.index,
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
            "error_code" => "idx_invalid_string_ref",
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct DatadogAgentIdxExpansionLimitError {
    pub limit: usize,
}

impl InternalEvent for DatadogAgentIdxExpansionLimitError {
    fn emit(self) {
        error!(
            message = "Datadog Agent idx trace payload expands beyond the configured limit.",
            error_code = "idx_expansion_limit_exceeded",
            limit = self.limit,
            error_type = error_type::CONDITION_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::CONDITION_FAILED,
            "stage" => error_stage::PROCESSING,
            "error_code" => "idx_expansion_limit_exceeded",
        )
        .increment(1);
    }
}
