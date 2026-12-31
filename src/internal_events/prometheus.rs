#[cfg(feature = "sources-prometheus_scrape")]
use std::borrow::Cow;

#[cfg(feature = "sources-prometheus_scrape")]
use vector_lib::internal_event::{Count, GaugeName, LossyF64};
#[cfg(feature = "sources-prometheus_scrape")]
use vector_lib::prometheus::parser::ParserError;
use vector_lib::{
    NamedInternalEvent, counter,
    internal_event::{
        ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
        error_type,
    },
};

#[cfg(feature = "sources-prometheus_scrape")]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusParseError<'a> {
    pub error: ParserError,
    pub url: http::Uri,
    pub body: Cow<'a, str>,
}

#[cfg(feature = "sources-prometheus_scrape")]
impl InternalEvent for PrometheusParseError<'_> {
    fn emit(self) {
        error!(
            message = "Parsing error.",
            url = %self.url,
            error = ?self.error,
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        debug!(
            message = %format!("Failed to parse response:\n\n{}\n\n", self.body),
            url = %self.url
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
            "url" => self.url.to_string(),
        )
        .increment(1);
    }
}

#[cfg(feature = "sources-prometheus_remote_write")]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusRemoteWriteParseError {
    pub error: prost::DecodeError,
}

#[cfg(feature = "sources-prometheus_remote_write")]
impl InternalEvent for PrometheusRemoteWriteParseError {
    fn emit(self) {
        error!(
            message = "Could not decode request body.",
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
pub(crate) struct PrometheusInvalidMetricError;

impl InternalEvent for PrometheusInvalidMetricError {
    fn emit(self) {
        let reason = "Prometheus metric contains a line break in an identifier.";
        error!(
            message = reason,
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
        emit(ComponentEventsDropped::<UNINTENTIONAL> { count: 1, reason });
    }
}

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusKubernetesServiceDiscoveryTargetsDiscovered {
    pub count: usize,
}

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
impl InternalEvent for PrometheusKubernetesServiceDiscoveryTargetsDiscovered {
    fn emit(self) {
        debug!(
            message = "Prometheus Kubernetes service discovery found targets.",
            count = self.count,
        );
        vector_lib::gauge!(GaugeName::PrometheusKubernetesServiceDiscoveryTargetsDiscovered)
            .set(LossyF64(self.count));
    }
}

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusKubernetesServiceDiscoveryAnnotationParseError<'a> {
    pub pod: &'a str,
    pub namespace: &'a str,
    pub error: &'a str,
}

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
impl InternalEvent for PrometheusKubernetesServiceDiscoveryAnnotationParseError<'_> {
    fn emit(self) {
        error!(
            message = "Failed to parse prometheus.io annotations on pod.",
            pod = %self.pod,
            namespace = %self.namespace,
            error = %self.error,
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

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusKubernetesServiceDiscoveryWatcherError<'a> {
    pub error: &'a kube::runtime::watcher::Error,
}

#[cfg(all(feature = "sources-prometheus_scrape", feature = "kubernetes"))]
impl InternalEvent for PrometheusKubernetesServiceDiscoveryWatcherError<'_> {
    fn emit(self) {
        error!(
            message = "Kubernetes Pod watcher received an error. Retrying.",
            error = %self.error,
            error_type = error_type::REQUEST_FAILED,
            stage = error_stage::RECEIVING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::REQUEST_FAILED,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

#[cfg(feature = "sources-prometheus_scrape")]
registered_event! {
    PrometheusHttpDiscoveryRefreshed {
        group: usize,
    } => {
        group: usize = self.group,
        refreshes: metrics::Counter = counter!(
            CounterName::PrometheusHttpDiscoveryRefreshesTotal, "group" => self.group.to_string()
        ),
        targets: metrics::Gauge = {
            let gauge = vector_lib::gauge!(
                GaugeName::PrometheusHttpDiscoveryTargets, "group" => self.group.to_string()
            );
            // A reload can reuse this group index with a new, empty snapshot.
            gauge.set(0.0);
            gauge
        },
    }

    fn emit(&self, count: Count) {
        debug!(
            message = "Refreshed Prometheus HTTP discovery targets.",
            group = self.group,
            count = count.0
        );
        self.refreshes.increment(1);
        self.targets.set(LossyF64(count.0));
    }
}

#[cfg(feature = "sources-prometheus_scrape")]
// Only fixed descriptions and numeric status codes may reach discovery logs.
#[derive(Debug, snafu::Snafu)]
pub(crate) enum HttpDiscoveryFailure {
    #[snafu(display("{reason}"))]
    Request { reason: &'static str },
    #[snafu(display("expected HTTP 200, received {status}"))]
    Status { status: http::StatusCode },
    #[snafu(display("{reason}"))]
    InvalidResponse { reason: &'static str },
}

#[cfg(feature = "sources-prometheus_scrape")]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct PrometheusHttpDiscoveryError {
    pub group: usize,
    pub error: HttpDiscoveryFailure,
}

#[cfg(feature = "sources-prometheus_scrape")]
impl InternalEvent for PrometheusHttpDiscoveryError {
    fn emit(self) {
        match self.error {
            HttpDiscoveryFailure::InvalidResponse { .. } => {
                error!(
                    message = "Invalid Prometheus HTTP discovery response. Keeping the previous targets.",
                    group = self.group,
                    error = %self.error,
                    error_type = error_type::PARSER_FAILED,
                    stage = error_stage::PROCESSING,
                    internal_log_rate_limit = true,
                );
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_type" => error_type::PARSER_FAILED,
                    "stage" => error_stage::PROCESSING,
                    "group" => self.group.to_string(),
                )
            }
            HttpDiscoveryFailure::Request { .. } | HttpDiscoveryFailure::Status { .. } => {
                error!(
                    message = "Prometheus HTTP discovery request failed. Keeping the previous targets.",
                    group = self.group,
                    error = %self.error,
                    error_type = error_type::REQUEST_FAILED,
                    stage = error_stage::RECEIVING,
                    internal_log_rate_limit = true,
                );
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_type" => error_type::REQUEST_FAILED,
                    "stage" => error_stage::RECEIVING,
                    "group" => self.group.to_string(),
                )
            }
        }
        .increment(1);
    }
}
