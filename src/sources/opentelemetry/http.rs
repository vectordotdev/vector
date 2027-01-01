use smallvec::SmallVec;
use std::{net::SocketAddr, time::Duration};
use vector_lib::opentelemetry::proto::logs::v1::ResourceLogs;
use vector_lib::opentelemetry::proto::metrics::v1::ResourceMetrics;
use vector_lib::opentelemetry::proto::trace::v1::ResourceSpans;

use bytes::Bytes;
use futures_util::FutureExt;
use prost::Message;
use snafu::Snafu;
use tower::{Layer, ServiceBuilder};
use tracing::Span;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    codecs::decoding::{OtlpDeserializer, format::Deserializer},
    config::LogNamespace,
    event::BatchNotifier,
    internal_event::{
        ByteSize, BytesReceived, CountByteSize, InternalEventHandle as _, Registered, emit,
    },
    opentelemetry::proto::collector::{
        logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse},
        metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
        trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
    },
};
use warp::{
    Filter, Reply,
    filters::BoxedFilter,
    http::{HeaderMap, StatusCode},
    reject::Rejection,
    reply::Response,
};

use super::{reply::protobuf, status::Status};
use crate::{
    SourceSender,
    common::http::ErrorMessage,
    event::Event,
    http::{KeepaliveConfig, MaxConnectionAgeLayer, build_http_trace_layer, serve},
    internal_events::{EventsReceived, HttpBadRequest, StreamClosedError},
    shutdown::ShutdownSignal,
    sources::{
        http_server::HttpConfigParamKind,
        opentelemetry::{
            config::{LOGS, METRICS, OpentelemetryConfig, TRACES},
            expansion::{ExpansionLimitExceeded, check_expansion},
            request_control::{
                AcknowledgementFailure, HttpRequest, MiddlewareError, PendingAcknowledgement,
                RequestControlLayer, SharedPendingAcknowledgement,
            },
        },
        util::{add_headers, decompress_body, http::capped_body},
    },
    tls::{MaybeTlsSettings, TlsAcceptorReloader},
};

#[derive(Clone, Copy, Debug, Snafu)]
pub(crate) enum ApiError {
    ServerShutdown,
}

impl warp::reject::Reject for ApiError {}

