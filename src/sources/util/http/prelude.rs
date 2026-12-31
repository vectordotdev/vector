use std::{collections::HashMap, fmt, net::SocketAddr, time::Duration};

use bytes::Bytes;
use futures::{FutureExt, TryFutureExt};
use tower::ServiceBuilder;
use tracing::Span;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::LogNamespace,
    event::{BatchNotifier, BatchStatus, BatchStatusReceiver, Event},
    internal_event::emit,
};
use vrl::{path::PathPrefix, path::ValuePath as _, value::ObjectMap};
use warp::{
    Filter,
    filters::{
        BoxedFilter,
        path::{FullPath, Tail},
    },
    http::{HeaderMap, StatusCode},
    reject::{MethodNotAllowed, Rejection},
};

use super::encoding::{capped_body, decompress_body};
use crate::{
    SourceSender,
    common::http::{ErrorMessage, server_auth::HttpServerAuthConfig},
    config::SourceContext,
    http::{KeepaliveConfig, MaxConnectionAgeLayer, build_http_trace_layer, serve},
    internal_events::{
        HttpBadRequest, HttpBytesReceived, HttpEventsReceived, HttpInternalError, StreamClosedError,
    },
    sources::util::http::HttpMethod,
    tls::{MaybeTlsSettings, TlsAcceptorReloader, TlsEnableableConfig, TlsError},
};

