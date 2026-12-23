use std::{
    convert::Infallible,
    error::Error as _,
    fmt,
    mem::{Discriminant, discriminant},
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use bytes::BytesMut;
use futures::{StreamExt, TryFutureExt, future::BoxFuture, stream::BoxStream};
use http::{StatusCode, Uri, uri::Scheme};
use hyper_util::client::legacy::Builder;
use prost::Message;
use snafu::Snafu;
use tokio_util::codec::Encoder;
use tonic::{Code, body::Body as TonicBody, codec::CompressionEncoding};
use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
};
use tonic_types::StatusExt;
use tower::{Service, ServiceBuilder, ServiceExt as _};
use vector_http::{CpuTimedExecutor, GrpcTransport, Http2Client, HttpError};
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    codecs::encoding::format::OtlpSerializer,
    config::telemetry,
    configurable::configurable_component,
    internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit},
    opentelemetry::{
        logs::{LogsRequestBuilder, ResourceLog},
        metrics::metric_event_to_export_request,
        proto::{
            RESOURCE_LOGS_JSON_FIELD, RESOURCE_METRICS_JSON_FIELD, RESOURCE_SPANS_JSON_FIELD,
            collector::{
                logs::v1::{ExportLogsServiceRequest, logs_service_client::LogsServiceClient},
                metrics::v1::{
                    ExportMetricsServiceRequest, metrics_service_client::MetricsServiceClient,
                },
                trace::v1::{ExportTraceServiceRequest, trace_service_client::TraceServiceClient},
            },
        },
    },
    partition::{PartitionDecision, Partitioner},
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    sink::PreparationError,
    stream::{BatcherSettings, DriverResponse, batcher::data::BatchReduce},
};
use vrl::event_path;

use crate::{
    config::{AcknowledgementsConfig, SinkContext, SinkHealthcheckOptions},
    event::{Event, EventFinalizers, EventStatus, Finalizable},
    internal_events::{EndpointBytesSent, LargeEventDroppedError, SinkRequestBuildError},
    sinks::{
        Healthcheck, HealthcheckError, VectorSink,
        util::{
            BatchConfig, Compression, HttpEndpoint, ServiceBuilderExt, SinkBatchSettings,
            SinkBuilderExt, StreamSink, buffer::compression::CompressionLevel, http::RequestConfig,
            retries::RetryLogic, uri::has_scheme,
        },
    },
    template::{ConfinedTemplate, ConfinedUriTemplate, ConfinementConfig, UriTemplate},
    tls::{MaybeTlsSettings, TlsConfig},
};

type MetadataHeader = (
    tonic::metadata::AsciiMetadataKey,
    tonic::metadata::AsciiMetadataValue,
);

#[derive(Clone, Copy, Debug, Default)]
struct GrpcBatchSettings;

impl SinkBatchSettings for GrpcBatchSettings {
    const MAX_EVENTS: Option<usize> = Some(1000);
    // The stock OpenTelemetry Collector accepts up to 4 MiB per gRPC message.
    const MAX_BYTES: Option<usize> = Some(4 * 1024 * 1024);
    const TIMEOUT_SECS: f64 = 1.0;
}

/// Settings for OTLP/gRPC log, metric, and trace exports.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct GrpcSinkConfig {
    /// The collector URI. A missing scheme defaults to HTTP, or HTTPS when TLS is configured.
    ///
    /// Events with different rendered destinations or metadata are sent in separate requests.
    #[configurable(metadata(docs::examples = "http://localhost:4317"))]
    uri: UriTemplate,

    /// gRPC supports `none`, `gzip`, and `zstd` at their default compression levels.
    #[serde(default)]
    compression: Compression,

    /// Batching limits per signal and destination. The byte limit applies to the uncompressed
    /// Protobuf request. An individual event larger than the limit is rejected.
    #[serde(default)]
    batch: BatchConfig<GrpcBatchSettings>,

    /// Request settings. Headers are sent as gRPC metadata, including `authorization`.
    /// A collector's retry delay sets the minimum wait before retrying.
    #[serde(default)]
    request: RequestConfig,

    tls: Option<TlsConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub(super) acknowledgements: AcknowledgementsConfig,

    #[serde(flatten)]
    pub(super) confinement: ConfinementConfig,
}

/// Retained validation state for the gRPC transport.
#[derive(Clone)]
pub struct ValidatedGrpc {
    tls_configured: bool,
    compression: Option<CompressionEncoding>,
    uri_template: ConfinedUriTemplate,
    static_uri: Option<Uri>,
    static_headers: Arc<[MetadataHeader]>,
    dynamic_headers: Vec<(tonic::metadata::AsciiMetadataKey, ConfinedTemplate)>,
    batch_settings: BatcherSettings,
}

impl GrpcSinkConfig {
    fn uri_with_default_scheme(&self) -> crate::Result<UriTemplate> {
        let uri = self.uri.get_ref();
        if has_scheme(uri)
            || (self.uri.is_dynamic()
                && self
                    .confinement
                    .dangerously_allow_unconfined_template_resolution)
        {
            // Unconfined templates can render a complete URI, including its scheme.
            return Ok(self.uri.clone());
        }

        let scheme = grpc_default_scheme(self.tls.is_some());
        Ok(UriTemplate::try_from(format!("{scheme}://{uri}"))?)
    }