pub(crate) fn middleware_error_response(error: MiddlewareError) -> Response {
    let status = match error {
        MiddlewareError::LoadShed => StatusCode::TOO_MANY_REQUESTS,
        MiddlewareError::TimedOut | MiddlewareError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };

    let response = protobuf(Status {
        code: tonic::Code::Unavailable as i32,
        message: error.message().to_owned(),
        ..Default::default()
    });
    warp::reply::with_status(response, status).into_response()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_http_server(
    address: SocketAddr,
    tls_settings: MaybeTlsSettings,
    tls_reloader: Option<TlsAcceptorReloader>,
    filters: BoxedFilter<(Response,)>,
    cors: Option<std::sync::Arc<crate::sources::util::http::cors::CorsPolicy>>,
    shutdown: ShutdownSignal,
    keepalive_settings: KeepaliveConfig,
    request_control: RequestControlLayer<
        impl Fn(MiddlewareError) -> Response + Clone + Send + 'static,
        HttpRequest,
    >,
) -> crate::Result<()> {
    let listener = tls_settings
        .bind_reloadable(&address, tls_reloader)
        .await?
        .with_keepalive(keepalive_settings.tcp_keepalive);
    let routes = filters.recover(handle_rejection);

    info!(message = "Building HTTP server.", address = %address);

    let span = Span::current();
    // Admission wraps the Warp service, so rejected requests cannot reach `capped_body`.
    let admitted = request_control.layer(warp::service(routes));
    serve(
        listener.accept_stream(),
        shutdown.map(|_| ()),
        move |conn| {
            ServiceBuilder::new()
                .layer(build_http_trace_layer(span.clone()))
                .option_layer(keepalive_settings.max_connection_age_secs.map(|secs| {
                    MaxConnectionAgeLayer::new(
                        Duration::from_secs(secs),
                        keepalive_settings.max_connection_age_jitter_factor,
                        conn.peer_addr(),
                    )
                }))
                .option_layer(
                    cors.clone()
                        .map(crate::sources::util::http::cors::CorsLayer),
                )
                .service(admitted.clone())
        },
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)] // TODO change to a builder struct
pub(crate) fn build_warp_filter(
    acknowledgements: bool,
    log_namespace: LogNamespace,
    out: SourceSender,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
    headers: Vec<HttpConfigParamKind>,
    logs_deserializer: Option<OtlpDeserializer>,
    metrics_deserializer: Option<OtlpDeserializer>,
    traces_deserializer: Option<OtlpDeserializer>,
) -> BoxedFilter<(Response,)> {
    let log_filters = build_warp_log_filter(
        acknowledgements,
        log_namespace,
        out.clone(),
        bytes_received.clone(),
        events_received.clone(),
        headers.clone(),
        logs_deserializer,
    );
    let metrics_filters = build_warp_metrics_filter(
        acknowledgements,
        log_namespace,
        out.clone(),
        bytes_received.clone(),
        events_received.clone(),
        headers.clone(),
        metrics_deserializer,
    );
    let trace_filters = build_warp_trace_filter(
        acknowledgements,
        out,
        bytes_received,
        events_received,
        headers,
        traces_deserializer,
    );
    log_filters
        .or(trace_filters)
        .unify()
        .or(metrics_filters)
        .unify()
        .boxed()
}

fn enrich_events(
    events: &mut [Event],
    headers_config: &[HttpConfigParamKind],
    headers: &HeaderMap,
    log_namespace: LogNamespace,
) {
    add_headers(
        events,
        headers_config,
        headers,
        log_namespace,
        OpentelemetryConfig::NAME,
    );
}

fn emit_decode_error(error: impl std::fmt::Display) -> ErrorMessage {
    let message = format!("Could not decode request: {error}");
    emit(HttpBadRequest::new(
        StatusCode::BAD_REQUEST.as_u16(),
        &message,
    ));
    ErrorMessage::new(StatusCode::BAD_REQUEST, message)
}

fn emit_expansion_error(error: &ExpansionLimitExceeded) -> ErrorMessage {
    let message = error.to_string();
    emit(HttpBadRequest::new(
        StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
        &message,
    ));
    ErrorMessage::new(StatusCode::PAYLOAD_TOO_LARGE, message)
}

fn parse_with_deserializer(
    deserializer: &OtlpDeserializer,
    body: Bytes,
    log_namespace: LogNamespace,
    events_received: &Registered<EventsReceived>,
) -> Result<Vec<Event>, ErrorMessage> {
    let events = deserializer
        .parse(body, log_namespace)
        .map(SmallVec::into_vec)
        .map_err(emit_decode_error)?;

    // Count individual items within OTLP batches for consistency with other sources
    let count = super::count_otlp_items(&events);
    events_received.emit(CountByteSize(
        count,
        events.estimated_json_encoded_size_of(),
    ));

    Ok(events)
}

fn build_ingest_filter<Resp, F>(
    telemetry_type: &'static str,
    acknowledgements: bool,
    out: SourceSender,
    make_events: F,
) -> BoxedFilter<(Response,)>
where
    Resp: prost::Message + Default + Send + 'static,
    F: Clone
        + Send
        + Sync
        + 'static
        + Fn(Option<String>, HeaderMap, Bytes) -> Result<Vec<Event>, ErrorMessage>,
{
    let body_filter = capped_body();

    warp::post()
        .and(warp::path("v1"))
        .and(warp::path(telemetry_type))
        .and(warp::path::end())
        .and(warp::header::exact_ignore_case(
            "content-type",
            "application/x-protobuf",
        ))
        .and(warp::header::optional::<String>("content-encoding"))
        .and(warp::header::headers_cloned())
        .and(body_filter)
        .and_then(
            move |encoding_header: Option<String>, headers: HeaderMap, body: Bytes| {
                let events = make_events(encoding_header, headers, body);
                handle_request(
                    events,
                    acknowledgements,
                    out.clone(),
                    telemetry_type,
                    Resp::default(),
                )
            },
        )
        .boxed()
}

fn build_warp_log_filter(
    acknowledgements: bool,
    log_namespace: LogNamespace,
    source_sender: SourceSender,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
    headers_cfg: Vec<HttpConfigParamKind>,
    deserializer: Option<OtlpDeserializer>,
) -> BoxedFilter<(Response,)> {
    let make_events = move |encoding_header: Option<String>, headers: HeaderMap, body: Bytes| {
        decompress_body(encoding_header.as_deref(), body)
            .inspect_err(|err| {
                // Other status codes are already handled by `sources::util::decompress_body` (tech debt).
                if err.status_code() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    emit(HttpBadRequest::new(
                        err.status_code().as_u16(),
                        err.message(),
                    ));
                }
            })
            .and_then(|decoded_body| {
                bytes_received.emit(ByteSize(decoded_body.len()));
                if let Some(d) = deserializer.as_ref() {
                    parse_with_deserializer(d, decoded_body, log_namespace, &events_received)
                } else {
                    decode_log_body(decoded_body, log_namespace, &events_received)
                }
                .map(|mut events| {
                    enrich_events(&mut events, &headers_cfg, &headers, log_namespace);
                    events
                })
            })
    };

    build_ingest_filter::<ExportLogsServiceResponse, _>(
        LOGS,
        acknowledgements,
        source_sender,
        make_events,
    )
}
fn build_warp_metrics_filter(
    acknowledgements: bool,
    log_namespace: LogNamespace,
    source_sender: SourceSender,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
    headers_cfg: Vec<HttpConfigParamKind>,
    deserializer: Option<OtlpDeserializer>,
) -> BoxedFilter<(Response,)> {
    let make_events = move |encoding_header: Option<String>, headers: HeaderMap, body: Bytes| {
        decompress_body(encoding_header.as_deref(), body)
            .inspect_err(|err| {
                // Other status codes are already handled by `sources::util::decompress_body` (tech debt).
                if err.status_code() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    emit(HttpBadRequest::new(
                        err.status_code().as_u16(),
                        err.message(),
                    ));
                }
            })
            .and_then(|decoded_body| {
                bytes_received.emit(ByteSize(decoded_body.len()));
                if let Some(d) = deserializer.as_ref() {
                    parse_with_deserializer(d, decoded_body, log_namespace, &events_received)
                } else {
                    decode_metrics_body(decoded_body, &events_received)
                }
                .map(|mut events| {
                    enrich_events(&mut events, &headers_cfg, &headers, log_namespace);
                    events
                })
            })
    };

    build_ingest_filter::<ExportMetricsServiceResponse, _>(
        METRICS,
        acknowledgements,
        source_sender,
        make_events,
    )
}