pub trait HttpSource: Clone + Send + Sync + 'static {
    /// Return an optional compiled CORS policy for the HTTP listener.
    #[cfg(any(feature = "sources-http_server", feature = "sources-opentelemetry"))]
    fn cors(&self) -> Option<std::sync::Arc<super::CorsPolicy>> {
        None
    }

    // This function can be defined to enrich events with additional HTTP
    // metadata. This function should be used rather than internal enrichment so
    // that accurate byte count metrics can be emitted.
    fn enrich_events(
        &self,
        _events: &mut [Event],
        _request_path: &str,
        _headers_config: &HeaderMap,
        _query_parameters: &HashMap<String, String>,
        _source_ip: Option<&SocketAddr>,
    ) {
    }

    fn log_namespace(&self) -> LogNamespace;

    fn name() -> &'static str;

    ///
    /// # Errors
    ///
    /// Returns an error if the request body cannot be decoded into events.
    fn build_events(
        &self,
        body: Bytes,
        header_map: &HeaderMap,
        query_parameters: &HashMap<String, String>,
        path: &str,
    ) -> Result<Vec<Event>, ErrorMessage>;

    /// Injects `%field` enrichment from a `custom` auth VRL program into events.
    /// Both namespaces use insert-if-empty semantics so auth enrichment never
    /// overwrites built-in source metadata (`path`, `host`, `headers`, …) that
    /// `enrich_events` already populated.
    /// Vector namespace: inserted into event metadata under `http_server.<field>` for
    ///   all event types (Log, Metric, Trace).
    /// Legacy namespace: inserted into the Log event body only (Metric/Trace are skipped).
    fn inject_auth_enrichment(&self, events: &mut [Event], enrichment: ObjectMap) {
        for event in events.iter_mut() {
            match self.log_namespace() {
                LogNamespace::Vector => {
                    // metadata_mut() dispatches to Log, Metric, and Trace so every
                    // decoded event type receives the auth enrichment fields.
                    let meta = event.metadata_mut().value_mut();
                    let source_name = Self::name();
                    for (key, value) in &enrichment {
                        let key_str = key.as_str();
                        let name_part = vrl::path!(source_name);
                        let key_part = vrl::path!(key_str);
                        let full_path = name_part.concat(key_part);
                        if meta.get(full_path.clone()).is_none() {
                            meta.insert(full_path, value.clone());
                        }
                    }
                }
                LogNamespace::Legacy => {
                    // Legacy enrichment targets the event body; only Log events have one.
                    if let Event::Log(log) = event {
                        for (key, value) in &enrichment {
                            log.try_insert(
                                (PathPrefix::Event, vrl::path!(key.as_str())),
                                value.clone(),
                            );
                        }
                    } else if !enrichment.is_empty() {
                        warn!(
                            message = "Auth metadata enrichment is not supported for trace/metric events in the legacy namespace and will be dropped. \
                                       Switch this source to the Vector namespace (`log_namespace: true`) to enable it for all event types.",
                            fields = ?enrichment.keys().collect::<Vec<_>>(),
                        );
                    }
                }
            }
        }
    }

    ///
    /// # Errors
    ///
    /// Returns an error if the content encoding is unsupported or decompression fails.
    fn decode(&self, encoding_header: Option<&str>, body: Bytes) -> Result<Bytes, ErrorMessage> {
        decompress_body(encoding_header, body)
    }

    /// Serves the acceptor held by `tls_reloader` when set, so the caller can swap in new TLS
    /// material at runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if TLS or authentication cannot be configured, or if `tls_reloader` is set
    /// but TLS is disabled.
    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[allow(clippy::too_many_arguments)]
    fn run(
        self,
        address: SocketAddr,
        path: &str,
        method: HttpMethod,
        response_code: StatusCode,
        strict_path: bool,
        tls: Option<&TlsEnableableConfig>,
        tls_reloader: Option<TlsAcceptorReloader>,
        auth: Option<&HttpServerAuthConfig>,
        cx: SourceContext,
        keepalive_settings: KeepaliveConfig,
    ) -> crate::Result<crate::sources::Source> {
        let tls = MaybeTlsSettings::from_config(tls, true)?;
        // Binding would catch this too, but only once the source runs.
        if tls_reloader.is_some() && tls.is_raw() {
            return Err(TlsError::ReloaderWithoutTls.into());
        }
        let protocol = tls.http_protocol_name();
        #[cfg(any(feature = "sources-http_server", feature = "sources-opentelemetry"))]
        let cors = self.cors();
        let auth_matcher = auth
            .map(|a| a.build(&cx.enrichment_tables, &cx.metrics_storage))
            .transpose()?;
        let path = path.to_owned();
        let acknowledgements = cx.acknowledgements;
        let enable_source_ip = self.enable_source_ip();

        Ok(Box::pin(async move {
            let method_filter: BoxedFilter<()> = match method {
                HttpMethod::Head => warp::head().boxed(),
                HttpMethod::Get => warp::get().boxed(),
                HttpMethod::Put => warp::put().boxed(),
                HttpMethod::Post => warp::post().boxed(),
                HttpMethod::Patch => warp::patch().boxed(),
                HttpMethod::Delete => warp::delete().boxed(),
                HttpMethod::Options => warp::options().boxed(),
            };

            let mut path_filter: BoxedFilter<()> = warp::any().boxed();
            for s in path.split('/').filter(|&x| !x.is_empty()) {
                path_filter = path_filter.and(warp::path(s.to_string())).boxed();
            }
            let body_filter = capped_body();

            // Every route must check the path before the method. Otherwise, a request for an unknown
            // path is rejected for its method, and gets a 405 instead of a 404.
            let svc = path_filter
                .and(warp::path::tail())
                .and_then(move |tail: Tail| async move {
                    if !strict_path || tail.as_str().is_empty() {
                        Ok(())
                    } else {
                        Err(warp::reject::not_found())
                    }
                })
                .untuple_one()
                .and(method_filter)
                .and(warp::path::full())
                .and(warp::header::optional::<String>("content-encoding"))
                .and(warp::header::headers_cloned())
                .and(body_filter)
                .and(warp::query::<HashMap<String, String>>())
                .and(warp::filters::ext::optional())
                .and_then(
                    move |path: FullPath,
                          encoding_header: Option<String>,
                          headers: HeaderMap,
                          body: Bytes,
                          query_parameters: HashMap<String, String>,
                          addr: Option<PeerAddr>| {
                        debug!(message = "Handling HTTP request.", headers = ?headers);
                        let http_path = path.as_str();
                        let events = auth_matcher
                            .as_ref()
                            .map_or(Ok(None), |a| {
                                a.handle_auth(
                                    addr.as_ref().map(|a| a.0).as_ref(),
                                    &headers,
                                    path.as_str(),
                                )
                            })
                            .and_then(|auth_enrichment| {
                                self.decode(encoding_header.as_deref(), body)
                                    .map(|body| (body, auth_enrichment))
                            })
                            .and_then(|(body, auth_enrichment)| {
                                emit(HttpBytesReceived {
                                    byte_size: body.len(),
                                    http_path,
                                    protocol,
                                });
                                self.build_events(body, &headers, &query_parameters, path.as_str())
                                    .map(|events| (events, auth_enrichment))
                            })
                            .map(|(mut events, auth_enrichment)| {
                                emit(HttpEventsReceived {
                                    count: events.len(),
                                    byte_size: events.estimated_json_encoded_size_of(),
                                    http_path,
                                    protocol,
                                });

                                self.enrich_events(
                                    &mut events,
                                    path.as_str(),
                                    &headers,
                                    &query_parameters,
                                    addr.and_then(|a| enable_source_ip.then_some(a))
                                        .map(|PeerAddr(inner_addr)| inner_addr)
                                        .as_ref(),
                                );

                                if let Some(enrichment) = auth_enrichment {
                                    self.inject_auth_enrichment(&mut events, enrichment);
                                }

                                events
                            });

                        handle_request(events, acknowledgements, response_code, cx.out.clone())
                    },
                )
                .or_else(|r: Rejection| async move {
                    // The client sent a wrong path or method, which is not an error of this
                    // component. `http_server_responses_sent_total` counts these by status.
                    let is_unmatched = r.is_not_found() || r.find::<MethodNotAllowed>().is_some();

                    // Report other errors here and not in `recover` below, where the rejection can
                    // also contain a `MethodNotAllowed` from the `/ping` route.
                    if !is_unmatched && r.find::<ErrorMessage>().is_none() {
                        emit(HttpInternalError {
                            message: &format!("Internal error: {r:?}"),
                        });
                    }
                    Err(r)
                });

            let ping = warp::path("ping").and(warp::get()).map(|| "pong");
            let routes = svc.or(ping).recover(|r: Rejection| async move {
                let error_reply = |e_msg: &ErrorMessage| {
                    warp::reply::with_status(warp::reply::json(e_msg), e_msg.status_code())
                };
                if r.is_not_found() {
                    Ok(error_reply(&ErrorMessage::new(
                        StatusCode::NOT_FOUND,
                        "Not found".to_string(),
                    )))
                } else if let Some(e_msg) = r.find::<ErrorMessage>() {
                    Ok(error_reply(e_msg))
                } else {
                    Err(r)
                }
            });

            let span = Span::current();

            info!(message = "Building HTTP server.", address = %address);

            let listener = tls
                .bind_reloadable(&address, tls_reloader)
                .await
                .inspect_err(|err| error!("An error occurred: {err:?}."))?
                .with_keepalive(keepalive_settings.tcp_keepalive);

            serve(
                listener.accept_stream(),
                cx.shutdown.map(|_| ()),
                move |conn| {
                    let remote_addr = conn.peer_addr();
                    let service = ServiceBuilder::new()
                        .layer(build_http_trace_layer(span.clone()))
                        .option_layer(keepalive_settings.max_connection_age_secs.map(|secs| {
                            MaxConnectionAgeLayer::new(
                                Duration::from_secs(secs),
                                keepalive_settings.max_connection_age_jitter_factor,
                                remote_addr,
                            )
                        }));
                    #[cfg(any(feature = "sources-http_server", feature = "sources-opentelemetry"))]
                    let service = service.option_layer(cors.clone().map(super::cors::CorsLayer));
                    service
                        .map_request(move |mut request: http::Request<_>| {
                            request.extensions_mut().insert(PeerAddr::new(remote_addr));

                            request
                        })
                        .service(warp::service(routes.clone()))
                },
            )
            .await
            .inspect_err(|err| error!("An error occurred: {err:?}."))?;

            Ok(())
        }))
    }

    fn enable_source_ip(&self) -> bool {
        false
    }
}

