use std::{
    convert::Infallible,
    error::Error as _,
    fmt,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::BytesMut;
use futures::{StreamExt, TryFutureExt, future::BoxFuture, stream::BoxStream};
use http::{Uri, uri::Scheme};
use hyper_util::client::legacy::Builder;
use prost::Message;
use snafu::Snafu;
use tokio_util::codec::Encoder;
use tonic::{Code, body::Body as TonicBody};
use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
};
use tonic_types::StatusExt;
use tower::{Service, ServiceBuilder};
use vector_http::{CpuTimedExecutor, GrpcTransport, Http2Client, HttpError};
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    codecs::encoding::format::OtlpSerializer,
    config::telemetry,
    internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit},
    opentelemetry::{
        logs::log_event_to_export_request,
        metrics::metric_event_to_export_request,
        proto::{
            RESOURCE_LOGS_JSON_FIELD, RESOURCE_METRICS_JSON_FIELD, RESOURCE_SPANS_JSON_FIELD,
            collector::{
                logs::v1::{ExportLogsServiceRequest, logs_service_client::LogsServiceClient},
                metrics::v1::{
                    ExportMetricsServiceRequest, metrics_service_client::MetricsServiceClient,
                },
            },
        },
    },
    partition::{PartitionDecision, Partitioner},
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    sink::PreparationError,
    stream::{BatcherSettings, DriverResponse},
};
use vrl::event_path;

use crate::{
    config::{SinkContext, SinkHealthcheckOptions},
    event::{Event, EventFinalizers, EventStatus, Finalizable},
    internal_events::{EndpointBytesSent, SinkRequestBuildError},
    sinks::{
        Healthcheck, VectorSink,
        util::{
            BatchConfig, RealtimeEventBasedDefaultBatchSettings, ServiceBuilderExt, SinkBuilderExt,
            StreamSink, http::RequestConfig, metadata::RequestMetadataBuilder, retries::RetryLogic,
            uri::has_scheme,
        },
    },
    template::{ConfinedTemplate, ConfinedUriTemplate, ConfinementConfig, Template, UriTemplate},
    tls::{MaybeTlsSettings, TlsConfig},
};

/// Settings for the validated gRPC transport, derived from the sink config.
pub(super) struct GrpcSinkConfig {
    pub uri: UriTemplate,
    pub compression: Option<tonic::codec::CompressionEncoding>,
    pub batch: BatchConfig<RealtimeEventBasedDefaultBatchSettings>,
    pub request: RequestConfig,
    pub tls: Option<TlsConfig>,
    pub confinement: ConfinementConfig,
}

pub(super) struct ValidatedGrpc {
    uri_template: UriTemplate,
    static_uri: Option<Uri>,
    static_headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
    dynamic_headers: Vec<(tonic::metadata::AsciiMetadataKey, Template)>,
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
        if self.uri.is_empty() {
            return Err("gRPC URI must not be empty".into());
        }
        let uri_template = self.uri_with_default_scheme()?;
        if !self
            .confinement
            .dangerously_allow_unconfined_template_resolution
        {
            uri_template
                .clone()
                .confine(&self.confinement, "opentelemetry", "uri")?;
        }
        // For static URIs, parse at build time for the healthcheck.
        // Dynamic URIs are rendered per-event during sink execution.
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

        // Split headers into static (literal values) and dynamic (template values).
        // Static headers are pre-parsed once and used for the healthcheck and every export.
        // Dynamic headers are rendered per-event so that templated fields (e.g. tenant IDs)
        // resolve correctly at export time.
        let (static_header_strings, dynamic_header_templates_raw) = self.request.split_headers();