fn build_warp_trace_filter(
    acknowledgements: bool,
    source_sender: SourceSender,
    bytes_received: Registered<BytesReceived>,
    events_received: Registered<EventsReceived>,
    headers_cfg: Vec<HttpConfigParamKind>,
    deserializer: Option<OtlpDeserializer>,
) -> BoxedFilter<(Response,)> {
    let make_events = move |encoding_header: Option<String>, headers: HeaderMap, body: Bytes| {
        decompress_body(encoding_header.as_deref(), body)
            .inspect_err(|err| {
                // Other status codes are already handled by `sources::util::decompress_body` (tech debt).
                if err.status_code() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    emit(HttpBadRequest::new(
                        err.status_code().as_u16(),
                        err.message(),
                    ));
                }
            })
            .and_then(|decoded_body| {
                bytes_received.emit(ByteSize(decoded_body.len()));
                if let Some(d) = deserializer.as_ref() {
                    parse_with_deserializer(
                        d,
                        decoded_body,
                        LogNamespace::default(),
                        &events_received,
                    )
                } else {
                    decode_trace_body(decoded_body, &events_received)
                }
                .map(|mut events| {
                    enrich_events(&mut events, &headers_cfg, &headers, LogNamespace::default());
                    events
                })
            })
    };

    build_ingest_filter::<ExportTraceServiceResponse, _>(
        TRACES,
        acknowledgements,
        source_sender,
        make_events,
    )
}

fn decode_trace_body(
    body: Bytes,
    events_received: &Registered<EventsReceived>,
) -> Result<Vec<Event>, ErrorMessage> {
    let request = ExportTraceServiceRequest::decode(body).map_err(emit_decode_error)?;
    check_expansion(
        request
            .resource_spans
            .iter()
            .map(ResourceSpans::expanded_metadata_size),
    )
    .map_err(|error| emit_expansion_error(&error))?;

    let events: Vec<Event> = request
        .resource_spans
        .into_iter()
        .flat_map(ResourceSpans::into_event_iter)
        .collect();

    events_received.emit(CountByteSize(
        events.len(),
        events.estimated_json_encoded_size_of(),
    ));

    Ok(events)
}

fn decode_log_body(
    body: Bytes,
    log_namespace: LogNamespace,
    events_received: &Registered<EventsReceived>,
) -> Result<Vec<Event>, ErrorMessage> {
    let request = ExportLogsServiceRequest::decode(body).map_err(emit_decode_error)?;
    check_expansion(
        request
            .resource_logs
            .iter()
            .map(ResourceLogs::expanded_metadata_size),
    )
    .map_err(|error| emit_expansion_error(&error))?;

    let events: Vec<Event> = request
        .resource_logs
        .into_iter()
        .flat_map(|v| v.into_event_iter(log_namespace))
        .collect();

    events_received.emit(CountByteSize(
        events.len(),
        events.estimated_json_encoded_size_of(),
    ));

    Ok(events)
}