    pub(super) fn validate(&self) -> crate::Result<ValidatedGrpc> {
        let compression = match self.compression {
            Compression::None => None,
            Compression::Gzip(CompressionLevel::Default) => Some(CompressionEncoding::Gzip),
            Compression::Zstd(CompressionLevel::Default) => Some(CompressionEncoding::Zstd),
            _ => {
                return Err(
                    "gRPC compression supports only none, gzip, or zstd at the default level"
                        .into(),
                );
            }
        };
        if self.uri.is_empty() {
            return Err("gRPC URI must not be empty".into());
        }
        let uri_template = self.uri_with_default_scheme()?;
        let static_uri = if uri_template.is_dynamic() {
            None
        } else {
            Some(grpc_origin(
                &uri_template
                    .get_ref()
                    .parse()
                    .map_err(|e| format!("invalid URI for gRPC sink: {e}"))?,
                self.tls.is_some(),
            )?)
        };

        let (static_header_strings, dynamic_header_templates_raw) = self.request.split_headers();

        let mut static_grpc_headers = Vec::with_capacity(static_header_strings.len());
        for (k, v) in &static_header_strings {
            let k_lower = k.to_lowercase();
            let key = tonic::metadata::AsciiMetadataKey::from_bytes(k_lower.as_bytes())
                .map_err(|e| format!("invalid gRPC metadata key {k:?}: {e}"))?;
            let value = tonic::metadata::AsciiMetadataValue::try_from(v.as_str())
                .map_err(|e| format!("invalid gRPC metadata value for key {k:?}: {e}"))?;
            static_grpc_headers.push((key, value));
        }

        let mut dynamic_grpc_header_templates =
            Vec::with_capacity(dynamic_header_templates_raw.len());
        for (k, t) in dynamic_header_templates_raw {
            let k_lower = k.to_lowercase();
            let key = tonic::metadata::AsciiMetadataKey::from_bytes(k_lower.as_bytes())
                .map_err(|e| format!("invalid gRPC metadata key {k:?}: {e}"))?;
            let template = t.confine(&self.confinement, "opentelemetry", "request.headers")?;
            dynamic_grpc_header_templates.push((key, template));
        }

        Ok(ValidatedGrpc {
            tls_configured: self.tls.is_some(),
            compression,
            uri_template: uri_template.confine(&self.confinement, "opentelemetry", "uri")?,
            static_uri,
            static_headers: static_grpc_headers.into(),
            dynamic_headers: dynamic_grpc_header_templates,
            batch_settings: self.batch.validate()?.into_batcher_settings()?,
        })
    }

    pub(super) fn build(
        &self,
        validated: &ValidatedGrpc,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let static_uri = &validated.static_uri;
        // The connector supports both HTTP and HTTPS for templated destinations.
        let mut tls = self.tls.clone().unwrap_or_default();
        tls.alpn_protocols
            .get_or_insert_with(|| vec!["h2".to_owned()]);
        let tls = MaybeTlsSettings::tls_client(Some(&tls))?;

        let client = new_grpc_client(&tls, cx.proxy())?;
        // An explicit override can be checked with static metadata. The default check
        // requires a static destination and all headers to be available at startup.
        let healthcheck_uri = if !cx.healthcheck.enabled {
            None
        } else if let Some(override_uri) = &cx.healthcheck.uri {
            Some(grpc_origin(&override_uri.uri, validated.tls_configured)?)
        } else if !validated.dynamic_headers.is_empty() {
            warn!(
                "Skipping gRPC healthcheck: dynamic (templated) headers are configured and \
                 cannot be rendered at startup. Set a static `healthcheck.uri` override to \
                 re-enable the healthcheck."
            );
            None
        } else if static_uri.is_none() {
            warn!(
                "Skipping gRPC healthcheck: `uri` is a dynamic template and no static \
                 `healthcheck.uri` override is set. To enable healthchecking, use a static URI."
            );
            None
        } else {
            static_uri.clone()
        };
        let healthcheck = Box::pin(grpc_healthcheck(
            client.clone(),
            healthcheck_uri,
            Arc::clone(&validated.static_headers),
            cx.healthcheck,
        ));
        let service = OtlpGrpcService {
            client,
            compression: validated.compression,
            headers: Arc::clone(&validated.static_headers),
        };

        let request_settings = self.request.tower.into_settings();

        let service = ServiceBuilder::new()
            .settings(request_settings, OtlpGrpcRetryLogic)
            .service(service);

        let sink = OtlpGrpcSink {
            config: validated.clone(),
            service,
        };

        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

fn new_grpc_client(
    tls_settings: &MaybeTlsSettings,
    proxy_config: &crate::config::ProxyConfig,
) -> crate::Result<Http2Client<TonicBody>> {
    let mut builder = Builder::new(CpuTimedExecutor);
    builder.http2_max_header_list_size(vector_common::constants::HTTP2_MAX_HEADER_LIST_SIZE);
    Http2Client::new(tls_settings.clone(), proxy_config, builder)
}

const fn grpc_default_scheme(tls: bool) -> Scheme {
    if tls { Scheme::HTTPS } else { Scheme::HTTP }
}

fn parse_rendered_grpc_uri(rendered: &str, tls: bool) -> Result<Uri, http::uri::InvalidUri> {
    rendered.parse().or_else(|error| {
        if has_scheme(rendered) {
            return Err(error);
        }
        // http::Uri requires a scheme to parse a host and path together.
        let scheme = grpc_default_scheme(tls);
        format!("{scheme}://{rendered}").parse()
    })
}

/// Builds the origin tonic prepends to each RPC path, preserving a reverse proxy path prefix.
fn grpc_origin(uri: &Uri, tls: bool) -> crate::Result<Uri> {
    let mut parts = uri.clone().into_parts();
    parts.scheme.get_or_insert_with(|| grpc_default_scheme(tls));
    let prefix = uri.path().trim_end_matches('/');
    let path = if prefix.is_empty() { "/" } else { prefix };
    parts.path_and_query = Some(path.parse()?);
    Ok(HttpEndpoint::new(Uri::from_parts(parts)?)?.into_uri())
}

async fn grpc_healthcheck(
    client: Http2Client<TonicBody>,
    uri: Option<Uri>,
    headers: Arc<[MetadataHeader]>,
    options: SinkHealthcheckOptions,
) -> crate::Result<()> {
    if !options.enabled {
        return Ok(());
    }

    let Some(uri) = uri else {
        return Ok(());
    };

    // Tonic maps a bare HTTP 404 to UNIMPLEMENTED, which we accept for an optional health service.
    let transport = GrpcTransport(client).map_result(|result| -> Result<_, HttpError> {
        let response = result?;
        match response.status() {
            StatusCode::OK => Ok(response),
            status => Err(crate::Error::from(HealthcheckError::unexpected_status(status)).into()),
        }
    });
    let mut health_client = HealthClient::with_origin(transport, uri);

    let mut req = tonic::Request::new(HealthCheckRequest {
        service: String::new(),
    });
    req.set_timeout(options.timeout);
    for (key, value) in headers.iter() {
        req.metadata_mut().insert(key.clone(), value.clone());
    }

    match health_client.check(req).await {
        Ok(response) => {
            let status = response.into_inner().status;
            if status == ServingStatus::Serving as i32 {
                Ok(())
            } else {
                Err(format!("gRPC collector reported non-serving status: {status}").into())
            }
        }
        // Server is reachable but does not implement the health protocol; treat as healthy.
        Err(status) if status.code() == Code::Unimplemented => Ok(()),
        Err(status) => Err(Box::new(OtlpGrpcError::Request { source: status })),
    }
}

#[derive(Debug, Clone)]
struct OtlpGrpcRetryLogic;

impl RetryLogic for OtlpGrpcRetryLogic {
    type Error = OtlpGrpcError;
    type Request = OtlpGrpcRequest;
    type Response = OtlpGrpcResponse;

    fn is_retriable_error(&self, err: &Self::Error) -> bool {
        let OtlpGrpcError::Request { source } = err;
        // Tonic can wrap a local connection failure in a synthetic UNKNOWN status.
        if let Some(error) = std::iter::successors(source.source(), |&error| error.source())
            .find_map(|error| error.downcast_ref::<HttpError>())
        {
            return error.is_retriable();
        }
        // See the OTLP retry table at https://opentelemetry.io/docs/specs/otlp/#failures.
        match source.code() {
            Code::Cancelled
            | Code::DeadlineExceeded
            | Code::Aborted
            | Code::OutOfRange
            | Code::Unavailable
            | Code::DataLoss => true,
            // OTLP uses RetryInfo to distinguish recoverable throttling from permanent
            // failures such as oversized requests.
            Code::ResourceExhausted => source.get_details_retry_info().is_some(),
            _ => false,
        }
    }

    fn retry_delay(&self, error: &Self::Error) -> Option<Duration> {
        let OtlpGrpcError::Request { source } = error;
        source.get_details_retry_info()?.retry_delay
    }
}

#[derive(Snafu)]
enum OtlpGrpcError {
    #[snafu(display("{}", fmt::from_fn(|f| fmt_grpc_request_error(source, f, false))))]
    Request { source: tonic::Status },
}

impl fmt::Debug for OtlpGrpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Request { source } = self;
        fmt_grpc_request_error(source, formatter, true)
    }
}

