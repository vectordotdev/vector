#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
use std::fs::remove_file;
use std::{collections::HashMap, fmt, net::SocketAddr, time::Duration};

use bytes::Bytes;
use futures::{FutureExt, TryFutureExt};
#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
use tokio::net::UnixListener;
#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
use tokio_stream::wrappers::UnixListenerStream;
use tower::ServiceBuilder;
use tracing::Span;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::{LogNamespace, SourceAcknowledgementsConfig},
    configurable::configurable_component,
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
    reject::Rejection,
};

use super::encoding::{capped_body, decompress_body};
#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
use crate::internal_events::UnixSocketFileDeleteError;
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

#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
use crate::sources::util::{change_socket_ownership, change_socket_permissions};

/// Configuration for listening on a Unix domain socket.
#[configurable_component]
#[derive(Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UnixSocketConfig {
    /// The Unix domain socket path to listen for connections on.
    #[configurable(metadata(docs::examples = "/var/run/vector-http.sock"))]
    pub path: std::path::PathBuf,

    /// Unix file mode bits to apply to the Unix socket file.
    ///
    /// Note: The file mode value can be specified in any numeric format supported by your configuration
    /// language, but it is most intuitive to use an octal number.
    #[configurable(metadata(docs::examples = 0o660))]
    #[configurable(metadata(docs::examples = 0o666))]
    #[serde(default)]
    pub file_mode: Option<u32>,

    /// User ID to own the Unix socket file.
    #[configurable(metadata(docs::examples = 1000))]
    #[serde(default)]
    pub file_uid: Option<u32>,

    /// Group ID to own the Unix socket file.
    #[configurable(metadata(docs::examples = 1000))]
    #[serde(default)]
    pub file_gid: Option<u32>,
}