#[derive(Clone)]
#[repr(transparent)]
struct PeerAddr(SocketAddr);

impl PeerAddr {
    const fn new(addr: SocketAddr) -> Self {
        Self(addr)
    }
}

struct RejectShuttingDown;

impl fmt::Debug for RejectShuttingDown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("shutting down")
    }
}

impl warp::reject::Reject for RejectShuttingDown {}

async fn handle_request(
    events: Result<Vec<Event>, ErrorMessage>,
    acknowledgements: bool,
    response_code: StatusCode,
    mut out: SourceSender,
) -> Result<impl warp::Reply, Rejection> {
    match events {
        Ok(mut events) => {
            let receiver = BatchNotifier::maybe_apply_to(acknowledgements, &mut events);

            let count = events.len();
            out.send_batch(events)
                .map_err(|_| {
                    // can only fail if receiving end disconnected, so we are shutting down,
                    // probably not gracefully.
                    emit(StreamClosedError { count });
                    warp::reject::custom(RejectShuttingDown)
                })
                .and_then(|()| handle_batch_status(response_code, receiver))
                .await
        }
        Err(error) => {
            emit(HttpBadRequest::new(error.code(), error.message()));
            Err(warp::reject::custom(error))
        }
    }
}

async fn handle_batch_status(
    success_response_code: StatusCode,
    receiver: Option<BatchStatusReceiver>,
) -> Result<impl warp::Reply, Rejection> {
    match receiver {
        None => Ok(success_response_code),
        Some(receiver) => match receiver.await {
            BatchStatus::Delivered => Ok(success_response_code),
            BatchStatus::Errored => Err(warp::reject::custom(ErrorMessage::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Error delivering contents to sink".into(),
            ))),
            BatchStatus::Rejected => Err(warp::reject::custom(ErrorMessage::new(
                StatusCode::BAD_REQUEST,
                "Contents failed to deliver to sink".into(),
            ))),
        },
    }
}