fn fmt_grpc_request_error(
    status: &tonic::Status,
    formatter: &mut fmt::Formatter<'_>,
    debug: bool,
) -> fmt::Result {
    let handshake_error = std::iter::successors(status.source(), |&error| error.source())
        .filter_map(|error| error.downcast_ref::<hyper_util::client::legacy::Error>())
        .filter(|error| error.is_connect())
        .filter_map(std::error::Error::source)
        .find(|error| {
            error.is::<openssl::ssl::Error>()
                || error
                    .source()
                    .is_some_and(<dyn std::error::Error>::is::<openssl::ssl::Error>)
        });

    // The connector can attach the certificate verification reason to the SSL error.
    if let Some(error) = handshake_error {
        write!(
            formatter,
            "gRPC request failed: TLS handshake failed: {error}"
        )
    } else if debug {
        formatter
            .debug_struct("Request")
            .field("source", status)
            .finish()
    } else {
        write!(formatter, "gRPC request failed: {status}")
    }
}

/// An event or assembled export with its destination and delivery metadata.
#[derive(Clone)]
struct GrpcRequest<Logs> {
    signal: OtlpSignal<Logs>,
    uri: Uri,
    /// Per-event rendered values for dynamic (templated) metadata headers.
    dynamic_headers: Vec<MetadataHeader>,
    finalizers: EventFinalizers,
    metadata: RequestMetadata,
}

type PreparedEvent = GrpcRequest<PreparedLog>;

/// A single-signal export. Logs and metrics can be retried independently.
type OtlpGrpcRequest = GrpcRequest<ExportLogsServiceRequest>;

impl<Logs> Finalizable for GrpcRequest<Logs> {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.finalizers.take_finalizers()
    }
}

impl MetaDescriptive for OtlpGrpcRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

struct OtlpGrpcResponse {
    events_byte_size: GroupedCountByteSize,
    /// True when the collector returned a partial-success response with one or more rejected
    /// records. The entire batch is marked `Rejected` so that upstream sources are notified of
    /// data loss. This may cause the accepted portion to be re-sent if the source retries, but
    /// silent data loss is worse than potential duplication.
    had_partial_success: bool,
}

impl DriverResponse for OtlpGrpcResponse {
    fn event_status(&self) -> EventStatus {
        if self.had_partial_success {
            EventStatus::Rejected
        } else {
            EventStatus::Delivered
        }
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }
}

#[derive(Clone)]
struct OtlpGrpcService {
    client: Http2Client<TonicBody>,
    compression: Option<CompressionEncoding>,
    headers: Arc<[MetadataHeader]>,
}