fn decode_metrics_body(
    body: Bytes,
    events_received: &Registered<EventsReceived>,
) -> Result<Vec<Event>, ErrorMessage> {
    let request = ExportMetricsServiceRequest::decode(body).map_err(emit_decode_error)?;
    check_expansion(
        request
            .resource_metrics
            .iter()
            .map(ResourceMetrics::expanded_metadata_size),
    )
    .map_err(|error| emit_expansion_error(&error))?;

    let events: Vec<Event> = request
        .resource_metrics
        .into_iter()
        .flat_map(ResourceMetrics::into_event_iter)
        .collect();

    events_received.emit(CountByteSize(
        events.len(),
        events.estimated_json_encoded_size_of(),
    ));

    Ok(events)
}

async fn handle_request(
    events: Result<Vec<Event>, ErrorMessage>,
    acknowledgements: bool,
    mut out: SourceSender,
    output: &str,
    resp: impl Message,
) -> Result<Response, Rejection> {
    match events {
        Ok(mut events) => {
            let receiver = BatchNotifier::maybe_apply_to(acknowledgements, &mut events);
            let count = events.len();

            out.send_batch_named(output, events).await.map_err(|_| {
                emit(StreamClosedError { count });
                warp::reject::custom(ApiError::ServerShutdown)
            })?;
            let mut response = protobuf(resp).into_response();
            if let Some(receiver) = receiver {
                response
                    .extensions_mut()
                    .insert(SharedPendingAcknowledgement::new(
                        PendingAcknowledgement::new(receiver, acknowledgement_failure_response),
                    ));
            }
            Ok(response)
        }
        Err(err) => Err(warp::reject::custom(err)),
    }
}

fn acknowledgement_failure_response(status: AcknowledgementFailure) -> Response {
    let message = match status {
        AcknowledgementFailure::Errored => "Error delivering contents to sink",
        AcknowledgementFailure::Rejected => "Contents failed to deliver to sink",
    };
    let response = protobuf(Status {
        code: tonic::Code::Unknown as i32,
        message: message.to_owned(),
        ..Default::default()
    });
    warp::reply::with_status(response, StatusCode::INTERNAL_SERVER_ERROR).into_response()
}

async fn handle_rejection(err: Rejection) -> Result<impl Reply, std::convert::Infallible> {
    if let Some(err_msg) = err.find::<ErrorMessage>() {
        let reply = protobuf(Status {
            code: 2, // UNKNOWN - OTLP doesn't require use of status.code, but we can't encode a None here
            message: err_msg.message().into(),
            ..Default::default()
        });

        Ok(warp::reply::with_status(reply, err_msg.status_code()))
    } else {
        let reply = protobuf(Status {
            code: 2, // UNKNOWN - OTLP doesn't require use of status.code, but we can't encode a None here
            message: format!("{err:?}"),
            ..Default::default()
        });

        Ok(warp::reply::with_status(
            reply,
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
    }
}

#[cfg(test)]
mod cors_tests {
    use crate::sources::{
        opentelemetry::request_control::RequestControl,
        util::http::cors::{CorsConfig, CorsLayer},
    };
    use http::{Method, Request, header};
    use std::convert::Infallible;
    use tower::{Layer, ServiceExt, service_fn};
    use warp::Reply;

    #[tokio::test]
    async fn cors_preflights_bypass_exhausted_otlp_admission() {
        let origin = "https://app.example.com";
        let config = CorsConfig {
            allowed_origins: vec![origin.into()],
            allowed_headers: vec![],
            max_age_secs: None,
        };
        let inner = service_fn(|_: Request<()>| async {
            Ok::<_, Infallible>(warp::reply().into_response())
        });
        // No permits models a source whose ingestion slots are all occupied.
        let admission =
            RequestControl::new(Some(0), None).http_layer(super::middleware_error_response);
        let service = CorsLayer(config.build(Method::POST).unwrap()).layer(admission.layer(inner));
        let response = service
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .header(header::ORIGIN, origin)
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .body(())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);

        let response = service
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .header(header::ORIGIN, origin)
                    .body(())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            origin
        );
    }
}