        // Static headers are validated at build time and any invalid key or value is a hard
        // error. Silently dropping them would cause every request to be sent without the
        // intended metadata (e.g. auth headers), which is worse than failing fast.
        let mut static_grpc_headers: Vec<(
            tonic::metadata::AsciiMetadataKey,
            tonic::metadata::AsciiMetadataValue,
        )> = Vec::with_capacity(static_header_strings.len());
        for (k, v) in &static_header_strings {
            let k_lower = k.to_lowercase();
            let key = tonic::metadata::AsciiMetadataKey::from_bytes(k_lower.as_bytes())
                .map_err(|e| format!("invalid gRPC metadata key {k:?}: {e}"))?;
            let value = tonic::metadata::AsciiMetadataValue::try_from(v.as_str())
                .map_err(|e| format!("invalid gRPC metadata value for key {k:?}: {e}"))?;
            static_grpc_headers.push((key, value));
        }

        // Dynamic header key names are known at build time and validated eagerly.
        // Values are templated and validated per-event at runtime.
        let mut dynamic_grpc_header_templates: Vec<(tonic::metadata::AsciiMetadataKey, Template)> =
            Vec::with_capacity(dynamic_header_templates_raw.len());
        for (k, t) in dynamic_header_templates_raw {
            let k_lower = k.to_lowercase();
            let key = tonic::metadata::AsciiMetadataKey::from_bytes(k_lower.as_bytes())
                .map_err(|e| format!("invalid gRPC metadata key {k:?}: {e}"))?;
            if !self
                .confinement
                .dangerously_allow_unconfined_template_resolution
            {
                t.clone()
                    .confine(&self.confinement, "opentelemetry", "request.headers")?;
            }
            dynamic_grpc_header_templates.push((key, t));
        }

        Ok(ValidatedGrpc {
            uri_template,
            static_uri,
            static_headers: static_grpc_headers,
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
        let static_grpc_headers = validated.static_headers.clone();
        let dynamic_grpc_header_templates = validated
            .dynamic_headers
            .iter()
            .map(|(key, template)| {
                Ok((
                    key.clone(),
                    template.clone().confine(
                        &self.confinement,
                        "opentelemetry",
                        "request.headers",
                    )?,
                ))
            })
            .collect::<crate::Result<Vec<_>>>()?;
        let uri_template =
            validated
                .uri_template
                .clone()
                .confine(&self.confinement, "opentelemetry", "uri")?;
        // The connector is always TLS-capable so it can handle both http:// and https://
        // URIs per-request, matching the behaviour of the HTTP sink. Whether the scheme
        // defaults to http or https when the URI has no explicit scheme is controlled by
        // whether a `tls:` block is configured.
        let tls_configured = self.tls.is_some();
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
            Some(grpc_origin(&override_uri.uri, tls_configured)?)
        } else if !dynamic_grpc_header_templates.is_empty() {
            warn!(
                "Skipping gRPC healthcheck: dynamic (templated) headers are configured and \
                 cannot be rendered at startup. Set a static `healthcheck.uri` override to \
                 re-enable the healthcheck."
            );
            None
        } else if validated.uri_template.is_dynamic() {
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
            static_grpc_headers.clone(),
            cx.healthcheck,
        ));
        let service = OtlpGrpcService::new(client, self.compression, static_grpc_headers);

        let request_settings = self.request.tower.into_settings();
        let batch_settings = validated.batch_settings;

        let service = ServiceBuilder::new()
            .settings(request_settings, OtlpGrpcRetryLogic)
            .service(service);