impl Service<OtlpGrpcRequest> for OtlpGrpcService {
    type Response = OtlpGrpcResponse;
    type Error = crate::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: OtlpGrpcRequest) -> Self::Future {
        let (protocol, endpoint) = crate::sinks::util::uri::protocol_endpoint(req.uri.clone());
        let transport = GrpcTransport(self.client.clone());
        let compression = self.compression;
        let byte_size = req.metadata.request_encoded_size();
        let events_byte_size = req.metadata.into_events_estimated_json_encoded_byte_size();
        let mut rpc = tonic::Request::new(());
        for (key, value) in self.headers.iter().chain(&req.dynamic_headers) {
            rpc.metadata_mut().insert(key.clone(), value.clone());
        }

        let future = async move {
            let had_partial_success = match req.signal {
                OtlpSignal::Logs(payload) => {
                    let mut client = LogsServiceClient::with_origin(transport, req.uri);
                    if let Some(encoding) = compression {
                        client = client.send_compressed(encoding).accept_compressed(encoding);
                    }
                    client.export(rpc.map(|()| payload)).await.map(|response| {
                        response.into_inner().partial_success.is_some_and(|ps| {
                            report_partial_success(
                                ps.rejected_log_records,
                                &ps.error_message,
                                "logs",
                            )
                        })
                    })
                }
                OtlpSignal::Metrics(payload) => {
                    let mut client = MetricsServiceClient::with_origin(transport, req.uri);
                    if let Some(encoding) = compression {
                        client = client.send_compressed(encoding).accept_compressed(encoding);
                    }
                    client.export(rpc.map(|()| payload)).await.map(|response| {
                        response.into_inner().partial_success.is_some_and(|ps| {
                            report_partial_success(
                                ps.rejected_data_points,
                                &ps.error_message,
                                "metrics",
                            )
                        })
                    })
                }
                OtlpSignal::Traces(payload) => {
                    let mut client = TraceServiceClient::with_origin(transport, req.uri);
                    if let Some(encoding) = compression {
                        client = client.send_compressed(encoding).accept_compressed(encoding);
                    }
                    client.export(rpc.map(|()| payload)).await.map(|response| {
                        response.into_inner().partial_success.is_some_and(|ps| {
                            report_partial_success(ps.rejected_spans, &ps.error_message, "traces")
                        })
                    })
                }
            }
            .map_err(|source| OtlpGrpcError::Request { source })?;

            emit(EndpointBytesSent {
                byte_size,
                protocol: &protocol,
                endpoint: &endpoint,
            });

            Ok(OtlpGrpcResponse {
                events_byte_size,
                had_partial_success,
            })
        };

        Box::pin(future.map_err(|err: OtlpGrpcError| -> crate::Error { Box::new(err) }))
    }
}

fn report_partial_success(rejected: i64, error_message: &str, signal: &str) -> bool {
    if rejected > 0 {
        warn!(
            rejected,
            error_message, signal, "OTLP collector rejected records."
        );
    } else if !error_message.is_empty() {
        warn!(
            error_message,
            signal, "OTLP collector accepted the request with a warning."
        );
    }
    rejected > 0
}

/// Requests can share a batch only if they use the same RPC, URI and metadata.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct BatchPartitionKey {
    signal: Discriminant<PreparedSignal>,
    uri: Uri,
    headers: Vec<MetadataHeader>,
}

struct GrpcPartitioner;

impl Partitioner for GrpcPartitioner {
    type Item = PreparedEvent;
    type Key = BatchPartitionKey;
    type Error = Infallible;

    fn partition(
        &self,
        event: &PreparedEvent,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        Ok(PartitionDecision::Route(BatchPartitionKey {
            signal: discriminant(&event.signal),
            uri: event.uri.clone(),
            headers: event.dynamic_headers.clone(),
        }))
    }
}

impl PreparedEvent {
    const fn encoded_len(&self) -> usize {
        self.metadata.request_encoded_size()
    }
}

#[derive(Clone)]
enum OtlpSignal<Logs> {
    Logs(Logs),
    Metrics(ExportMetricsServiceRequest),
    Traces(ExportTraceServiceRequest),
}

type PreparedSignal = OtlpSignal<PreparedLog>;

#[expect(
    clippy::large_enum_variant,
    reason = "the batcher reduces prepared events as they arrive, so keep native logs inline to avoid boxing each record"
)]
enum PreparedLog {
    Native(ResourceLog),
    Envelope(ExportLogsServiceRequest),
}

impl PreparedSignal {
    fn encoded_len(&self) -> usize {
        match self {
            Self::Logs(PreparedLog::Native(log)) => log.export_encoded_len(),
            Self::Logs(PreparedLog::Envelope(request)) => request.encoded_len(),
            Self::Metrics(request) => request.encoded_len(),
            Self::Traces(request) => request.encoded_len(),
        }
    }
}

#[derive(Default)]
struct GrpcBatch {
    logs: LogsRequestBuilder,
    metrics: Option<ExportMetricsServiceRequest>,
    traces: Option<ExportTraceServiceRequest>,
    finalizers: EventFinalizers,
    metadata: Option<RequestMetadata>,
    grouped: bool,
}

impl GrpcBatch {
    fn push(&mut self, event: PreparedEvent) {
        match event.signal {
            OtlpSignal::Logs(PreparedLog::Native(log)) => self.grouped |= self.logs.push_log(log),
            OtlpSignal::Logs(PreparedLog::Envelope(request)) => self.logs.append_envelope(request),
            OtlpSignal::Metrics(request) => {
                if let Some(metrics) = &mut self.metrics {
                    metrics.resource_metrics.extend(request.resource_metrics);
                } else {
                    self.metrics = Some(request);
                }
            }
            OtlpSignal::Traces(request) => {
                if let Some(traces) = &mut self.traces {
                    traces.resource_spans.extend(request.resource_spans);
                } else {
                    self.traces = Some(request);
                }
            }
        }
        self.metadata = Some(match self.metadata.take() {
            Some(metadata) => metadata + &event.metadata,
            None => event.metadata,
        });
        self.finalizers.merge(event.finalizers);
    }

    fn into_request(self, key: BatchPartitionKey) -> Option<OtlpGrpcRequest> {
        let mut metadata = self.metadata?;
        let signal = if let Some(metrics) = self.metrics {
            OtlpSignal::Metrics(metrics)
        } else if let Some(traces) = self.traces {
            OtlpSignal::Traces(traces)
        } else {
            let logs = self.logs.finish();
            if self.grouped {
                let size = logs.encoded_len();
                debug_assert!(size <= metadata.request_encoded_size());
                metadata = RequestMetadata::new(
                    metadata.event_count(),
                    metadata.events_byte_size(),
                    size,
                    size,
                    metadata.into_events_estimated_json_encoded_byte_size(),
                );
            }
            OtlpSignal::Logs(logs)
        };
        Some(OtlpGrpcRequest {
            signal,
            uri: key.uri,
            dynamic_headers: key.headers,
            finalizers: self.finalizers,
            metadata,
        })
    }
}

