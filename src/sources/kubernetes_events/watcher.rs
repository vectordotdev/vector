//! Resumable list/watch support for Kubernetes Events.
//!
//! Unlike `kube::runtime::watcher`, this stream exposes the resource versions that are safe to
//! checkpoint and accepts a resource version from which to resume after a leader transition.

use std::time::Duration;

use async_stream::stream;
use futures::{Stream, StreamExt};
use k8s_openapi::api::events::v1::Event as KubeEvent;
use kube::{
    Api, Error as KubeError,
    api::{ListParams, WatchEvent, WatchParams},
    core::response::Status,
    runtime::watcher,
};
use tokio::time::{sleep, timeout};

use super::config::DEFAULT_WATCH_TIMEOUT_SECS;

const WATCH_EOF_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Extra time, beyond the server-side timeout, to wait for the API server before treating a
/// request or an open watch as stalled.
const CLIENT_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApplyKind {
    Added,
    Modified,
}

#[derive(Debug)]
pub(super) enum Event {
    Apply { event: KubeEvent, kind: ApplyKind },
    Delete(KubeEvent),
    Init,
    InitApply(KubeEvent),
    InitDone { resource_version: String },
    Bookmark { resource_version: String },
}

impl Event {
    /// Returns the resource version that becomes safe to persist after this event is handled.
    /// Initial-list objects do not advance progress individually because a list is an unordered
    /// snapshot; its collection resource version is committed only at `InitDone`.
    pub(super) fn checkpoint(&self) -> Option<&str> {
        match self {
            Self::Apply { event, .. } | Self::Delete(event) => {
                event.metadata.resource_version.as_deref()
            }
            Self::InitDone { resource_version } | Self::Bookmark { resource_version } => {
                Some(resource_version)
            }
            Self::Init | Self::InitApply(_) => None,
        }
    }
}

#[derive(Debug)]
pub(super) enum Error {
    InitialListFailed(KubeError),
    WatchStartFailed(KubeError),
    WatchStatus(Box<Status>),
    WatchFailed(KubeError),
    TimedOut {
        operation: &'static str,
        timeout: Duration,
    },
    NoResourceVersion,
}