pub trait HttpSource: Clone + Send + Sync + 'static {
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
        address: Option<SocketAddr>,
        #[cfg(unix)] socket: Option<&UnixSocketConfig>,
        path: &str,
        method: HttpMethod,
        response_code: StatusCode,
        strict_path: bool,
        tls: Option<&TlsEnableableConfig>,
        tls_reloader: Option<TlsAcceptorReloader>,
        auth: Option<&HttpServerAuthConfig>,
        cx: SourceContext,
        acknowledgements: SourceAcknowledgementsConfig,
        keepalive_settings: KeepaliveConfig,
    ) -> crate::Result<crate::sources::Source> {
        #[cfg(unix)]
        if socket.is_some() && tls.and_then(|config| config.enabled).unwrap_or(false) {
            return Err("`tls` cannot be used when `socket` is configured.".into());
        }
        #[cfg(all(
            unix,
            not(any(feature = "sources-socket", feature = "sources-utils-net-unix"))
        ))]
        if socket.is_some() {
            return Err("Unix socket support is not enabled in this build.".into());
        }
        #[cfg(all(
            unix,
            any(feature = "sources-socket", feature = "sources-utils-net-unix")
        ))]
        let socket = socket.cloned();

        let tls = MaybeTlsSettings::from_config(tls, true)?;
        // Binding would catch this too, but only once the source runs.
        if tls_reloader.is_some() && tls.is_raw() {
            return Err(TlsError::ReloaderWithoutTls.into());
        }
        let protocol = tls.http_protocol_name();
        let auth_matcher = auth
            .map(|a| a.build(&cx.enrichment_tables, &cx.metrics_storage))
            .transpose()?;
        let path = path.to_owned();
        let acknowledgements = cx.do_acknowledgements(acknowledgements);
        let enable_source_ip = self.enable_source_ip();

        Ok(Box::pin(async move {
            let mut filter: BoxedFilter<()> = match method {
                HttpMethod::Head => warp::head().boxed(),
                HttpMethod::Get => warp::get().boxed(),
                HttpMethod::Put => warp::put().boxed(),
                HttpMethod::Post => warp::post().boxed(),
                HttpMethod::Patch => warp::patch().boxed(),
                HttpMethod::Delete => warp::delete().boxed(),
                HttpMethod::Options => warp::options().boxed(),
            };

            for s in path.split('/').filter(|&x| !x.is_empty()) {
                filter = filter.and(warp::path(s.to_string())).boxed();
            }
            let body_filter = capped_body();

            let svc = filter
                .and(warp::path::tail())
                .and_then(move |tail: Tail| async move {
                    if !strict_path || tail.as_str().is_empty() {
                        Ok(())
                    } else {
                        emit(HttpInternalError {
                            message: "Path not found.",
                        });
                        Err(warp::reject::custom(ErrorMessage::new(
                            StatusCode::NOT_FOUND,
                            "Not found".to_string(),
                        )))
                    }
                })
                .untuple_one()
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
                );

            let ping = warp::get().and(warp::path("ping")).map(|| "pong");
            let routes = svc.or(ping).recover(|r: Rejection| async move {
                if let Some(e_msg) = r.find::<ErrorMessage>() {
                    let json = warp::reply::json(e_msg);
                    Ok(warp::reply::with_status(json, e_msg.status_code()))
                } else {
                    //other internal error - will return 500 internal server error
                    emit(HttpInternalError {
                        message: &format!("Internal error: {r:?}"),
                    });
                    Err(r)
                }
            });

            let span = Span::current();
            if let Some(address) = address {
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
                        ServiceBuilder::new()
                            .layer(build_http_trace_layer(span.clone()))
                            .option_layer(keepalive_settings.max_connection_age_secs.map(|secs| {
                                MaxConnectionAgeLayer::new(
                                    Duration::from_secs(secs),
                                    keepalive_settings.max_connection_age_jitter_factor,
                                    remote_addr,
                                )
                            }))
                            .map_request(move |mut request: http::Request<_>| {
                                request.extensions_mut().insert(PeerAddr::new(remote_addr));

                                request
                            })
                            .service(warp::service(routes.clone()))
                    },
                )
                .await
                .inspect_err(|err| error!("An error occurred: {err:?}."))?;
            } else {
                #[cfg(all(
                    unix,
                    any(feature = "sources-socket", feature = "sources-utils-net-unix")
                ))]
                if let Some(UnixSocketConfig {
                    path,
                    file_mode,
                    file_uid,
                    file_gid,
                }) = socket
                {
                    let listener = UnixListener::bind(&path).inspect_err(|err| {
                        error!(message = "Failed to bind Unix socket.", ?path, %err);
                    })?;

                    if let Err(error) = change_socket_ownership(&path, file_uid, file_gid) {
                        error!(message = "Failed to set socket ownership.", ?path, %error);
                        return Err(error);
                    }

                    if let Err(error) = change_socket_permissions(&path, file_mode) {
                        error!(message = "Failed to set socket permissions.", ?path, %error);
                        return Err(error);
                    }

                    info!(message = "Building HTTP server.", path = %path.display());

                    // Removes the socket file even if the topology drops this future before
                    // `serve` finishes draining connections.
                    let _socket_file = SocketFileGuard(&path);

                    serve(
                        UnixListenerStream::new(listener),
                        cx.shutdown.map(|_| ()),
                        move |_conn| {
                            ServiceBuilder::new()
                                .layer(build_http_trace_layer(span.clone()))
                                .service(warp::service(routes.clone()))
                        },
                    )
                    .await
                    .inspect_err(|err| error!("An error occurred: {err:?}."))?;
                }
            }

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

#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
struct SocketFileGuard<'a>(&'a std::path::Path);

#[cfg(all(
    unix,
    any(feature = "sources-socket", feature = "sources-utils-net-unix")
))]
impl Drop for SocketFileGuard<'_> {
    fn drop(&mut self) {
        if let Err(error) = remove_file(self.0) {
            emit(UnixSocketFileDeleteError {
                path: self.0,
                error,
            });
        }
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