impl ValidatedGrpc {
    fn render_target(&self, event: &Event) -> crate::Result<(Uri, Vec<MetadataHeader>)> {
        let uri = if let Some(uri) = &self.static_uri {
            uri.clone()
        } else {
            let rendered = self
                .uri_template
                .render_string(event)
                .map_err(|error| format!("failed to render gRPC URI: {error}"))?;
            let uri = parse_rendered_grpc_uri(&rendered, self.tls_configured)?;
            grpc_origin(&uri, self.tls_configured)?
        };
        let mut headers = Vec::with_capacity(self.dynamic_headers.len());
        for (key, template) in &self.dynamic_headers {
            let rendered = template
                .render_string(event)
                .map_err(|error| format!("failed to render gRPC metadata for {key}: {error}"))?;
            let value = tonic::metadata::AsciiMetadataValue::try_from(rendered.as_str())
                .map_err(|error| format!("invalid gRPC metadata for {key}: {error}"))?;
            headers.push((key.clone(), value));
        }
        Ok((uri, headers))
    }
}

struct OtlpGrpcSink<S> {
    service: S,
    config: ValidatedGrpc,
}

#[async_trait]
impl<S> StreamSink<Event> for OtlpGrpcSink<S>
where
    S: Service<OtlpGrpcRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let mut serializer = OtlpSerializer::new().map_err(|e| {
            error!("Failed to create OTLP serializer: {}", e);
        })?;

        let config = self.config;
        let batch_settings = config.batch_settings;
        input
            .filter_map(move |mut event| {
                let (uri, dynamic_headers) = match config.render_target(&event) {
                    Ok(target) => target,
                    Err(error) => return reject_event(event.take_finalizers(), error),
                };
                let mut json_byte_size = telemetry().create_request_count_byte_size();
                json_byte_size.add_event(&event, event.estimated_json_encoded_size_of());
                let byte_size = event.size_of();
                let finalizers = event.take_finalizers();
                let signal = match encode_event(&mut serializer, event) {
                    Ok(signal) => signal,
                    Err(error) => return reject_event(finalizers, error),
                };
                let encoded_len = signal.encoded_len();
                if encoded_len > batch_settings.size_limit {
                    finalizers.update_status(EventStatus::Rejected);
                    emit(LargeEventDroppedError {
                        length: encoded_len,
                        max_length: batch_settings.size_limit,
                    });
                    return futures::future::ready(None);
                }
                futures::future::ready(Some(PreparedEvent {
                    signal,
                    uri,
                    dynamic_headers,
                    finalizers,
                    metadata: RequestMetadata::new(
                        1,
                        byte_size,
                        encoded_len,
                        encoded_len,
                        json_byte_size,
                    ),
                }))
            })
            // The sum of the ungrouped encoded lengths bounds the size of the assembled request.
            .batched_partitioned(GrpcPartitioner, batch_settings.timeout, move |_| {
                batch_settings.as_reducer_config(
                    PreparedEvent::encoded_len,
                    BatchReduce::new(GrpcBatch::push),
                )
            })
            .unwrap_infallible()
            .filter_map(|(key, batch)| futures::future::ready(batch.into_request(key)))
            .into_driver(self.service)
            .run()
            .await
    }
}

/// Prepare the event for batching. OTLP-shaped events use the same field precedence as the codec.
fn encode_event(
    serializer: &mut OtlpSerializer,
    event: Event,
) -> Result<PreparedSignal, vector_common::Error> {
    let mut buf = BytesMut::new();
    match event {
        Event::Log(log) if log.contains(event_path!(RESOURCE_LOGS_JSON_FIELD)) => {
            serializer.encode(Event::Log(log), &mut buf)?;
            let request = ExportLogsServiceRequest::decode(buf)?;
            Ok(OtlpSignal::Logs(PreparedLog::Envelope(request)))
        }
        Event::Log(log) if log.contains(event_path!(RESOURCE_METRICS_JSON_FIELD)) => {
            serialize_request(serializer, Event::Log(log)).map(OtlpSignal::Metrics)
        }
        Event::Log(log) if log.contains(event_path!(RESOURCE_SPANS_JSON_FIELD)) => {
            serialize_request(serializer, Event::Log(log)).map(OtlpSignal::Traces)
        }
        Event::Log(log) => Ok(OtlpSignal::Logs(PreparedLog::Native(
            ResourceLog::from_log_event(log),
        ))),
        Event::Trace(trace) => {
            serialize_request(serializer, Event::Trace(trace)).map(OtlpSignal::Traces)
        }
        Event::Metric(metric) => metric_event_to_export_request(metric).map(OtlpSignal::Metrics),
    }
}

/// Encode one OTLP-shaped event into its export request.
fn serialize_request<Request>(
    serializer: &mut OtlpSerializer,
    event: Event,
) -> Result<Request, vector_common::Error>
where
    Request: Message + Default,
{
    let mut buf = BytesMut::new();
    serializer.encode(event, &mut buf)?;
    Ok(Request::decode(buf)?)
}

