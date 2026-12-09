use std::{error::Error, time::Duration};

use metrics::{Counter, Histogram};
use vector_lib::{
    NamedInternalEvent, counter, histogram,
    internal_event::{
        Count, CounterName, HistogramName, InternalEvent, LossyF64, error_stage, error_type,
    },
    json_size::JsonSize,
};

const HTTP_STATUS_LABEL: &str = "status";

registered_event! {
    HttpServerRequestReceived => {
        requests_received: Counter = counter!(CounterName::HttpServerRequestsReceivedTotal),
    }

    fn emit(&self, count: Count) {
        debug!(message = "Received HTTP request.");
        self.requests_received.increment(count.0 as u64);
    }
}

registered_event! {
    HttpServerResponseSent { status: u16, } => {
        responses_sent: Counter = counter!(
            CounterName::HttpServerResponsesSentTotal,
            &[(HTTP_STATUS_LABEL, self.status.to_string())],
        ),
        handler_duration: Histogram = histogram!(
            HistogramName::HttpServerHandlerDurationSeconds,
            &[(HTTP_STATUS_LABEL, self.status.to_string())],
        ),
    }

    fn emit(&self, latency: Duration) {
        self.responses_sent.increment(1);
        self.handler_duration.record(latency);
    }

    fn register(_fixed: (), status: u16) {
        vector_lib::internal_event::register(HttpServerResponseSent { status })
    }
}

#[derive(Debug, NamedInternalEvent)]
pub struct HttpBytesReceived<'a> {
    pub byte_size: usize,
    pub http_path: &'a str,
    pub protocol: &'static str,
}

impl InternalEvent for HttpBytesReceived<'_> {
    fn emit(self) {
        trace!(
            message = "Bytes received.",
            byte_size = %self.byte_size,
            http_path = %self.http_path,
            protocol = %self.protocol
        );
        counter!(
            CounterName::ComponentReceivedBytesTotal,
            "http_path" => self.http_path.to_string(),
            "protocol" => self.protocol,
        )
        .increment(self.byte_size as u64);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub struct HttpEventsReceived<'a> {
    pub count: usize,
    pub byte_size: JsonSize,
    pub http_path: &'a str,
    pub protocol: &'static str,
}

impl InternalEvent for HttpEventsReceived<'_> {
    fn emit(self) {
        trace!(
            message = "Events received.",
            count = %self.count,
            byte_size = %self.byte_size,
            http_path = %self.http_path,
            protocol = %self.protocol,
        );

        histogram!(HistogramName::ComponentReceivedEventsCount).record(LossyF64(self.count));
        counter!(
            CounterName::ComponentReceivedEventsTotal,
            "http_path" => self.http_path.to_string(),
            "protocol" => self.protocol,
        )
        .increment(self.count as u64);
        counter!(
            CounterName::ComponentReceivedEventBytesTotal,
            "http_path" => self.http_path.to_string(),
            "protocol" => self.protocol,
        )
        .increment(self.byte_size.get() as u64);
    }
}

#[cfg(feature = "sources-utils-http")]
#[derive(Debug, NamedInternalEvent)]
pub struct HttpBadRequest<'a> {
    code: u16,
    error_code: String,
    message: &'a str,
}

#[cfg(feature = "sources-utils-http")]
impl<'a> HttpBadRequest<'a> {
    #[must_use]
    pub fn new(code: u16, message: &'a str) -> Self {
        Self {
            code,
            error_code: super::prelude::http_error_code(code),
            message,
        }
    }
}

#[cfg(feature = "sources-utils-http")]
impl InternalEvent for HttpBadRequest<'_> {
    fn emit(self) {
        warn!(
            message = "Received bad request.",
            error = %self.message,
            error_code = %self.error_code,
            error_type = error_type::REQUEST_FAILED,
            error_stage = error_stage::RECEIVING,
            http_code = %self.code,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => self.error_code,
            "error_type" => error_type::REQUEST_FAILED,
            "error_stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub struct HttpDecompressError<'a> {
    pub error: &'a dyn Error,
    pub encoding: &'a str,
}

impl InternalEvent for HttpDecompressError<'_> {
    fn emit(self) {
        error!(
            message = "Failed decompressing payload.",
            error = %self.error,
            error_code = "failed_decompressing_payload",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::RECEIVING,
            encoding = %self.encoding
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "failed_decompressing_payload",
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

#[derive(NamedInternalEvent)]
pub struct HttpInternalError<'a> {
    pub message: &'a str,
}

impl InternalEvent for HttpInternalError<'_> {
    fn emit(self) {
        error!(
            message = %self.message,
            error_type = error_type::CONNECTION_FAILED,
            stage = error_stage::RECEIVING
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::CONNECTION_FAILED,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}