        let sink = OtlpGrpcSink {
            batch_settings,
            service,
            dynamic_header_templates: dynamic_grpc_header_templates,
            uri_template,
            tls_configured,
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
    let authority = uri.authority().ok_or("gRPC URI must have a host")?.clone();
    let scheme = match uri.scheme() {
        Some(scheme) if scheme == &Scheme::HTTP || scheme == &Scheme::HTTPS => scheme.clone(),
        Some(_) => return Err("gRPC URI scheme must be http or https".into()),
        None => grpc_default_scheme(tls),
    };
    let prefix = uri.path().trim_end_matches('/');
    let path = if prefix.is_empty() { "/" } else { prefix };
    Ok(Uri::builder()
        .scheme(scheme)
        .authority(authority)
        .path_and_query(path)
        .build()?)
}

async fn grpc_healthcheck(
    client: Http2Client<TonicBody>,
    uri: Option<Uri>,
    headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
    options: SinkHealthcheckOptions,
) -> crate::Result<()> {
    if !options.enabled {
        return Ok(());
    }

    let Some(uri) = uri else {
        return Ok(());
    };

    let mut health_client = HealthClient::with_origin(GrpcTransport(client), uri);

    let mut req = tonic::Request::new(HealthCheckRequest {
        service: String::new(),
    });
    req.set_timeout(options.timeout);
    for (key, value) in headers {
        req.metadata_mut().insert(key, value);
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

// ── Retry logic ──────────────────────────────────────────────────────────────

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
}

// ── Error type ───────────────────────────────────────────────────────────────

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

// ── Request/Response ─────────────────────────────────────────────────────────

/// A single-signal OTLP export request. One request per signal type ensures
/// that retries are atomic: a failed metrics export cannot duplicate a
/// previously-accepted logs export.
#[derive(Clone)]
struct OtlpGrpcRequest {
    signal: OtlpSignal,
    uri: Uri,
    /// Per-event rendered values for dynamic (templated) metadata headers.
    dynamic_headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
    finalizers: EventFinalizers,
    metadata: RequestMetadata,
}

impl Finalizable for OtlpGrpcRequest {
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

// ── Service ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct CachedClients {
    uri: Uri,
    logs: LogsServiceClient<GrpcTransport<TonicBody>>,
    metrics: MetricsServiceClient<GrpcTransport<TonicBody>>,
}

/// Holds whichever tonic client is needed for a single `OtlpGrpcRequest`. Only the
/// relevant client is cloned out of `CachedClients`.
enum SignalClient {
    Logs(LogsServiceClient<GrpcTransport<TonicBody>>),
    Metrics(MetricsServiceClient<GrpcTransport<TonicBody>>),
}

#[derive(Clone)]
struct OtlpGrpcService {
    /// Tonic clients for the most-recently-seen URI; rebuilt when the rendered URI changes.
    /// Each Tower concurrency-slot clone owns its cache independently — no shared mutex needed.
    clients: Option<CachedClients>,
    hyper_client: Http2Client<TonicBody>,
    compression: Option<tonic::codec::CompressionEncoding>,
    headers: std::sync::Arc<
        [(
            tonic::metadata::AsciiMetadataKey,
            tonic::metadata::AsciiMetadataValue,
        )],
    >,
}

impl OtlpGrpcService {
    fn new(
        hyper_client: Http2Client<TonicBody>,
        compression: Option<tonic::codec::CompressionEncoding>,
        headers: Vec<(
            tonic::metadata::AsciiMetadataKey,
            tonic::metadata::AsciiMetadataValue,
        )>,
    ) -> Self {
        Self {
            clients: None,
            hyper_client,
            compression,
            headers: headers.into(),
        }
    }

    /// Rebuilds cached tonic clients if the URI changed, then returns the single client
    /// matching `signal`. Only that one client is cloned.
    fn client_for_signal(&mut self, uri: &Uri, signal: &OtlpSignal) -> SignalClient {
        if self.clients.as_ref().is_none_or(|c| &c.uri != uri) {
            let transport = GrpcTransport(self.hyper_client.clone());
            let mut logs = LogsServiceClient::with_origin(transport.clone(), uri.clone());
            let mut metrics = MetricsServiceClient::with_origin(transport, uri.clone());
            if let Some(enc) = self.compression {
                logs = logs.send_compressed(enc).accept_compressed(enc);
                metrics = metrics.send_compressed(enc).accept_compressed(enc);
            }
            self.clients = Some(CachedClients {
                uri: uri.clone(),
                logs,
                metrics,
            });
        }
        let c = self.clients.as_ref().expect("just populated");
        match signal {
            OtlpSignal::Logs(_) => SignalClient::Logs(c.logs.clone()),
            OtlpSignal::Metrics(_) => SignalClient::Metrics(c.metrics.clone()),
        }
    }
}

impl Service<OtlpGrpcRequest> for OtlpGrpcService {
    type Response = OtlpGrpcResponse;
    type Error = crate::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut req: OtlpGrpcRequest) -> Self::Future {
        let (protocol, endpoint) = crate::sinks::util::uri::protocol_endpoint(req.uri.clone());
        // Rebuild clients if the URI changed; clone only the client for this signal type.
        let client = self.client_for_signal(&req.uri, &req.signal);
        let static_headers = std::sync::Arc::clone(&self.headers);
        let metadata = std::mem::take(req.metadata_mut());
        let events_byte_size = metadata.into_events_estimated_json_encoded_byte_size();

        let future = async move {
            macro_rules! export {
                ($client:expr, $payload:expr) => {{
                    let len = $payload.encoded_len();
                    let mut grpc_req = tonic::Request::new($payload);
                    for (key, value) in static_headers.iter() {
                        grpc_req.metadata_mut().insert(key.clone(), value.clone());
                    }
                    for (key, value) in &req.dynamic_headers {
                        grpc_req.metadata_mut().insert(key.clone(), value.clone());
                    }
                    let response = $client
                        .export(grpc_req)
                        .map_err(|source| OtlpGrpcError::Request { source })
                        .await?;
                    (len, response.into_inner())
                }};
            }

            // The signal variant and the client type are always aligned — both are derived
            // from `req.signal` in `client_for_signal` — so the mixed arms are unreachable.
            let (byte_size, had_partial_success) = match (req.signal, client) {
                (OtlpSignal::Logs(r), SignalClient::Logs(mut c)) => {
                    let (len, resp) = export!(c, r);
                    let partial = resp.partial_success.is_some_and(|ps| {
                        report_partial_success(ps.rejected_log_records, &ps.error_message, "logs")
                    });
                    (len, partial)
                }
                (OtlpSignal::Metrics(r), SignalClient::Metrics(mut c)) => {
                    let (len, resp) = export!(c, r);
                    let partial = resp.partial_success.is_some_and(|ps| {
                        report_partial_success(
                            ps.rejected_data_points,
                            &ps.error_message,
                            "metrics",
                        )
                    });
                    (len, partial)
                }
                _ => unreachable!("signal variant and cached client are always aligned"),
            };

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

// ── Sink ─────────────────────────────────────────────────────────────────────

/// Partition key for gRPC batches. Events that render to different URIs or
/// dynamic headers must be sent in separate requests, so they are batched
/// independently.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct BatchPartitionKey {
    uri: Uri,
    headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
}

struct GrpcPartitioner;

impl Partitioner for GrpcPartitioner {
    type Item = OtlpEventData;
    type Key = BatchPartitionKey;
    type Error = Infallible;

    fn partition(
        &self,
        item: &OtlpEventData,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        Ok(PartitionDecision::Route(BatchPartitionKey {
            uri: item.uri.clone(),
            headers: item.dynamic_headers.clone(),
        }))
    }
}

/// Intermediate event data extracted before batching.
struct OtlpEventData {
    byte_size: usize,
    json_byte_size: GroupedCountByteSize,
    finalizers: EventFinalizers,
    signal: OtlpSignal,
    uri: Uri,
    dynamic_headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
}

impl ByteSizeOf for OtlpEventData {
    fn size_of(&self) -> usize {
        std::mem::size_of::<Self>() + self.allocated_bytes()
    }

    fn allocated_bytes(&self) -> usize {
        self.byte_size
    }
}

impl Finalizable for OtlpEventData {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.finalizers.take_finalizers()
    }
}

/// OTLP signal payload. Used as per-event intermediate data before batching and as the
/// request payload sent via gRPC after batching. Each variant corresponds to one signal
/// type so that requests can be retried independently.
#[derive(Clone)]
enum OtlpSignal {
    Logs(ExportLogsServiceRequest),
    Metrics(ExportMetricsServiceRequest),
}

/// Per-signal accumulator tracking the merged proto request and its associated
/// event metadata. Kept separate so each signal can be retried independently.
struct SignalData<R> {
    request: R,
    finalizers: EventFinalizers,
    event_count: usize,
    byte_size: usize,
    json_byte_size: GroupedCountByteSize,
}

impl<R> SignalData<R> {
    const fn new(
        request: R,
        finalizers: EventFinalizers,
        byte_size: usize,
        json_byte_size: GroupedCountByteSize,
    ) -> Self {
        SignalData {
            request,
            finalizers,
            event_count: 1,
            byte_size,
            json_byte_size,
        }
    }

    fn merge(
        &mut self,
        req: R,
        finalizers: EventFinalizers,
        byte_size: usize,
        json_byte_size: GroupedCountByteSize,
        merge_req: impl FnOnce(&mut R, R),
    ) {
        merge_req(&mut self.request, req);
        self.finalizers.merge(finalizers);
        self.event_count += 1;
        self.byte_size += byte_size;
        self.json_byte_size += json_byte_size;
    }
}

/// Accumulator for a batch of OTLP events, separated by signal type so that
/// the resulting requests can be retried independently.
#[derive(Default)]
struct OtlpBatch {
    logs: Option<SignalData<ExportLogsServiceRequest>>,
    metrics: Option<SignalData<ExportMetricsServiceRequest>>,
}

impl OtlpBatch {
    fn push(&mut self, item: OtlpEventData) {
        let OtlpEventData {
            byte_size,
            json_byte_size,
            finalizers,
            signal,
            uri: _,
            dynamic_headers: _,
        } = item;
        match signal {
            OtlpSignal::Logs(req) => match &mut self.logs {
                Some(existing) => {
                    existing.merge(req, finalizers, byte_size, json_byte_size, |e, r| {
                        e.resource_logs.extend(r.resource_logs);
                    });
                }
                slot => *slot = Some(SignalData::new(req, finalizers, byte_size, json_byte_size)),
            },
            OtlpSignal::Metrics(req) => match &mut self.metrics {
                Some(existing) => {
                    existing.merge(req, finalizers, byte_size, json_byte_size, |e, r| {
                        e.resource_metrics.extend(r.resource_metrics);
                    });
                }
                slot => *slot = Some(SignalData::new(req, finalizers, byte_size, json_byte_size)),
            },
        }
    }
}

struct OtlpGrpcSink<S> {
    batch_settings: BatcherSettings,
    service: S,
    uri_template: ConfinedUriTemplate,
    /// Used only to pick the default scheme (`http` vs `https`) when the rendered URI
    /// has no explicit scheme. The connector itself handles both schemes.
    tls_configured: bool,
    dynamic_header_templates: Vec<(tonic::metadata::AsciiMetadataKey, ConfinedTemplate)>,
}

impl<S> OtlpGrpcSink<S>
where
    S: Service<OtlpGrpcRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: fmt::Debug + Into<crate::Error> + Send,
{
    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        let mut serializer = OtlpSerializer::new().map_err(|e| {
            error!("Failed to create OTLP serializer: {}", e);
        })?;

        let uri_template = self.uri_template.clone();
        let tls_configured = self.tls_configured;
        let dynamic_header_templates = self.dynamic_header_templates.clone();

        input
            .filter_map(move |mut event| {
                let rendered = match uri_template.render_string(&event) {
                    Ok(s) => s,
                    Err(e) => return reject_event(event.take_finalizers(), format!("failed to render gRPC URI template: {e}")),
                };
                let parsed = match parse_rendered_grpc_uri(&rendered, tls_configured) {
                    Ok(u) => u,
                    Err(e) => return reject_event(event.take_finalizers(), format!("failed to parse rendered gRPC URI: {e}")),
                };
                let uri = match grpc_origin(&parsed, tls_configured) {
                    Ok(u) => u,
                    Err(e) => return reject_event(event.take_finalizers(), format!("invalid gRPC URI after rendering template: {e}")),
                };

                // Render dynamic headers. If any required header fails to render or produces a
                // non-ASCII value, drop the entire event rather than forwarding without it.
                // Silently omitting a header (e.g. X-Tenant-ID) could bypass authorization on
                // the receiving collector.
                let mut dynamic_headers = Vec::with_capacity(dynamic_header_templates.len());
                for (key, template) in &dynamic_header_templates {
                    match template.render_string(&event) {
                        Ok(rendered) => {
                            match tonic::metadata::AsciiMetadataValue::try_from(rendered.as_str()) {
                                Ok(value) => dynamic_headers.push((key.clone(), value)),
                                Err(e) => {
                                    return reject_event(event.take_finalizers(), format!(
                                        "gRPC metadata value for key {:?} is not valid ASCII: {e}",
                                        key.as_str()
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            return reject_event(event.take_finalizers(), format!(
                                "failed to render gRPC metadata template for key {:?}: {e}",
                                key.as_str()
                            ));
                        }
                    }
                }

                let mut json_byte_size = telemetry().create_request_count_byte_size();
                json_byte_size.add_event(&event, event.estimated_json_encoded_size_of());
                let byte_size = event.size_of();
                let finalizers = event.take_finalizers();
                match encode_event(&mut serializer, event) {
                    Ok(signal) => {
                        let data = OtlpEventData {
                            byte_size,
                            json_byte_size,
                            finalizers,
                            signal,
                            uri,
                            dynamic_headers,
                        };
                        futures::future::ready(Some(data))
                    }
                    Err(error) => reject_event(finalizers, error),
                }
            })
            // Partition by (rendered URI, dynamic headers) so that events destined for
            // different collectors or with different tenant metadata are never merged into
            // the same batch. Each partition is independently flushed by size or timeout.
            //
            // `as_byte_size_config` is intentional here: the primary flush triggers are the
            // event-count limit (default 1000, from `RealtimeEventBasedDefaultBatchSettings`)
            // and the 1s timeout. The byte limit defaults to `usize::MAX` (effectively
            // disabled) because `MAX_BYTES = None` for that settings type. `as_byte_size_config`
            // selects `ByteSizeOf` as the size metric so that an operator-configured
            // `batch.max_bytes` is measured consistently with the rest of Vector.
            .batched_partitioned(
                GrpcPartitioner,
                self.batch_settings.timeout,
                |_| self.batch_settings.as_byte_size_config(),
            )
            .unwrap_infallible()
            .flat_map(|(BatchPartitionKey { uri, headers }, items)| {
                // Reduce the partitioned items into per-signal accumulators.
                let mut batch = OtlpBatch::default();
                for item in items {
                    batch.push(item);
                }

                let mut requests = Vec::new();

                if let Some(data) = batch.logs {
                    requests.push(signal_into_request(data, OtlpSignal::Logs, &uri, headers.clone()));
                }
                if let Some(data) = batch.metrics {
                    requests.push(signal_into_request(data, OtlpSignal::Metrics, &uri, headers));
                }

                futures::stream::iter(requests)
            })
            .into_driver(self.service)
            .run()
            .await
    }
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
        self.run_inner(input).await
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Build a typed export request. OTLP-shaped events use the same field precedence as the codec.
fn encode_event(
    serializer: &mut OtlpSerializer,
    event: Event,
) -> Result<OtlpSignal, vector_common::Error> {
    let mut buf = BytesMut::new();
    match event {
        Event::Log(log) if log.contains(event_path!(RESOURCE_LOGS_JSON_FIELD)) => {
            serializer.encode(Event::Log(log), &mut buf)?;
            Ok(OtlpSignal::Logs(ExportLogsServiceRequest::decode(buf)?))
        }
        Event::Log(log) if log.contains(event_path!(RESOURCE_METRICS_JSON_FIELD)) => {
            serializer.encode(Event::Log(log), &mut buf)?;
            Ok(OtlpSignal::Metrics(ExportMetricsServiceRequest::decode(
                buf,
            )?))
        }
        Event::Log(log) if !log.contains(event_path!(RESOURCE_SPANS_JSON_FIELD)) => {
            Ok(OtlpSignal::Logs(log_event_to_export_request(log)))
        }
        Event::Log(_) | Event::Trace(_) => {
            Err("OTLP/gRPC export supports only logs and metrics".into())
        }
        Event::Metric(metric) => metric_event_to_export_request(metric).map(OtlpSignal::Metrics),
    }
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
) -> futures::future::Ready<Option<OtlpEventData>> {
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

/// Build an [`OtlpGrpcRequest`] from a per-signal accumulator.
fn signal_into_request<R: prost::Message>(
    data: SignalData<R>,
    make_signal: fn(R) -> OtlpSignal,
    uri: &Uri,
    dynamic_headers: Vec<(
        tonic::metadata::AsciiMetadataKey,
        tonic::metadata::AsciiMetadataValue,
    )>,
) -> OtlpGrpcRequest {
    let byte_size = data.request.encoded_len();
    let bytes_len = NonZeroUsize::new(byte_size.max(1)).expect("should be non-zero");
    let builder =
        RequestMetadataBuilder::new(data.event_count, data.byte_size, data.json_byte_size);
    OtlpGrpcRequest {
        signal: make_signal(data.request),
        uri: uri.clone(),
        dynamic_headers,
        finalizers: data.finalizers,
        metadata: builder.with_request_size(bytes_len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use tokio::{net::TcpListener, sync::mpsc};
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;
    use tonic_types::ErrorDetails;
    use tracing::instrument::WithSubscriber as _;
    use vector_lib::{
        event::{
            BatchNotifier, BatchStatus, LogEvent, Metric, MetricKind, MetricValue, TraceEvent,
        },
        opentelemetry::proto::collector::logs::v1::{
            ExportLogsPartialSuccess, ExportLogsServiceResponse,
            logs_service_server::{LogsService, LogsServiceServer},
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
                compression: None,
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
            Vec::new(),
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

    #[test]
    fn grpc_origin_preserves_scheme_and_path_prefix() {
        let uri = grpc_origin(&"http://localhost:4317/collector/".parse().unwrap(), true).unwrap();
        assert_eq!(uri.scheme_str(), Some("http"));
        assert_eq!(uri.path(), "/collector");
    }

    #[test]
    fn encodes_native_log() {
        let mut serializer = OtlpSerializer::new().unwrap();
        let OtlpSignal::Logs(request) =
            encode_event(&mut serializer, Event::Log(LogEvent::from("native log"))).unwrap()
        else {
            panic!("expected a logs export request");
        };
        assert_eq!(request.resource_logs[0].scope_logs[0].log_records.len(), 1);
    }

    #[test]
    fn rejects_traces_in_both_event_representations() {
        let mut serializer = OtlpSerializer::new().unwrap();
        let mut structured = LogEvent::default();
        structured.insert(
            event_path!(RESOURCE_SPANS_JSON_FIELD),
            Vec::<vrl::value::Value>::new(),
        );
        for event in [Event::Trace(TraceEvent::default()), Event::Log(structured)] {
            assert!(encode_event(&mut serializer, event).is_err());
        }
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