/// Drop an event that could not be prepared for export.
///
/// Marks `finalizers` as [`EventStatus::Rejected`] so that upstream sources are
/// notified of the failure, then emits [`SinkRequestBuildError`] and
/// [`ComponentEventsDropped`]. Returns a ready future resolving to `None` so
/// the caller can use `return reject_event(...)` directly inside a `filter_map`
/// closure.
fn reject_event(
    finalizers: EventFinalizers,
    reason: impl fmt::Display,
) -> futures::future::Ready<Option<PreparedEvent>> {
    let reason = reason.to_string();
    finalizers.update_status(EventStatus::Rejected);
    emit(SinkRequestBuildError { error: &reason });
    emit(ComponentEventsDropped::<UNINTENTIONAL> {
        count: 1,
        reason: &reason,
    });
    drop(finalizers);
    futures::future::ready(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    use bytes::Bytes;
    use serde_json::json;
    use tokio::{net::TcpListener, sync::mpsc};
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;
    use tonic_types::ErrorDetails;
    use tracing::instrument::WithSubscriber as _;
    use vector_lib::{
        codecs::{
            decoding::format::{Deserializer as _, OtlpDeserializer},
            encoding::{Encoder as EventEncoder, Framer, FramingConfig, SerializerConfig},
        },
        config::LogNamespace,
        event::{BatchNotifier, BatchStatus, LogEvent, Metric, MetricKind, MetricValue},
        opentelemetry::proto::{
            collector::logs::v1::{
                ExportLogsPartialSuccess, ExportLogsServiceResponse,
                logs_service_server::{LogsService, LogsServiceServer},
            },
            trace::v1::{ResourceSpans, ScopeSpans, Span},
        },
    };

    use super::super::OpenTelemetryConfig;
    use crate::config::SinkConfig as _;

    #[test]
    fn grpc_origin_defaults_to_http() {
        let uri = grpc_origin(&"localhost:4317".parse().unwrap(), false).unwrap();
        assert_eq!(uri.scheme_str(), Some("http"));
    }

    #[test]
    fn grpc_origin_defaults_to_https_with_tls() {
        let uri = grpc_origin(&"localhost:4317".parse().unwrap(), true).unwrap();
        assert_eq!(uri.scheme_str(), Some("https"));
    }

    #[test]
    fn defaults_scheme_for_rendered_uri_with_path() {
        for (rendered, tls, expected) in [
            ("localhost:4317/acme", false, "http://localhost:4317/acme"),
            ("localhost:4317/acme", true, "https://localhost:4317/acme"),
            (
                "http://localhost:4317/acme",
                true,
                "http://localhost:4317/acme",
            ),
            (
                "https://localhost:4317/acme",
                false,
                "https://localhost:4317/acme",
            ),
        ] {
            let parsed = parse_rendered_grpc_uri(rendered, tls).unwrap();
            let origin = grpc_origin(&parsed, tls).unwrap();
            assert_eq!(origin, expected);
        }
    }

    #[test]
    fn validates_schemeless_uri_with_default_confinement() {
        for (tls, scheme) in [(None, "http"), (Some(TlsConfig::default()), "https")] {
            let config = GrpcSinkConfig {
                uri: UriTemplate::try_from("localhost:4317/otlp").unwrap(),
                compression: Compression::None,
                acknowledgements: AcknowledgementsConfig::default(),
                batch: BatchConfig::default(),
                request: RequestConfig::default(),
                tls,
                confinement: ConfinementConfig::default(),
            };
            let validated = config.validate().unwrap();
            assert_eq!(
                validated.static_uri.unwrap().to_string(),
                format!("{scheme}://localhost:4317/otlp")
            );
        }
    }

    #[tokio::test]
    async fn healthcheck_distinguishes_http_404_from_grpc_unimplemented() {
        let uri = crate::test_util::http::spawn_blackhole_http_server(|request| async move {
            Ok(if request.uri().path() == "/grpc.health.v1.Health/Check" {
                tonic::Status::unimplemented("health service unavailable").into_http()
            } else {
                http::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(http_body_util::Full::default())
                    .unwrap()
            })
        })
        .await;
        let client = new_grpc_client(
            &MaybeTlsSettings::Raw(()),
            &crate::config::ProxyConfig::default(),
        )
        .unwrap();
        let check = |uri| {
            grpc_healthcheck(
                client.clone(),
                Some(uri),
                Arc::default(),
                SinkHealthcheckOptions::default(),
            )
        };

        let missing = format!("{uri}missing").parse().unwrap();
        let error = check(missing).await.unwrap_err();
        assert!(error.to_string().contains("404 Not Found"), "{error}");
        check(uri).await.unwrap();
    }

    #[tokio::test]
    async fn healthcheck_explains_tls_certificate_failure() {
        let server_tls = MaybeTlsSettings::from_config(
            Some(&crate::tls::TlsEnableableConfig::test_config()),
            true,
        )
        .unwrap();
        let mut listener = server_tls
            .bind(&"127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let uri = format!("https://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();

        let unrelated_ca = TlsConfig {
            ca_file: Some("tests/integration/http-client/data/certs/invalid-ca-cert.pem".into()),
            ..TlsConfig::default()
        };
        let client_tls = MaybeTlsSettings::tls_client(Some(&unrelated_ca)).unwrap();
        let client = new_grpc_client(&client_tls, &crate::config::ProxyConfig::default()).unwrap();
        let healthcheck = grpc_healthcheck(
            client,
            Some(uri),
            Arc::default(),
            SinkHealthcheckOptions::default(),
        );
        let accept = async {
            let mut stream = listener.accept().await.unwrap();
            stream
                .handshake()
                .await
                .expect_err("client should reject the certificate");
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(healthcheck, accept)
        })
        .await
        .expect("TLS handshake should finish");
        let error = result.expect_err("healthcheck should fail");
        let message = error.to_string();
        assert!(
            message.starts_with("gRPC request failed: TLS handshake failed:")
                && message.ends_with("certificate in certificate chain"),
            "unexpected error message: {message}"
        );
        assert_eq!(format!("{error:?}"), message);
    }

    struct PartialSuccessCollector {
        response: ExportLogsPartialSuccess,
        exports: mpsc::UnboundedSender<usize>,
    }

    #[async_trait]
    impl LogsService for PartialSuccessCollector {
        async fn export(
            &self,
            request: tonic::Request<ExportLogsServiceRequest>,
        ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
            let record_count = request
                .into_inner()
                .resource_logs
                .into_iter()
                .flat_map(|resource| resource.scope_logs)
                .map(|scope| scope.log_records.len())
                .sum();
            self.exports.send(record_count).unwrap();
            Ok(tonic::Response::new(ExportLogsServiceResponse {
                partial_success: Some(self.response.clone()),
            }))
        }
    }

    #[tokio::test]
    async fn handles_partial_success_without_retrying_exports() {
        for (rejected, expected_status, expected_warning) in [
            (1, BatchStatus::Rejected, "OTLP collector rejected records."),
            (
                0,
                BatchStatus::Delivered,
                "OTLP collector accepted the request with a warning.",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (exports, mut received_exports) = mpsc::unbounded_channel();
            let collector = PartialSuccessCollector {
                response: ExportLogsPartialSuccess {
                    rejected_log_records: rejected,
                    error_message: "mock collector detail".to_owned(),
                },
                exports,
            };
            let server = tokio::spawn(
                Server::builder()
                    .add_service(LogsServiceServer::new(collector))
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            let config: OpenTelemetryConfig = serde_yaml::from_str(&format!(
                "protocol: grpc\nuri: http://{address}\nbatch:\n  max_events: 2\nrequest:\n  retry_attempts: 1\n"
            )).unwrap();
            let (sink, _) = config.build(SinkContext::default()).await.unwrap();
            let event = |message| {
                let (batch, receiver) = BatchNotifier::new_with_receiver();
                (
                    Event::Log(LogEvent::from(message).with_batch_notifier(&batch)),
                    receiver,
                )
            };
            let (first, mut first_status) = event("first log");
            let (second, mut second_status) = event("second log");

            let logs = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(logs.reopen().unwrap())
                .with_max_level(tracing::Level::WARN)
                .finish();
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                sink.run_events([first, second]).with_subscriber(subscriber),
            )
            .await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            result.expect("sink should finish").unwrap();

            assert_eq!(received_exports.try_recv(), Ok(2));
            assert!(received_exports.try_recv().is_err(), "batch was retried");
            assert_eq!(first_status.try_recv(), Ok(expected_status));
            assert_eq!(second_status.try_recv(), Ok(expected_status));
            let logs = std::fs::read_to_string(logs.path()).unwrap();
            assert!(logs.contains(expected_warning), "{logs}");
            assert!(logs.contains("mock collector detail"), "{logs}");
            if rejected > 0 {
                assert!(logs.contains("rejected=1"), "{logs}");
            }
        }
    }

    #[test]
    fn matches_otlp_grpc_retry_statuses() {
        for (code, retryable) in [
            (Code::Cancelled, true),
            (Code::Unknown, false),
            (Code::InvalidArgument, false),
            (Code::DeadlineExceeded, true),
            (Code::NotFound, false),
            (Code::AlreadyExists, false),
            (Code::PermissionDenied, false),
            (Code::Unauthenticated, false),
            (Code::FailedPrecondition, false),
            (Code::Aborted, true),
            (Code::OutOfRange, true),
            (Code::Unimplemented, false),
            (Code::Internal, false),
            (Code::Unavailable, true),
            (Code::DataLoss, true),
        ] {
            let error = OtlpGrpcError::Request {
                source: tonic::Status::new(code, "export failed"),
            };
            assert_eq!(
                OtlpGrpcRetryLogic.is_retriable_error(&error),
                retryable,
                "{code:?}"
            );
        }
    }

    #[test]
    fn retries_local_connection_errors() {
        let error = HttpError::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        let source = tonic::Status::from_error(Box::new(error));
        assert_eq!(source.code(), Code::Unknown);
        assert!(OtlpGrpcRetryLogic.is_retriable_error(&OtlpGrpcError::Request { source }));
    }

    #[test]
    fn resource_exhausted_requires_retry_info() {
        let with_retry_info = tonic::Status::with_error_details(
            Code::ResourceExhausted,
            "Try again",
            ErrorDetails::with_retry_info(Some(Duration::from_secs(1))),
        );
        let without_retry_info = tonic::Status::resource_exhausted("Message too large");
        assert!(
            OtlpGrpcRetryLogic.is_retriable_error(&OtlpGrpcError::Request {
                source: with_retry_info,
            })
        );
        assert!(
            !OtlpGrpcRetryLogic.is_retriable_error(&OtlpGrpcError::Request {
                source: without_retry_info,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_after_the_collector_delay_and_local_backoff() {
        use crate::sinks::util::retries::{FibonacciRetryPolicy, JitterMode};
        use tower::retry::Policy;

        for (hint, expected) in [(8, 8), (1, 2)] {
            let local = Duration::from_secs(2);
            let mut policy =
                FibonacciRetryPolicy::new(1, local, local, OtlpGrpcRetryLogic, JitterMode::None);
            let mut request = OtlpGrpcRequest {
                signal: OtlpSignal::Logs(ExportLogsServiceRequest::default()),
                uri: "http://localhost:4317".parse().unwrap(),
                dynamic_headers: Vec::new(),
                metadata: RequestMetadata::default(),
                finalizers: EventFinalizers::default(),
            };
            let error = OtlpGrpcError::Request {
                source: tonic::Status::with_error_details(
                    Code::ResourceExhausted,
                    "throttled",
                    ErrorDetails::with_retry_info(Some(Duration::from_secs(hint))),
                ),
            };
            let now = tokio::time::Instant::now();
            policy
                .retry(&mut request, &mut Err(Box::new(error)))
                .unwrap()
                .await;
            assert_eq!(now.elapsed(), Duration::from_secs(expected));
        }
    }

    #[tokio::test]
    async fn batches_by_encoded_size_and_rejects_only_oversized_events() {
        let config: GrpcSinkConfig =
            serde_yaml::from_str("uri: http://localhost:4317\nbatch: {timeout_secs: 60}").unwrap();
        let validated = config.validate().unwrap();
        let max_bytes = 4 * 1024 * 1024;
        assert_eq!(validated.batch_settings.size_limit, max_bytes);

        let (sent, mut batches) = mpsc::unbounded_channel();
        let service = tower::service_fn(move |req: OtlpGrpcRequest| {
            let count = req.metadata.event_count();
            let (is_log_batch, size) = match req.signal {
                OtlpSignal::Logs(request) => {
                    let [resource] = request.resource_logs.as_slice() else {
                        panic!("expected one resource group for the native logs");
                    };
                    let [scope] = resource.scope_logs.as_slice() else {
                        panic!("expected one instrumentation scope");
                    };
                    assert_eq!(scope.log_records.len(), count);
                    (true, request.encoded_len())
                }
                OtlpSignal::Metrics(request) => (false, request.encoded_len()),
                OtlpSignal::Traces(request) => (false, request.encoded_len()),
            };
            assert!(size <= max_bytes);
            assert_eq!(req.metadata.request_encoded_size(), size);
            sent.send((is_log_batch, count)).unwrap();
            futures::future::ready(Ok::<_, crate::Error>(OtlpGrpcResponse {
                events_byte_size: req.metadata.into_events_estimated_json_encoded_byte_size(),
                had_partial_success: false,
            }))
        });
        let sink = OtlpGrpcSink {
            config: validated,
            service,
        };
        let (notifier, rejected) = BatchNotifier::new_with_receiver();
        let oversized =
            Event::Log(LogEvent::from("x".repeat(max_bytes)).with_batch_notifier(&notifier));
        drop(notifier);
        let metric = Event::Metric(Metric::new(
            "requests",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        ));
        let log = Event::Log(LogEvent::from("x".repeat(5 * 1024)));
        let input = std::iter::repeat_n(log.clone(), 500)
            .chain([oversized, metric])
            .chain(std::iter::repeat_n(log, 500));
        Box::new(sink)
            .run(Box::pin(futures::stream::iter(input)))
            .await
            .unwrap();
        assert_eq!(rejected.await, BatchStatus::Rejected);
        let mut log_batches = Vec::new();
        let mut metric_batches = Vec::new();
        while let Some((is_log, count)) = batches.recv().await {
            if is_log {
                log_batches.push(count);
            } else {
                metric_batches.push(count);
            }
        }
        assert_eq!(log_batches.len(), 2);
        assert_eq!(log_batches.iter().sum::<usize>(), 1000);
        assert_eq!(metric_batches, [1]);
    }

    #[tokio::test]
    async fn groups_native_logs_like_http_across_the_same_batch() {
        let config: GrpcSinkConfig = serde_yaml::from_str("uri: http://localhost:4317").unwrap();
        let native = |message| {
            let mut log = LogEvent::from(message);
            log.insert(event_path!("resources", "service.name"), "checkout");
            log.insert(event_path!("scope", "name"), "sdk");
            log
        };
        let relayed = LogEvent::try_from(json!({
            "resourceLogs": [{
                "resource": {
                    "attributes": [{"key": "service.name", "value": {"stringValue": "checkout"}}]
                },
                "scopeLogs": [{
                    "scope": {"name": "sdk"},
                    "logRecords": [{"body": {"stringValue": "relayed"}}]
                }]
            }]
        }))
        .unwrap();
        let empty_relay = LogEvent::try_from(json!({"resourceLogs": []})).unwrap();
        let input = [
            native("first"),
            native("second"),
            relayed,
            native("third"),
            empty_relay,
            native("fourth"),
            native("fifth"),
        ]
        .map(Event::Log);
        let mut http_body = BytesMut::new();
        EventEncoder::<Framer>::new(
            FramingConfig::Bytes.build(),
            SerializerConfig::Otlp.build().unwrap(),
        )
        .encode_batch_into(input.clone(), &mut http_body)
        .unwrap();
        let expected = ExportLogsServiceRequest::decode(http_body).unwrap();
        let group_sizes: Vec<_> = expected
            .resource_logs
            .iter()
            .map(|group| group.scope_logs[0].log_records.len())
            .collect();
        assert_eq!(group_sizes, [2, 1, 1, 2]);
        assert_eq!(
            expected.resource_logs[0].resource,
            expected.resource_logs[1].resource
        );
        assert_eq!(
            expected.resource_logs[0].scope_logs[0].scope,
            expected.resource_logs[1].scope_logs[0].scope
        );

        let (sent, mut received) = mpsc::unbounded_channel();
        let sink = OtlpGrpcSink {
            config: config.validate().unwrap(),
            service: tower::service_fn(move |req: OtlpGrpcRequest| {
                let OtlpSignal::Logs(request) = req.signal else {
                    panic!("expected a logs export request");
                };
                assert_eq!(req.metadata.event_count(), 7);
                assert_eq!(req.metadata.request_encoded_size(), request.encoded_len());
                sent.send(request).unwrap();
                futures::future::ready(Ok::<_, crate::Error>(OtlpGrpcResponse {
                    events_byte_size: req.metadata.into_events_estimated_json_encoded_byte_size(),
                    had_partial_success: false,
                }))
            }),
        };
        Box::new(sink)
            .run(Box::pin(futures::stream::iter(input)))
            .await
            .unwrap();

        assert_eq!(received.try_recv().unwrap(), expected);
        assert!(received.try_recv().is_err(), "expected one export");
    }

    #[test]
    fn grpc_origin_preserves_scheme_and_path_prefix() {
        let uri = grpc_origin(&"http://localhost:4317/collector/".parse().unwrap(), true).unwrap();
        assert_eq!(uri.scheme_str(), Some("http"));
        assert_eq!(uri.path(), "/collector");
    }

    #[test]
    fn encodes_native_log() {
        let mut serializer = OtlpSerializer::new().unwrap();
        let OtlpSignal::Logs(PreparedLog::Native(log)) =
            encode_event(&mut serializer, Event::Log(LogEvent::from("native log"))).unwrap()
        else {
            panic!("expected a prepared native log");
        };
        let encoded_len = log.export_encoded_len();
        let mut builder = LogsRequestBuilder::default();
        builder.push_log(log);
        let request = builder.finish();
        assert_eq!(request.encoded_len(), encoded_len);
        assert_eq!(request.resource_logs[0].scope_logs[0].log_records.len(), 1);
    }

    #[test]
    fn encodes_native_trace() {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span {
                        trace_id: vec![1; 16],
                        span_id: vec![2; 8],
                        name: "checkout".to_owned(),
                        ..Span::default()
                    }],
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }],
        };
        let event = OtlpDeserializer::default()
            .parse(Bytes::from(request.encode_to_vec()), LogNamespace::Legacy)
            .expect("OTLP trace should decode")
            .remove(0);

        let mut serializer = OtlpSerializer::new().unwrap();
        let OtlpSignal::Traces(encoded) = encode_event(&mut serializer, event).unwrap() else {
            panic!("expected a traces export request");
        };
        let span = &encoded.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.name, "checkout");
        assert_eq!(span.trace_id, vec![1; 16]);
        assert_eq!(span.span_id, vec![2; 8]);
    }

    #[test]
    fn encodes_native_metric() {
        let mut serializer = OtlpSerializer::new().unwrap();
        let event = Event::Metric(Metric::new(
            "native_counter",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        ));
        let OtlpSignal::Metrics(request) = encode_event(&mut serializer, event).unwrap() else {
            panic!("expected a metrics export request");
        };
        assert_eq!(
            request.resource_metrics[0].scope_metrics[0].metrics[0].name,
            "native_counter"
        );
    }
}