impl Error {
    /// Bounded tag distinguishing this failure in `component_errors_total`.
    pub(super) const fn error_code(&self) -> &'static str {
        match self {
            Self::InitialListFailed(_) => "initial_list_failed",
            Self::WatchStartFailed(_) => "watch_start_failed",
            Self::WatchStatus(_) => "watch_status",
            Self::WatchFailed(_) => "watch_failed",
            Self::TimedOut { .. } => "watch_timed_out",
            Self::NoResourceVersion => "no_resource_version",
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InitialListFailed(error) => {
                write!(formatter, "failed to perform initial object list: {error}")
            }
            Self::WatchStartFailed(error) => {
                write!(formatter, "failed to start watching object: {error}")
            }
            Self::WatchStatus(error) => {
                write!(
                    formatter,
                    "error returned by apiserver during watch: {error}"
                )
            }
            Self::WatchFailed(error) => write!(formatter, "watch stream failed: {error}"),
            Self::TimedOut { operation, timeout } => write!(
                formatter,
                "{operation} received no data from the Kubernetes API for {}s",
                timeout.as_secs()
            ),
            Self::NoResourceVersion => {
                formatter.write_str("no metadata.resourceVersion in Kubernetes API response")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InitialListFailed(error)
            | Self::WatchStartFailed(error)
            | Self::WatchFailed(error) => Some(error),
            Self::WatchStatus(error) => Some(error.as_ref()),
            Self::TimedOut { .. } | Self::NoResourceVersion => None,
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn resumable_watcher(
    api: Api<KubeEvent>,
    config: watcher::Config,
    initial_resource_version: Option<String>,
) -> impl Stream<Item = Result<Event, Error>> + Send {
    // The Kubernetes client has no read timeout, so a connection that stops delivering data
    // without closing would otherwise block forever. The API server ends each request within the
    // server-side timeout, so anything silent for longer than that is treated as stalled.
    let client_timeout = Duration::from_secs(u64::from(
        config.timeout.unwrap_or(DEFAULT_WATCH_TIMEOUT_SECS),
    )) + CLIENT_TIMEOUT_GRACE;

    stream! {
        let mut resource_version = resumable_resource_version(initial_resource_version);

        'restart: loop {
            if resource_version.is_none() {
                let mut continue_token = None;
                let mut collection_resource_version = None;
                let mut init_emitted = false;

                loop {
                    let params = list_params(&config, continue_token.as_deref());
                    let list = match timeout(client_timeout, api.list(&params)).await {
                        Ok(Ok(list)) => list,
                        Ok(Err(error)) => {
                            yield Err(Error::InitialListFailed(error));
                            continue 'restart;
                        }
                        Err(_) => {
                            yield Err(Error::TimedOut {
                                operation: "initial object list",
                                timeout: client_timeout,
                            });
                            continue 'restart;
                        }
                    };

                    if let Some(version) = list.metadata.resource_version.filter(|v| !v.is_empty()) {
                        collection_resource_version = Some(version);
                    }
                    continue_token = list.metadata.continue_.filter(|v| !v.is_empty());

                    if continue_token.is_none() && collection_resource_version.is_none() {
                        yield Err(Error::NoResourceVersion);
                        continue 'restart;
                    }

                    if !init_emitted {
                        yield Ok(Event::Init);
                        init_emitted = true;
                    }

                    for event in list.items {
                        yield Ok(Event::InitApply(event));
                    }

                    if continue_token.is_none() {
                        break;
                    }
                }

                let version = collection_resource_version
                    .expect("collection resource version verified before breaking list loop");

                resource_version = Some(version.clone());
                yield Ok(Event::InitDone {
                    resource_version: version,
                });
            }

            let version = resource_version
                .as_deref()
                .expect("resource version is set after initial list");
            // kube-client does not check the HTTP status when opening a watch, so an API server
            // `410 Gone` response normally surfaces in-stream as `Err(KubeError::Api)` below. A
            // client middleware can still fail the request itself with that error; a stale
            // resourceVersion must lead to a fresh list on either path instead of retrying forever.
            let mut watch = match timeout(client_timeout, api.watch(&watch_params(&config), version)).await {
                Ok(Ok(watch)) => Box::pin(watch),
                Ok(Err(error)) => {
                    if is_gone_error(&error) {
                        resource_version = None;
                    }
                    yield Err(Error::WatchStartFailed(error));
                    continue;
                }
                Err(_) => {
                    yield Err(Error::TimedOut {
                        operation: "watch request",
                        timeout: client_timeout,
                    });
                    continue;
                }
            };

            loop {
                let result = match timeout(client_timeout, watch.next()).await {
                    Ok(Some(result)) => result,
                    Ok(None) => break,
                    Err(_) => {
                        // Reconnect from the retained resource version.
                        yield Err(Error::TimedOut {
                            operation: "watch",
                            timeout: client_timeout,
                        });
                        continue 'restart;
                    }
                };

                match result {
                    Ok(WatchEvent::Added(event)) => {
                        let Some(version) = event.metadata.resource_version.clone().filter(|v| !v.is_empty()) else {
                            resource_version = None;
                            yield Err(Error::NoResourceVersion);
                            continue 'restart;
                        };
                        resource_version = Some(version);
                        yield Ok(Event::Apply {
                            event,
                            kind: ApplyKind::Added,
                        });
                    }
                    Ok(WatchEvent::Modified(event)) => {
                        let Some(version) = event.metadata.resource_version.clone().filter(|v| !v.is_empty()) else {
                            resource_version = None;
                            yield Err(Error::NoResourceVersion);
                            continue 'restart;
                        };
                        resource_version = Some(version);
                        yield Ok(Event::Apply {
                            event,
                            kind: ApplyKind::Modified,
                        });
                    }
                    Ok(WatchEvent::Deleted(event)) => {
                        let Some(version) = event.metadata.resource_version.clone().filter(|v| !v.is_empty()) else {
                            resource_version = None;
                            yield Err(Error::NoResourceVersion);
                            continue 'restart;
                        };
                        resource_version = Some(version);
                        yield Ok(Event::Delete(event));
                    }
                    Ok(WatchEvent::Bookmark(bookmark)) => {
                        let version = bookmark.metadata.resource_version;
                        if version.is_empty() {
                            resource_version = None;
                            yield Err(Error::NoResourceVersion);
                            continue 'restart;
                        }
                        resource_version = Some(version.clone());
                        yield Ok(Event::Bookmark {
                            resource_version: version,
                        });
                    }
                    Ok(WatchEvent::Error(status)) => {
                        if status.code == 410 {
                            resource_version = None;
                        }
                        yield Err(Error::WatchStatus(status));
                        continue 'restart;
                    }
                    Err(error) => {
                        if is_gone_error(&error) {
                            resource_version = None;
                        }
                        yield Err(Error::WatchFailed(error));
                        continue 'restart;
                    }
                }
            }

            // A normal watch timeout and a proxy repeatedly returning an empty response both end
            // as a clean EOF. Delay reconnecting so the latter cannot create a tight request loop.
            sleep(WATCH_EOF_RETRY_DELAY).await;
        }
    }
}

fn list_params(config: &watcher::Config, continue_token: Option<&str>) -> ListParams {
    ListParams {
        label_selector: config.label_selector.clone(),
        field_selector: config.field_selector.clone(),
        timeout: config.timeout,
        limit: config.page_size,
        continue_token: continue_token.map(ToString::to_string),
        version_match: None,
        resource_version: None,
    }
}

fn watch_params(config: &watcher::Config) -> WatchParams {
    WatchParams {
        label_selector: config.label_selector.clone(),
        field_selector: config.field_selector.clone(),
        timeout: config.timeout,
        bookmarks: true,
        send_initial_events: false,
    }
}

fn is_gone_error(error: &KubeError) -> bool {
    matches!(error, KubeError::Api(status) if status.code == 410)
}

/// Resource versions `"0"` (which asks for unordered full state) and the empty string carry no
/// position in the watch history, so resuming from either is treated as having no checkpoint.
fn resumable_resource_version(version: Option<String>) -> Option<String> {
    version.filter(|version| {
        let version = version.trim();
        !version.is_empty() && version != "0"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::kubernetes_events::test_util::make_event;
    use chrono::Utc;
    use http::{Request, Response, header::CONTENT_TYPE};
    use kube::{Client, client::Body};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::service_fn;

    fn json_response(value: impl Into<Vec<u8>>) -> Response<Body> {
        Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(value.into()))
            .unwrap()
    }

    /// Decoded value of the `name` query parameter on a request URI.
    fn query_param(uri: &str, name: &str) -> Option<String> {
        let query = uri.split_once('?').map_or("", |(_, query)| query);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == name {
                return Some(value.into_owned());
            }
        }
        None
    }

    #[test]
    fn only_complete_progress_markers_are_checkpointed() {
        let init_apply = Event::InitApply(make_event("uid", "10", Utc::now()));
        assert_eq!(init_apply.checkpoint(), None);

        let init_done = Event::InitDone {
            resource_version: "20".to_string(),
        };
        assert_eq!(init_done.checkpoint(), Some("20"));

        let apply = Event::Apply {
            event: make_event("uid", "21", Utc::now()),
            kind: ApplyKind::Modified,
        };
        assert_eq!(apply.checkpoint(), Some("21"));

        let bookmark = Event::Bookmark {
            resource_version: "22".to_string(),
        };
        assert_eq!(bookmark.checkpoint(), Some("22"));
    }

    #[tokio::test]
    async fn resumes_watch_from_persisted_resource_version() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                requests.lock().unwrap().push(request.uri().to_string());
                let event = make_event("uid", "41", Utc::now());
                let body = format!(
                    "{}\n",
                    serde_json::json!({ "type": "MODIFIED", "object": event })
                );
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let event = events.next().await.unwrap().unwrap();
        assert!(matches!(
            event,
            Event::Apply {
                kind: ApplyKind::Modified,
                ..
            }
        ));
        assert_eq!(event.checkpoint(), Some("41"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("watch=true"));
        assert!(requests[0].contains("resourceVersion=40"));
    }

    #[tokio::test]
    async fn zero_or_empty_resource_version_starts_with_a_list() {
        for version in ["", "  ", "0", " 0 "] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let service = {
                let requests = Arc::clone(&requests);
                service_fn(move |request: Request<Body>| {
                    requests.lock().unwrap().push(request.uri().to_string());
                    let body = serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [],
                    })
                    .to_string();
                    async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
                })
            };
            let api = Api::all(Client::new(service, "default"));
            let mut events = Box::pin(resumable_watcher(
                api,
                watcher::Config::default(),
                Some(version.to_string()),
            ));

            assert!(
                matches!(events.next().await.unwrap().unwrap(), Event::Init),
                "resource version {version:?} should start with an initial list"
            );
            let requests = requests.lock().unwrap();
            assert!(!requests[0].contains("watch=true"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clean_watch_eof_delays_before_reconnecting() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let request_count = Arc::clone(&request_count);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let body = if request_number == 0 {
                    Vec::new()
                } else {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "MODIFIED",
                            "object": make_event("uid", "41", Utc::now()),
                        })
                    )
                    .into_bytes()
                };
                async move { Ok::<_, std::io::Error>(json_response(body)) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));
        let started_at = tokio::time::Instant::now();

        let event = events.next().await.unwrap().unwrap();

        assert!(matches!(event, Event::Apply { .. }));
        assert!(started_at.elapsed() >= WATCH_EOF_RETRY_DELAY);
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_watch_reconnects_from_retained_resource_version() {
        use bytes::Bytes;
        use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};

        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let mut requests = requests.lock().unwrap();
                requests.push(request.uri().to_string());
                let body: BoxBody<Bytes, std::io::Error> = if requests.len() == 1 {
                    // The watch is established but never sends data or closes.
                    BodyExt::boxed(StreamBody::new(futures::stream::pending()))
                } else {
                    let line = format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "MODIFIED",
                            "object": make_event("uid", "41", Utc::now()),
                        })
                    );
                    Full::new(Bytes::from(line))
                        .map_err(|never| match never {})
                        .boxed()
                };
                let response = Response::builder()
                    .header(CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap();
                async move { Ok::<_, std::io::Error>(response) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default().timeout(10);
        let mut events = Box::pin(resumable_watcher(api, config, Some("40".to_string())));

        let error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            Error::TimedOut {
                operation: "watch",
                ..
            }
        ));

        let event = events.next().await.unwrap().unwrap();
        assert_eq!(event.checkpoint(), Some("41"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("watch=true"));
        assert!(requests[1].contains("resourceVersion=40"));
    }

    #[tokio::test]
    async fn cold_list_commits_collection_version_before_watching() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let body = if request_number == 0 {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [make_event("listed", "45", Utc::now())],
                    })
                    .to_string()
                } else {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "ADDED",
                            "object": make_event("watched", "51", Utc::now()),
                        })
                    )
                };
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(api, watcher::Config::default(), None));

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));

        let listed = events.next().await.unwrap().unwrap();
        assert!(matches!(listed, Event::InitApply(_)));
        assert_eq!(listed.checkpoint(), None);

        let init_done = events.next().await.unwrap().unwrap();
        assert_eq!(init_done.checkpoint(), Some("50"));

        let watched = events.next().await.unwrap().unwrap();
        assert!(matches!(
            watched,
            Event::Apply {
                kind: ApplyKind::Added,
                ..
            }
        ));
        assert_eq!(watched.checkpoint(), Some("51"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].contains("watch=true"));
        assert!(requests[1].contains("watch=true"));
        assert!(requests[1].contains("resourceVersion=50"));
    }

    #[tokio::test]
    async fn expired_resource_version_falls_back_to_a_fresh_list() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let body = if request_number == 0 {
                    serde_json::json!({
                        "type": "ERROR",
                        "object": {
                            "apiVersion": "v1",
                            "kind": "Status",
                            "status": "Failure",
                            "message": "too old resource version: 40",
                            "reason": "Gone",
                            "code": 410,
                        },
                    })
                    .to_string()
                        + "\n"
                } else {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [],
                    })
                    .to_string()
                };
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(error, Error::WatchStatus(status) if status.code == 410));
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("watch=true"));
        assert!(requests[0].contains("resourceVersion=40"));
        assert!(!requests[1].contains("watch=true"));
        assert!(!requests[1].contains("resourceVersion="));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_initial_lists_preserve_backoff_without_emitting_init() {
        use http::StatusCode;
        use kube::runtime::WatchStreamExt;

        let request_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let request_count = Arc::clone(&request_count);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let response = if request_number < 5 {
                    Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "apiVersion": "v1",
                                "kind": "Status",
                                "status": "Failure",
                                "message": "forbidden",
                                "reason": "Forbidden",
                                "code": 403,
                            })
                            .to_string()
                            .into_bytes(),
                        ))
                        .unwrap()
                } else {
                    json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "50" },
                            "items": [],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                };
                async move { Ok::<_, std::io::Error>(response) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events =
            Box::pin(resumable_watcher(api, watcher::Config::default(), None).default_backoff());
        let started_at = tokio::time::Instant::now();

        for _ in 0..5 {
            let error = events.next().await.unwrap().unwrap_err();
            assert!(matches!(error, Error::InitialListFailed(_)));
        }

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );
        // default_backoff starts at 800ms and doubles; 5 consecutive failures must back off
        // well beyond 5 * initial delay if no Ok(Event::Init) resets the backoff state.
        assert!(
            started_at.elapsed() >= Duration::from_secs(10),
            "expected exponential backoff across failed lists, got {:?}",
            started_at.elapsed()
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn http_410_watch_response_falls_back_to_a_fresh_list() {
        use http::StatusCode;

        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let response = if request_number == 0 {
                    Response::builder()
                        .status(StatusCode::GONE)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "apiVersion": "v1",
                                "kind": "Status",
                                "status": "Failure",
                                "message": "too old resource version: 40",
                                "reason": "Gone",
                                "code": 410,
                            })
                            .to_string()
                            .into_bytes(),
                        ))
                        .unwrap()
                } else {
                    json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "50" },
                            "items": [],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                };
                async move { Ok::<_, std::io::Error>(response) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            Error::WatchFailed(KubeError::Api(status)) if status.code == 410
        ));
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("watch=true"));
        assert!(requests[0].contains("resourceVersion=40"));
        assert!(!requests[1].contains("watch=true"));
        assert!(!requests[1].contains("resourceVersion="));
    }

    #[tokio::test]
    async fn watch_start_410_error_falls_back_to_a_fresh_list() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let result = if request_number == 0 {
                    // A middleware failing the request, rather than the API server's response
                    // body, reports the `410 Gone` from `Api::watch` itself.
                    Err(KubeError::Api(
                        Status::failure("too old resource version: 40", "Gone")
                            .with_code(410)
                            .boxed(),
                    ))
                } else {
                    Ok(json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "50" },
                            "items": [],
                        })
                        .to_string()
                        .into_bytes(),
                    ))
                };
                async move { result }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(
            error,
            Error::WatchStartFailed(KubeError::Api(status)) if status.code == 410
        ));
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("watch=true"));
        assert!(requests[0].contains("resourceVersion=40"));
        assert!(!requests[1].contains("watch=true"));
        assert!(!requests[1].contains("resourceVersion="));
    }

    #[tokio::test(start_paused = true)]
    async fn bookmark_advances_the_resume_point() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = if request_number == 0 {
                    let modified = serde_json::json!({
                        "type": "MODIFIED",
                        "object": make_event("uid", "41", Utc::now()),
                    });
                    let bookmark = serde_json::json!({
                        "type": "BOOKMARK",
                        "object": {
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "Event",
                            "metadata": { "resourceVersion": "45" },
                        },
                    });
                    format!("{modified}\n{bookmark}\n")
                } else {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "MODIFIED",
                            "object": make_event("uid", "46", Utc::now()),
                        })
                    )
                };
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let modified = events.next().await.unwrap().unwrap();
        assert_eq!(modified.checkpoint(), Some("41"));

        let bookmark = events.next().await.unwrap().unwrap();
        assert!(
            matches!(&bookmark, Event::Bookmark { resource_version } if resource_version == "45")
        );
        assert_eq!(bookmark.checkpoint(), Some("45"));

        // The clean EOF reconnects after the EOF delay from the bookmark, not from the last
        // object seen, so a resumed watch skips the events between 41 and 45.
        let reconnected = events.next().await.unwrap().unwrap();
        assert_eq!(reconnected.checkpoint(), Some("46"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(query_param(&requests[1], "watch").as_deref(), Some("true"));
        assert_eq!(
            query_param(&requests[1], "resourceVersion").as_deref(),
            Some("45")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delete_advances_the_resume_point() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = if request_number == 0 {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "DELETED",
                            "object": make_event("uid", "47", Utc::now()),
                        })
                    )
                } else {
                    format!(
                        "{}\n",
                        serde_json::json!({
                            "type": "MODIFIED",
                            "object": make_event("uid", "48", Utc::now()),
                        })
                    )
                };
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(
            api,
            watcher::Config::default(),
            Some("40".to_string()),
        ));

        let deleted = events.next().await.unwrap().unwrap();
        assert!(matches!(deleted, Event::Delete(_)));
        assert_eq!(deleted.checkpoint(), Some("47"));

        let reconnected = events.next().await.unwrap().unwrap();
        assert_eq!(reconnected.checkpoint(), Some("48"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(query_param(&requests[1], "watch").as_deref(), Some("true"));
        assert_eq!(
            query_param(&requests[1], "resourceVersion").as_deref(),
            Some("47")
        );
    }

    #[tokio::test]
    async fn paginated_initial_list_commits_after_the_last_page() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = if request_number == 0 {
                    // Only the final page of a list carries the collection version the watcher
                    // resumes from.
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "continue": "page-2" },
                        "items": [make_event("first", "45", Utc::now())],
                    })
                } else {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "60" },
                        "items": [make_event("second", "46", Utc::now())],
                    })
                };
                let body = body.to_string();
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(api, watcher::Config::default(), None));

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));

        let first = events.next().await.unwrap().unwrap();
        assert!(
            matches!(&first, Event::InitApply(event) if event.metadata.uid.as_deref() == Some("first"))
        );
        assert_eq!(first.checkpoint(), None);

        let second = events.next().await.unwrap().unwrap();
        assert!(
            matches!(&second, Event::InitApply(event) if event.metadata.uid.as_deref() == Some("second"))
        );

        let init_done = events.next().await.unwrap().unwrap();
        assert!(
            matches!(&init_done, Event::InitDone { resource_version } if resource_version == "60")
        );
        assert_eq!(init_done.checkpoint(), Some("60"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(query_param(&requests[0], "watch"), None);
        assert_eq!(query_param(&requests[0], "continue"), None);
        assert_eq!(query_param(&requests[0], "limit").as_deref(), Some("500"));
        assert_eq!(
            query_param(&requests[1], "continue").as_deref(),
            Some("page-2")
        );
        assert_eq!(query_param(&requests[1], "limit").as_deref(), Some("500"));
        assert_eq!(query_param(&requests[1], "resourceVersion"), None);
    }

    #[tokio::test]
    async fn expired_continue_token_restarts_the_initial_list() {
        use http::StatusCode;

        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let response = if request_number == 0 {
                    json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "continue": "expired" },
                            "items": [make_event("first", "45", Utc::now())],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else if request_number == 1 {
                    Response::builder()
                        .status(StatusCode::GONE)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "apiVersion": "v1",
                                "kind": "Status",
                                "status": "Failure",
                                "message": "continue token expired",
                                "reason": "Gone",
                                "code": 410,
                            })
                            .to_string()
                            .into_bytes(),
                        ))
                        .unwrap()
                } else {
                    json_response(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "60" },
                            "items": [make_event("first", "45", Utc::now())],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                };
                async move { Ok::<_, std::io::Error>(response) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(api, watcher::Config::default(), None));

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            Event::InitApply(_)
        ));

        let error = events.next().await.unwrap().unwrap_err();
        assert!(matches!(
            &error,
            Error::InitialListFailed(KubeError::Api(status)) if status.code == 410
        ));

        // The restart lists from the first page again rather than retrying the stale token.
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            Event::InitApply(_)
        ));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("60")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(query_param(&requests[0], "continue"), None);
        assert_eq!(
            query_param(&requests[1], "continue").as_deref(),
            Some("expired")
        );
        assert_eq!(query_param(&requests[2], "continue"), None);
        assert_eq!(query_param(&requests[2], "resourceVersion"), None);
    }

    #[tokio::test]
    async fn non_gone_watch_status_keeps_the_resource_version() {
        for code in [500_u16, 504_u16] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let service = {
                let requests = Arc::clone(&requests);
                service_fn(move |request: Request<Body>| {
                    let request_number = {
                        let mut requests = requests.lock().unwrap();
                        requests.push(request.uri().to_string());
                        requests.len() - 1
                    };
                    let body = if request_number == 0 {
                        let (reason, message) = if code == 504 {
                            ("Timeout", "too large resource version: 40, active: 30")
                        } else {
                            (
                                "InternalError",
                                "an error on the server has prevented the request",
                            )
                        };
                        format!(
                            "{}\n",
                            serde_json::json!({
                                "type": "ERROR",
                                "object": {
                                    "apiVersion": "v1",
                                    "kind": "Status",
                                    "status": "Failure",
                                    "message": message,
                                    "reason": reason,
                                    "code": code,
                                },
                            })
                        )
                    } else {
                        format!(
                            "{}\n",
                            serde_json::json!({
                                "type": "MODIFIED",
                                "object": make_event("uid", "42", Utc::now()),
                            })
                        )
                    };
                    async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
                })
            };
            let api = Api::all(Client::new(service, "default"));
            let mut events = Box::pin(resumable_watcher(
                api,
                watcher::Config::default(),
                Some("40".to_string()),
            ));

            let error = events.next().await.unwrap().unwrap_err();
            assert!(
                matches!(&error, Error::WatchStatus(status) if status.code == code),
                "expected a watch status error for code {code}, got {error:?}"
            );

            // Only `410 Gone` invalidates the position in the watch history; everything else
            // resumes the watch where it left off instead of relisting.
            let reconnected = events.next().await.unwrap().unwrap();
            assert_eq!(reconnected.checkpoint(), Some("42"));

            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(
                query_param(&requests[1], "watch").as_deref(),
                Some("true"),
                "code {code} must re-watch"
            );
            assert_eq!(
                query_param(&requests[1], "resourceVersion").as_deref(),
                Some("40"),
                "code {code} must keep the retained resource version"
            );
        }
    }

    #[tokio::test]
    async fn config_selectors_and_timeout_are_sent_with_list_and_watch() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let request_count = Arc::clone(&request_count);
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                requests.lock().unwrap().push(request.uri().to_string());
                let body = if request_number == 0 {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [],
                    })
                } else {
                    serde_json::json!({
                        "type": "ADDED",
                        "object": make_event("watched", "51", Utc::now()),
                    })
                };
                let body = body.to_string();
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default()
            .fields("reason=Backoff")
            .labels("app=vector")
            .timeout(30);
        let mut events = Box::pin(resumable_watcher(api, config, None));

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );
        assert!(matches!(
            events.next().await.unwrap().unwrap(),
            Event::Apply {
                kind: ApplyKind::Added,
                ..
            }
        ));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let list = &requests[0];
        let watch = &requests[1];

        assert_eq!(query_param(list, "watch"), None);
        assert_eq!(
            query_param(list, "fieldSelector").as_deref(),
            Some("reason=Backoff")
        );
        assert_eq!(
            query_param(list, "labelSelector").as_deref(),
            Some("app=vector")
        );

        assert_eq!(query_param(watch, "watch").as_deref(), Some("true"));
        assert_eq!(query_param(watch, "resourceVersion").as_deref(), Some("50"));
        assert_eq!(
            query_param(watch, "fieldSelector").as_deref(),
            Some("reason=Backoff")
        );
        assert_eq!(
            query_param(watch, "labelSelector").as_deref(),
            Some("app=vector")
        );
        assert_eq!(
            query_param(watch, "allowWatchBookmarks").as_deref(),
            Some("true")
        );
        assert_eq!(query_param(watch, "timeoutSeconds").as_deref(), Some("30"));
    }
}
