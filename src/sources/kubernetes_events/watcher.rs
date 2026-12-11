//! Resumable list/watch support for Kubernetes Events.
//!
//! Unlike `kube::runtime::watcher`, this stream exposes the resource versions that are safe to
//! checkpoint and accepts a resource version from which to resume after a leader transition.

use std::{io, time::Duration};

use super::config::DEFAULT_WATCH_TIMEOUT_SECS;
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
use snafu::Snafu;
use tokio::{
    io::AsyncBufReadExt,
    time::{sleep, timeout},
};
use tokio_util::io::StreamReader;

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
#[derive(Debug, Snafu, strum::EnumDiscriminants)]
#[strum_discriminants(
    name(WatchErrorCode),
    vis(pub(crate)),
    derive(strum::IntoStaticStr),
    strum(serialize_all = "snake_case")
)]
pub(super) enum Error {
    #[snafu(display("failed to perform initial object list: {source}"))]
    InitialListFailed { source: KubeError },
    #[snafu(display("failed to start watching object: {source}"))]
    WatchStartFailed { source: KubeError },
    #[snafu(display("error returned by apiserver during watch: {source}"))]
    WatchStatus { source: Box<Status> },
    #[snafu(display("watch stream failed: {source}"))]
    WatchFailed { source: KubeError },
    #[snafu(display("skipped a watch event that could not be decoded: {source}"))]
    InvalidWatchEvent { source: serde_json::Error },
    #[snafu(display(
        "{operation} received no data from the Kubernetes API for {}s",
        timeout.as_secs()
    ))]
    TimedOut {
        operation: &'static str,
        timeout: Duration,
    },
    #[snafu(display("no metadata.resourceVersion in Kubernetes API response"))]
    NoResourceVersion,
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
            let watch_params = WatchParams {
                label_selector: config.label_selector.clone(),
                field_selector: config.field_selector.clone(),
                timeout: config.timeout,
                bookmarks: true,
                send_initial_events: false,
            };
            let mut watch = match timeout(
                client_timeout,
                open_watch(&client, &resource_url, &watch_params, version),
            )
            .await
            {
                Ok(Ok(watch)) => Box::pin(watch),
                Ok(Err(source)) => {
                    if matches!(&source, KubeError::Api(status) if status.code == 410) {
                        resource_version = None;
                    }
                    yield Err(Error::WatchStartFailed { source });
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
                    // The line has no usable resource version, and reconnecting from the retained
                    // one would replay it forever. Skip it and keep reading, like
                    // `kube::runtime::watcher`; the next event moves the checkpoint past it.
                    Err(error @ Error::InvalidWatchEvent { .. }) => yield Err(error),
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
            let params = ListParams {
                label_selector: config.label_selector.clone(),
                field_selector: config.field_selector.clone(),
                timeout: config.timeout,
                limit: config.page_size,
                continue_token: continue_token.clone(),
                version_match: None,
                resource_version: None,
            };
            let list = match timeout(client_timeout, api.list(&params)).await {
                Ok(Ok(list)) => list,
                Ok(Err(source)) => {
                    yield Err(Error::InitialListFailed { source });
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
            update_resource_version(Some(&version), resource_version)?;
            Ok(Event::Bookmark {
                resource_version: version,
            })
        }
        Ok(WatchEvent::Error(source)) => {
            if source.code == 410 {
                *resource_version = None;
            }
            Err(Error::WatchStatus { source })
        }
        Err(KubeError::SerdeError(source)) => Err(Error::InvalidWatchEvent { source }),
        Err(source) => Err(Error::WatchFailed { source }),
    }
}

/// Opens a watch on `resource_url`, failing with [`KubeError::Api`] on an unsuccessful HTTP status.
///
/// `Api::watch` streams the response body without checking the status. An error response with a
/// body still surfaces as an in-stream `Status`, but one with an empty body (for example an
/// authorization failure or a proxy error) looks exactly like a watch the server closed, so the
/// watcher would reconnect forever without reporting anything.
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
                    Err(error) => Err(KubeError::SerdeError(error)),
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
    use bytes::Bytes;
    use chrono::Utc;
    use http::{Request, Response, StatusCode, header::CONTENT_TYPE};
    use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
    use kube::{Client, client::Body, runtime::WatchStreamExt};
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

    fn status_response(status: StatusCode, reason: &str, message: &str) -> Response<Body> {
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "Status",
                    "status": "Failure",
                    "message": message,
                    "reason": reason,
                    "code": status.as_u16(),
                })
                .to_string()
                .into_bytes(),
            ))
            .unwrap()
    }

    fn event_list_body(
        resource_version: Option<&str>,
        continue_token: Option<&str>,
        items: &[KubeEvent],
    ) -> Vec<u8> {
        let mut metadata = serde_json::Map::new();
        if let Some(rv) = resource_version {
            metadata.insert("resourceVersion".to_string(), rv.into());
        }
        if let Some(token) = continue_token {
            metadata.insert("continue".to_string(), token.into());
        }
        serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "EventList",
            "metadata": metadata,
            "items": items,
        })
        .to_string()
        .into_bytes()
    }

    fn watch_line(kind: &str, event: &KubeEvent) -> String {
        format!("{}\n", serde_json::json!({ "type": kind, "object": event }))
    }

    fn watch_error_line(code: u16, reason: &str, message: &str) -> String {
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
    }

    #[test]
    fn resumable_resource_version_ignores_empty_and_zero() {
        for version in ["", "  ", "0", " 0 "] {
            assert_eq!(resumable_resource_version(Some(version.to_string())), None);
        }
        assert_eq!(resumable_resource_version(None), None);
        assert_eq!(
            resumable_resource_version(Some("40".to_string())).as_deref(),
            Some("40")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn resumes_watch_advances_checkpoint_and_delays_after_eof() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = match request_number {
                    0 => {
                        let modified = watch_line("MODIFIED", &make_event("uid", "41", Utc::now()));
                        let bookmark = format!(
                            "{}\n",
                            serde_json::json!({
                                "type": "BOOKMARK",
                                "object": {
                                    "apiVersion": "events.k8s.io/v1",
                                    "kind": "Event",
                                    "metadata": { "resourceVersion": "45" },
                                },
                            })
                        );
                        format!("{modified}{bookmark}")
                    }
                    1 => watch_line("DELETED", &make_event("uid", "47", Utc::now())),
                    _ => watch_line("MODIFIED", &make_event("uid", "48", Utc::now())),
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
        let started_at = tokio::time::Instant::now();

        let modified = events.next().await.unwrap().unwrap();
        assert!(matches!(
            modified,
            Event::Apply {
                kind: ApplyKind::Modified,
                ..
            }
        ));
        assert_eq!(modified.checkpoint(), Some("41"));

        let bookmark = events.next().await.unwrap().unwrap();
        assert!(
            matches!(&bookmark, Event::Bookmark { resource_version } if resource_version == "45")
        );
        assert_eq!(bookmark.checkpoint(), Some("45"));

        // Clean EOF delays before reconnecting and resumes from the bookmark version.
        let deleted = events.next().await.unwrap().unwrap();
        assert!(started_at.elapsed() >= WATCH_EOF_RETRY_DELAY);
        assert!(matches!(deleted, Event::Delete(_)));
        assert_eq!(deleted.checkpoint(), Some("47"));

        // Clean EOF after delete resumes from the delete version.
        let reconnected = events.next().await.unwrap().unwrap();
        assert_eq!(reconnected.checkpoint(), Some("48"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (index, expected_rv) in [(0, "40"), (1, "45"), (2, "47")] {
            assert_eq!(
                query_param(&requests[index], "watch").as_deref(),
                Some("true")
            );
            assert_eq!(
                query_param(&requests[index], "resourceVersion").as_deref(),
                Some(expected_rv)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn undecodable_watch_events_are_skipped_without_reconnecting() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = match request_number {
                    0 => {
                        // Valid JSON, but not a valid Event.
                        let invalid_event = format!(
                            "{}\n",
                            serde_json::json!({
                                "type": "MODIFIED",
                                "object": {
                                    "apiVersion": "events.k8s.io/v1",
                                    "kind": "Event",
                                    "metadata": "not-an-object-meta",
                                },
                            })
                        );
                        let modified = watch_line("MODIFIED", &make_event("uid", "42", Utc::now()));
                        // A WatchEvent::Error still restarts the watch from the new checkpoint.
                        let status = watch_error_line(500, "InternalError", "internal error");
                        format!("not json\n{invalid_event}{modified}{status}")
                    }
                    _ => watch_line("MODIFIED", &make_event("uid", "43", Utc::now())),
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

        for _ in 0..2 {
            assert!(matches!(
                events.next().await.unwrap(),
                Err(Error::InvalidWatchEvent { .. })
            ));
        }
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("42")
        );
        assert_eq!(requests.lock().unwrap().len(), 1);

        assert!(matches!(
            events.next().await.unwrap(),
            Err(Error::WatchStatus { source }) if source.code == 500
        ));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("43")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            query_param(&requests[1], "resourceVersion").as_deref(),
            Some("42")
        );
    }

    #[tokio::test]
    async fn paginated_initial_list_propagates_config_and_starts_watch() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let body = match request_number {
                    0 => event_list_body(
                        None,
                        Some("page-2"),
                        &[make_event("first", "45", Utc::now())],
                    ),
                    1 => {
                        event_list_body(Some("60"), None, &[make_event("second", "46", Utc::now())])
                    }
                    _ => watch_line("ADDED", &make_event("watched", "61", Utc::now())).into_bytes(),
                };
                async move { Ok::<_, std::io::Error>(json_response(body)) }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default()
            .fields("reason=Backoff")
            .labels("app=vector")
            .timeout(30);
        let mut events = Box::pin(resumable_watcher(api, config, None));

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
        assert_eq!(second.checkpoint(), None);

        let init_done = events.next().await.unwrap().unwrap();
        assert_eq!(init_done.checkpoint(), Some("60"));

        let watched = events.next().await.unwrap().unwrap();
        assert!(matches!(
            watched,
            Event::Apply {
                kind: ApplyKind::Added,
                ..
            }
        ));
        assert_eq!(watched.checkpoint(), Some("61"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(query_param(&requests[0], "watch"), None);
        assert_eq!(query_param(&requests[0], "continue"), None);
        assert_eq!(query_param(&requests[0], "limit").as_deref(), Some("500"));
        assert_eq!(
            query_param(&requests[0], "fieldSelector").as_deref(),
            Some("reason=Backoff")
        );
        assert_eq!(
            query_param(&requests[0], "labelSelector").as_deref(),
            Some("app=vector")
        );

        assert_eq!(
            query_param(&requests[1], "continue").as_deref(),
            Some("page-2")
        );
        assert_eq!(query_param(&requests[1], "limit").as_deref(), Some("500"));
        assert_eq!(query_param(&requests[1], "resourceVersion"), None);

        assert_eq!(query_param(&requests[2], "watch").as_deref(), Some("true"));
        assert_eq!(
            query_param(&requests[2], "resourceVersion").as_deref(),
            Some("60")
        );
        assert_eq!(
            query_param(&requests[2], "fieldSelector").as_deref(),
            Some("reason=Backoff")
        );
        assert_eq!(
            query_param(&requests[2], "labelSelector").as_deref(),
            Some("app=vector")
        );
        assert_eq!(
            query_param(&requests[2], "allowWatchBookmarks").as_deref(),
            Some("true")
        );
        assert_eq!(
            query_param(&requests[2], "timeoutSeconds").as_deref(),
            Some("30")
        );
    }

    #[tokio::test]
    async fn gone_watch_responses_fall_back_to_a_fresh_list() {
        #[derive(Clone, Copy)]
        enum GoneMode {
            InStreamStatus,
            HttpJsonStatus,
            HttpEmptyBody,
        }

        for mode in [
            GoneMode::InStreamStatus,
            GoneMode::HttpJsonStatus,
            GoneMode::HttpEmptyBody,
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
                    let response = if request_number == 0 {
                        match mode {
                            GoneMode::InStreamStatus => json_response(
                                watch_error_line(410, "Gone", "too old resource version: 40")
                                    .into_bytes(),
                            ),
                            GoneMode::HttpJsonStatus => status_response(
                                StatusCode::GONE,
                                "Gone",
                                "too old resource version: 40",
                            ),
                            GoneMode::HttpEmptyBody => Response::builder()
                                .status(StatusCode::GONE)
                                .body(Body::empty())
                                .unwrap(),
                        }
                    } else {
                        json_response(event_list_body(Some("50"), None, &[]))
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
            match mode {
                GoneMode::InStreamStatus => {
                    assert!(matches!(error, Error::WatchStatus { source } if source.code == 410));
                }
                GoneMode::HttpJsonStatus | GoneMode::HttpEmptyBody => {
                    assert!(matches!(
                        error,
                        Error::WatchStartFailed {
                            source: KubeError::Api(status)
                        } if status.code == 410
                    ));
                }
            }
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
            assert_eq!(query_param(&requests[1], "watch"), None);
            assert_eq!(query_param(&requests[1], "resourceVersion"), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn non_gone_watch_errors_report_status_and_keep_resource_version() {
        for use_empty_http_error in [true, false] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let service = {
                let requests = Arc::clone(&requests);
                service_fn(move |request: Request<Body>| {
                    let request_number = {
                        let mut requests = requests.lock().unwrap();
                        requests.push(request.uri().to_string());
                        requests.len() - 1
                    };
                    let response = if request_number == 0 {
                        if use_empty_http_error {
                            Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Body::empty())
                                .unwrap()
                        } else {
                            json_response(
                                watch_error_line(500, "InternalError", "server error").into_bytes(),
                            )
                        }
                    } else {
                        json_response(
                            watch_line("MODIFIED", &make_event("uid", "42", Utc::now()))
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

            let error = timeout(Duration::from_secs(5), events.next())
                .await
                .expect("watch error must surface instead of looping silently")
                .unwrap()
                .unwrap_err();
            if use_empty_http_error {
                assert!(matches!(
                    error,
                    Error::WatchStartFailed {
                        source: KubeError::Api(status)
                    } if status.code == 403
                ));
            } else {
                assert!(matches!(error, Error::WatchStatus { source } if source.code == 500));
            }

            let reconnected = events.next().await.unwrap().unwrap();
            assert_eq!(reconnected.checkpoint(), Some("42"));

            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(query_param(&requests[1], "watch").as_deref(), Some("true"));
            assert_eq!(
                query_param(&requests[1], "resourceVersion").as_deref(),
                Some("40")
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_initial_lists_preserve_backoff_without_emitting_init() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let service = {
            let request_count = Arc::clone(&request_count);
            service_fn(move |_request: Request<Body>| {
                let request_number = request_count.fetch_add(1, Ordering::SeqCst);
                let response = if request_number < 5 {
                    status_response(StatusCode::FORBIDDEN, "Forbidden", "forbidden")
                } else {
                    json_response(event_list_body(Some("50"), None, &[]))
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
            assert!(matches!(error, Error::InitialListFailed { .. }));
        }

        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );
        assert!(
            started_at.elapsed() >= Duration::from_secs(10),
            "expected exponential backoff across failed lists, got {:?}",
            started_at.elapsed()
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn expired_continue_token_restarts_the_initial_list() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                let response = match request_number {
                    0 => json_response(event_list_body(
                        None,
                        Some("expired"),
                        &[make_event("first", "45", Utc::now())],
                    )),
                    1 => status_response(StatusCode::GONE, "Gone", "continue token expired"),
                    _ => json_response(event_list_body(
                        Some("60"),
                        None,
                        &[make_event("first", "45", Utc::now())],
                    )),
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
        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::InitialListFailed {
                source: KubeError::Api(status)
            } if status.code == 410
        ));

        // Restart lists from page 1 instead of retrying the stale continue token.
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
    async fn missing_resource_version_errors_and_relists() {
        // Case 1: initial list missing both resourceVersion and continue token retries list.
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
                    event_list_body(None, None, &[])
                } else {
                    event_list_body(Some("50"), None, &[])
                };
                async move { Ok::<_, std::io::Error>(json_response(body)) }
            })
        };
        let mut events = Box::pin(resumable_watcher(
            Api::all(Client::new(service, "default")),
            watcher::Config::default(),
            None,
        ));
        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::NoResourceVersion
        ));
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );
        {
            let recorded = requests.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(query_param(&recorded[1], "watch"), None);
        }

        // Case 2: watch event with missing/empty resourceVersion clears checkpoint and relists.
        for version in [None::<&str>, Some("")] {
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
                                "type": "MODIFIED",
                                "object": {
                                    "apiVersion": "events.k8s.io/v1",
                                    "kind": "Event",
                                    "metadata": metadata,
                                },
                            })
                        )
                        .into_bytes()
                    } else {
                        event_list_body(Some("50"), None, &[])
                    };
                    async move { Ok::<_, std::io::Error>(json_response(body)) }
                })
            };
            let mut events = Box::pin(resumable_watcher(
                Api::all(Client::new(service, "default")),
                watcher::Config::default(),
                Some("40".to_string()),
            ));
            assert!(matches!(
                events.next().await.unwrap().unwrap_err(),
                Error::NoResourceVersion
            ));
            assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
            assert_eq!(
                events.next().await.unwrap().unwrap().checkpoint(),
                Some("50")
            );
            let recorded = requests.lock().unwrap();
            assert_eq!(query_param(&recorded[1], "watch"), None);
            assert_eq!(query_param(&recorded[1], "resourceVersion"), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_requests_and_streams_time_out_after_client_timeout() {
        type BoxedFuture = futures::future::BoxFuture<
            'static,
            Result<Response<BoxBody<Bytes, std::io::Error>>, std::io::Error>,
        >;
        fn boxed_response(body: BoxBody<Bytes, std::io::Error>) -> BoxedFuture {
            let response = Response::builder()
                .header(CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap();
            Box::pin(async move { Ok::<_, std::io::Error>(response) })
        }
        fn boxed_full(bytes: Vec<u8>) -> BoxedFuture {
            boxed_response(
                Full::new(Bytes::from(bytes))
                    .map_err(|never| match never {})
                    .boxed(),
            )
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let service = {
            let requests = Arc::clone(&requests);
            service_fn(move |request: Request<Body>| -> BoxedFuture {
                let request_number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(request.uri().to_string());
                    requests.len() - 1
                };
                match request_number {
                    0 | 2 => Box::pin(std::future::pending()),
                    1 => boxed_full(event_list_body(Some("50"), None, &[])),
                    3 => {
                        boxed_response(BodyExt::boxed(StreamBody::new(futures::stream::pending())))
                    }
                    _ => boxed_full(
                        watch_line("MODIFIED", &make_event("uid", "51", Utc::now())).into_bytes(),
                    ),
                }
            })
        };
        let api = Api::all(Client::new(service, "default"));
        let config = watcher::Config::default().timeout(10);
        let client_timeout = Duration::from_secs(10) + CLIENT_TIMEOUT_GRACE;
        let mut events = Box::pin(resumable_watcher(api, config, None));

        // 1. Stalled initial list times out and retries list.
        let started = tokio::time::Instant::now();
        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::TimedOut {
                operation: "initial object list",
                timeout,
            } if timeout == client_timeout
        ));
        assert_eq!(started.elapsed(), client_timeout);
        assert!(matches!(events.next().await.unwrap().unwrap(), Event::Init));
        assert_eq!(
            events.next().await.unwrap().unwrap().checkpoint(),
            Some("50")
        );

        // 2. Stalled watch request times out with "watch request".
        let started = tokio::time::Instant::now();
        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::TimedOut {
                operation: "watch request",
                timeout,
            } if timeout == client_timeout
        ));
        assert_eq!(started.elapsed(), client_timeout);

        // 3. Stalled watch stream times out with "watch" and reconnects from retained rv=50.
        let started = tokio::time::Instant::now();
        assert!(matches!(
            events.next().await.unwrap().unwrap_err(),
            Error::TimedOut {
                operation: "watch",
                timeout,
            } if timeout == client_timeout
        ));
        assert_eq!(started.elapsed(), client_timeout);

        let event = events.next().await.unwrap().unwrap();
        assert_eq!(event.checkpoint(), Some("51"));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(query_param(&requests[1], "watch"), None);
        for index in [2, 3, 4] {
            assert_eq!(
                query_param(&requests[index], "watch").as_deref(),
                Some("true")
            );
            assert_eq!(
                query_param(&requests[index], "resourceVersion").as_deref(),
                Some("50")
            );
        }
    }
}
