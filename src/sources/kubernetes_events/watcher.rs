//! Resumable list/watch support for Kubernetes Events.
//!
//! Unlike `kube::runtime::watcher`, this stream exposes the resource versions that are safe to
//! checkpoint and accepts a resource version from which to resume after a leader transition.

use std::{io, time::Duration};

use async_stream::stream;
use futures::{Stream, StreamExt, TryStreamExt};
use http_body_util::BodyExt;
use k8s_openapi::api::events::v1::Event as KubeEvent;
use kube::{
    Api, Client, Error as KubeError,
    api::{ListParams, WatchEvent, WatchParams},
    client::Body,
    core::{Request as KubeRequest, response::Status},
    runtime::watcher,
};
use tokio::{
    io::AsyncBufReadExt,
    time::{sleep, timeout},
};
use tokio_util::io::StreamReader;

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

/// Watch stream failures. [`WatchErrorCode`] mirrors the variants as bounded `error_code` tags.
#[derive(Debug, strum::EnumDiscriminants)]
#[strum_discriminants(
    name(WatchErrorCode),
    vis(pub(crate)),
    derive(strum::IntoStaticStr),
    strum(serialize_all = "snake_case")
)]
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

/// Lists and then watches Events, resuming from `initial_resource_version` when it is set.
///
/// Only the `label_selector`, `field_selector`, `timeout`, and `page_size` fields of `config` are
/// used. `list_semantic`, `initial_list_strategy`, and `bookmarks` are ignored: lists always read
/// the latest state, the initial state always comes from a list, and bookmarks are always
/// requested so quiet streams keep advancing their checkpoint.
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
    // `api` keeps serving the list requests; watches go through `open_watch` on the same client.
    let client = api.clone().into_client();
    let resource_url = api.resource_url().to_owned();

    stream! {
        let mut resource_version = resumable_resource_version(initial_resource_version);

        'restart: loop {
            if resource_version.is_none() {
                let mut init = std::pin::pin!(initial_list_stream(&api, &config, client_timeout));
                while let Some(item) = init.next().await {
                    match item {
                        Ok(Event::InitDone {
                            resource_version: version,
                        }) => {
                            resource_version = Some(version.clone());
                            yield Ok(Event::InitDone {
                                resource_version: version,
                            });
                        }
                        Ok(event) => yield Ok(event),
                        Err(error) => {
                            yield Err(error);
                            continue 'restart;
                        }
                    }
                }
            }

            let version = resource_version
                .as_deref()
                .expect("resource version is set after initial list");
            // Both an HTTP `410 Gone` response and a client middleware failing the request with
            // one end up here; a stale resourceVersion must lead to a fresh list instead of
            // retrying forever.
            let mut watch = match timeout(
                client_timeout,
                open_watch(&client, &resource_url, &watch_params(&config), version),
            )
            .await
            {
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

                match handle_watch_item(result, &mut resource_version) {
                    Ok(event) => yield Ok(event),
                    Err(error) => {
                        yield Err(error);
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

fn initial_list_stream<'a>(
    api: &'a Api<KubeEvent>,
    config: &'a watcher::Config,
    client_timeout: Duration,
) -> impl Stream<Item = Result<Event, Error>> + Send + 'a {
    stream! {
        let mut continue_token = None;
        let mut collection_resource_version = None;
        let mut init_emitted = false;

        loop {
            let params = list_params(config, continue_token.as_deref());
            let list = match timeout(client_timeout, api.list(&params)).await {
                Ok(Ok(list)) => list,
                Ok(Err(error)) => {
                    yield Err(Error::InitialListFailed(error));
                    return;
                }
                Err(_) => {
                    yield Err(Error::TimedOut {
                        operation: "initial object list",
                        timeout: client_timeout,
                    });
                    return;
                }
            };

            if let Some(version) = list.metadata.resource_version.filter(|v| !v.is_empty()) {
                collection_resource_version = Some(version);
            }
            continue_token = list.metadata.continue_.filter(|v| !v.is_empty());

            if continue_token.is_none() && collection_resource_version.is_none() {
                yield Err(Error::NoResourceVersion);
                return;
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

        yield Ok(Event::InitDone {
            resource_version: version,
        });
    }
}

fn update_resource_version(
    version: Option<&str>,
    resource_version: &mut Option<String>,
) -> Result<(), Error> {
    if let Some(version) = version.filter(|v| !v.is_empty()) {
        *resource_version = Some(version.to_owned());
        Ok(())
    } else {
        *resource_version = None;
        Err(Error::NoResourceVersion)
    }
}

fn handle_watch_item(
    item: Result<WatchEvent<KubeEvent>, KubeError>,
    resource_version: &mut Option<String>,
) -> Result<Event, Error> {
    match item {
        Ok(WatchEvent::Added(event)) => {
            update_resource_version(event.metadata.resource_version.as_deref(), resource_version)?;
            Ok(Event::Apply {
                event,
                kind: ApplyKind::Added,
            })
        }
        Ok(WatchEvent::Modified(event)) => {
            update_resource_version(event.metadata.resource_version.as_deref(), resource_version)?;
            Ok(Event::Apply {
                event,
                kind: ApplyKind::Modified,
            })
        }
        Ok(WatchEvent::Deleted(event)) => {
            update_resource_version(event.metadata.resource_version.as_deref(), resource_version)?;
            Ok(Event::Delete(event))
        }
        Ok(WatchEvent::Bookmark(bookmark)) => {
            let version = bookmark.metadata.resource_version;
            if version.is_empty() {
                *resource_version = None;
                return Err(Error::NoResourceVersion);
            }
            *resource_version = Some(version.clone());
            Ok(Event::Bookmark {
                resource_version: version,
            })
        }
        Ok(WatchEvent::Error(status)) => {
            if status.code == 410 {
                *resource_version = None;
            }
            Err(Error::WatchStatus(status))
        }
        Err(error) => {
            if is_gone_error(&error) {
                *resource_version = None;
            }
            Err(Error::WatchFailed(error))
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

/// Opens a watch on `resource_url`, failing with [`KubeError::Api`] on an unsuccessful HTTP status.
///
/// `Api::watch` streams the response body without checking the status. An error response with a
/// body still surfaces as an in-stream `Status`, but one with an empty body (for example an
/// authorization failure or a proxy error) looks exactly like a watch the server closed, so the
/// watcher would reconnect forever without reporting anything. Otherwise this decodes the stream
/// like kube-client's `request_events`.
async fn open_watch(
    client: &Client,
    resource_url: &str,
    params: &WatchParams,
    version: &str,
) -> Result<impl Stream<Item = Result<WatchEvent<KubeEvent>, KubeError>> + Send + use<>, KubeError>
{
    let mut request = KubeRequest::new(resource_url)
        .watch(params, version)
        .map_err(KubeError::BuildRequest)?
        .map(Body::from);
    request.extensions_mut().insert("watch");
    let response = client.send(request).await?;

    let status = response.status();
    if !status.is_success() {
        let body = response.into_body().collect().await?.to_bytes();
        let api_status = serde_json::from_slice::<Status>(&body).unwrap_or_else(|_| {
            Status::failure(
                &String::from_utf8_lossy(&body),
                status.canonical_reason().unwrap_or("Unknown"),
            )
            .with_code(status.as_u16())
        });
        return Err(KubeError::Api(api_status.boxed()));
    }

    let lines = StreamReader::new(response.into_body().into_data_stream().map_err(|error| {
        // Like kube-client, treat a truncated chunked body as the end of the watch.
        if error.to_string().contains("unexpected EOF during chunk") {
            io::Error::new(io::ErrorKind::UnexpectedEof, error)
        } else {
            io::Error::other(error)
        }
    }))
    .lines();

    Ok(futures::stream::unfold(lines, |mut lines| async move {
        loop {
            let item = match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<WatchEvent<KubeEvent>>(&line) {
                    Ok(event) => Ok(event),
                    // An incomplete final line carries no event.
                    Err(error) if error.is_eof() => continue,
                    Err(error) => match serde_json::from_str::<Status>(&line) {
                        Ok(status) => Err(KubeError::Api(status.boxed())),
                        Err(_) => Err(KubeError::SerdeError(error)),
                    },
                },
                Ok(None) => return None,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return None;
                }
                Err(error) => Err(KubeError::ReadEvents(error)),
            };
            return Some((item, lines));
        }
    }))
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
    use crate::sources::kubernetes_events::test_util::{make_event, query_param};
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

    type MockResponse = Result<Response<Body>, std::io::Error>;
    type MockFuture = futures::future::BoxFuture<'static, MockResponse>;

    fn json_future(value: impl Into<Vec<u8>>) -> MockFuture {
        let response = json_response(value);
        Box::pin(async move { Ok::<_, std::io::Error>(response) })
    }

    /// A request the mock API server accepts but never answers.
    fn pending_future() -> MockFuture {
        Box::pin(std::future::pending())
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
    async fn watch_error_status_with_empty_body_is_reported() {
        use http::StatusCode;

        for status in [StatusCode::FORBIDDEN, StatusCode::BAD_GATEWAY] {
            let service = service_fn(move |_request: Request<Body>| async move {
                Ok::<_, std::io::Error>(
                    Response::builder()
                        .status(status)
                        .body(Body::empty())
                        .unwrap(),
                )
            });
            let api = Api::all(Client::new(service, "default"));
            let mut events = Box::pin(resumable_watcher(
                api,
                watcher::Config::default(),
                Some("40".to_string()),
            ));

            let error = timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap_or_else(|_| panic!("a {status} watch response must surface as an error"))
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(
                    &error,
                    Error::WatchStartFailed(KubeError::Api(api_status))
                        if api_status.code == status.as_u16()
                ),
                "unexpected error for {status}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn watch_410_with_empty_body_falls_back_to_a_fresh_list() {
        use http::StatusCode;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let uri = request.uri().to_string();
                requests.lock().unwrap().push(uri.clone());
                let response = if query_param(&uri, "watch").is_some() {
                    Response::builder()
                        .status(StatusCode::GONE)
                        .body(Body::empty())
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

        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::WatchStartFailed(KubeError::Api(status)) if status.code == 410
        ));
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        let requests = requests.lock().unwrap();
        assert_eq!(query_param(&requests[1], "watch"), None);
        assert_eq!(query_param(&requests[1], "resourceVersion"), None);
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

    /// A list carrying neither a collection resource version nor a continue token must fail with
    /// `NoResourceVersion` and then list again instead of watching from an empty version.
    #[tokio::test]
    async fn list_without_resource_version_or_continue_lists_again() {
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
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": {},
                        "items": [],
                    })
                } else {
                    serde_json::json!({
                        "apiVersion": "events.k8s.io/v1",
                        "kind": "EventList",
                        "metadata": { "resourceVersion": "50" },
                        "items": [],
                    })
                };
                let body = body.to_string();
                async move { Ok::<_, std::io::Error>(json_response(body.into_bytes())) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let mut events = Box::pin(resumable_watcher(api, watcher::Config::default(), None));

        assert!(
            matches!(
                events.next().await.unwrap().unwrap_err(),
                Error::NoResourceVersion
            ),
            "a list without a resource version or continue token must be rejected"
        );

        // The retry is a fresh list: no watch may be opened from a version the list never gave.
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(query_param(&requests[0], "watch"), None);
        assert_eq!(query_param(&requests[0], "continue"), None);
        assert_eq!(query_param(&requests[1], "watch"), None);
        assert_eq!(query_param(&requests[1], "continue"), None);
        assert_eq!(query_param(&requests[1], "resourceVersion"), None);
    }

    /// An `ADDED`/`MODIFIED` watch event with no or an empty `metadata.resourceVersion` must be
    /// rejected and clear the checkpoint, forcing the next request to be a fresh list.
    #[tokio::test]
    async fn watch_event_without_resource_version_lists_again() {
        for (event_type, version) in [
            ("ADDED", None::<&str>),
            ("ADDED", Some("")),
            ("MODIFIED", None),
            ("MODIFIED", Some("")),
        ] {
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
                        let mut metadata = serde_json::json!({
                            "name": "test",
                            "namespace": "default",
                            "uid": "uid",
                        });
                        if let Some(version) = version {
                            metadata["resourceVersion"] = serde_json::Value::from(version);
                        }
                        format!(
                            "{}\n",
                            serde_json::json!({
                                "type": event_type,
                                "object": {
                                    "apiVersion": "events.k8s.io/v1",
                                    "kind": "Event",
                                    "metadata": metadata,
                                },
                            })
                        )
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

            assert!(
                matches!(
                    events.next().await.unwrap().unwrap_err(),
                    Error::NoResourceVersion
                ),
                "{event_type} with resourceVersion {version:?} must be rejected"
            );

            // Resuming from the retained `40` would skip events, so the checkpoint is dropped and
            // the stream relists.
            assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
            assert_eq!(
                events.next().await.unwrap().unwrap().checkpoint(),
                Some("50")
            );

            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(query_param(&requests[0], "watch").as_deref(), Some("true"));
            assert_eq!(
                query_param(&requests[0], "resourceVersion").as_deref(),
                Some("40")
            );
            assert_eq!(
                query_param(&requests[1], "watch"),
                None,
                "{event_type} with resourceVersion {version:?} must relist"
            );
            assert_eq!(query_param(&requests[1], "resourceVersion"), None);
            assert_eq!(query_param(&requests[1], "continue"), None);
        }
    }

    /// An initial list that never answers must time out after the configured timeout plus the
    /// client grace, report the list operation, and list again.
    #[tokio::test(start_paused = true)]
    async fn stalled_initial_list_times_out_after_client_timeout() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                if request_number == 0 {
                    pending_future()
                } else {
                    json_future(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "50" },
                            "items": [],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default().timeout(10);
        let client_timeout = Duration::from_secs(10) + CLIENT_TIMEOUT_GRACE;
        let mut events = Box::pin(resumable_watcher(api, config, None));

        let started_at = tokio::time::Instant::now();
        let error = events.next().await.unwrap().unwrap_err();
        assert_eq!(
            started_at.elapsed(),
            client_timeout,
            "the list timeout must be the configured timeout plus the client grace"
        );
        match error {
            Error::TimedOut { operation, timeout } => {
                assert_eq!(operation, "initial object list");
                assert_eq!(timeout, client_timeout);
            }
            error => panic!("expected an initial list timeout, got {error:?}"),
        }

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(query_param(&requests[1], "watch"), None);
        assert_eq!(query_param(&requests[1], "continue"), None);
    }

    /// A watch request that never answers must time out after the configured timeout plus the
    /// client grace and report the watch request operation rather than the watch stream one.
    #[tokio::test(start_paused = true)]
    async fn stalled_watch_request_times_out_after_client_timeout() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                if request_number == 0 {
                    json_future(
                        serde_json::json!({
                            "apiVersion": "events.k8s.io/v1",
                            "kind": "EventList",
                            "metadata": { "resourceVersion": "50" },
                            "items": [],
                        })
                        .to_string()
                        .into_bytes(),
                    )
                } else {
                    pending_future()
                }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default().timeout(10);
        let client_timeout = Duration::from_secs(10) + CLIENT_TIMEOUT_GRACE;
        let mut events = Box::pin(resumable_watcher(api, config, None));

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        let started_at = tokio::time::Instant::now();
        let error = events.next().await.unwrap().unwrap_err();
        assert_eq!(
            started_at.elapsed(),
            client_timeout,
            "the watch request timeout must be the configured timeout plus the client grace"
        );
        match error {
            Error::TimedOut { operation, timeout } => {
                assert_eq!(operation, "watch request");
                assert_eq!(timeout, client_timeout);
            }
            error => panic!("expected a watch request timeout, got {error:?}"),
        }

        let requests = requests.lock().unwrap();
        assert_eq!(query_param(&requests[0], "watch"), None);
        assert!(requests.len() >= 2);
        assert_eq!(query_param(&requests[1], "watch").as_deref(), Some("true"));
        assert_eq!(
            query_param(&requests[1], "resourceVersion").as_deref(),
            Some("50")
        );
    }
}
