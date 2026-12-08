use std::{io, net::SocketAddr, time::Duration};

use bytes::Bytes;
use http::StatusCode;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep},
};
use tower::{ServiceBuilder, ServiceExt as _, service_fn, timeout::error::Elapsed};
use vector_http::HttpError;
use vector_lib::{
    event::EventStatus, finalization::EventFinalizers, request_metadata::RequestMetadata,
    stream::DriverResponse as _,
};

use crate::{
    config::ProxyConfig,
    gcp::GcpAuthenticator,
    http::HttpClient,
    sinks::{
        gcp_secops_logs::service::{
            SecOpsLogsError, SecOpsLogsRequest, SecOpsLogsResponse, SecOpsLogsRetryLogic,
            SecOpsLogsService, TransientErrorAsErroredLayer, diagnostic_read_budget, error_message,
        },
        util::retries::RetryLogic,
    },
};

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

enum BodyEnd {
    Stall,
    Close,
}

struct ScriptedResponse {
    head_delay: Duration,
    head: &'static str,
    body: &'static [u8],
    end: BodyEnd,
}

impl ScriptedResponse {
    fn new(status_line: &str, content_length: usize, body: &'static [u8], end: BodyEnd) -> Self {
        let head = format!("HTTP/1.1 {status_line}\r\nContent-Length: {content_length}\r\n\r\n");
        Self {
            head_delay: Duration::ZERO,
            head: head.leak(),
            body,
            end,
        }
    }

    fn complete(status_line: &str, body: &'static [u8]) -> Self {
        Self::new(status_line, body.len(), body, BodyEnd::Stall)
    }
}

async fn serve_once(response: ScriptedResponse) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        sleep(response.head_delay).await;
        socket.write_all(response.head.as_bytes()).await.unwrap();
        socket.write_all(response.body).await.unwrap();
        match response.end {
            BodyEnd::Stall => sleep(Duration::from_secs(60)).await,
            BodyEnd::Close => drop(socket),
        }
    });
    addr
}

async fn read_request(socket: &mut TcpStream) {
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        if read == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..read]);
        if let Some(head_end) = find(&request, b"\r\n\r\n") {
            let body_length = content_length(&request[..head_end]);
            if request.len() >= head_end + 4 + body_length {
                return;
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn content_length(head: &[u8]) -> usize {
    String::from_utf8_lossy(head)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0)
}

async fn call(addr: SocketAddr) -> (Result<SecOpsLogsResponse, crate::Error>, Duration) {
    let client = HttpClient::new(None.into(), &ProxyConfig::default()).unwrap();
    let service = ServiceBuilder::new()
        .timeout(ATTEMPT_TIMEOUT)
        .service(SecOpsLogsService::new(
            client,
            GcpAuthenticator::None,
            ATTEMPT_TIMEOUT,
        ));
    let request = SecOpsLogsRequest {
        uri: format!("http://{addr}/v1/logs:import").parse().unwrap(),
        body: Bytes::from_static(b"{}"),
        content_encoding: None,
        finalizers: EventFinalizers::default(),
        metadata: RequestMetadata::default(),
    };
    let start = Instant::now();
    let result = service.oneshot(request).await;
    (result, start.elapsed())
}

fn status_of(result: Result<SecOpsLogsResponse, crate::Error>) -> (StatusCode, Option<String>) {
    let error = result.unwrap_err();
    match error.downcast_ref::<SecOpsLogsError>() {
        Some(SecOpsLogsError::Status { code, message }) => (*code, message.clone()),
        _ => panic!("not a status error: {error}"),
    }
}

#[tokio::test]
async fn stalled_body_keeps_the_status() {
    let addr = serve_once(ScriptedResponse::new(
        "429 Too Many Requests",
        1000,
        b"0123456789",
        BodyEnd::Stall,
    ))
    .await;

    let (result, elapsed) = call(addr).await;

    assert_eq!(status_of(result), (StatusCode::TOO_MANY_REQUESTS, None));
    assert!(elapsed < ATTEMPT_TIMEOUT, "{elapsed:?}");
}

#[tokio::test]
async fn body_closed_mid_way_keeps_the_status() {
    let addr = serve_once(ScriptedResponse::new(
        "429 Too Many Requests",
        1000,
        b"0123456789",
        BodyEnd::Close,
    ))
    .await;

    let (result, _) = call(addr).await;

    assert_eq!(status_of(result), (StatusCode::TOO_MANY_REQUESTS, None));
}

#[tokio::test]
async fn malformed_json_body_gives_the_raw_text() {
    let addr = serve_once(ScriptedResponse::complete("400 Bad Request", b"{not json")).await;

    let (result, _) = call(addr).await;

    let (code, message) = status_of(result);
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(message.as_deref(), Some("{not json"));
    let error = SecOpsLogsError::Status { code, message };
    assert!(!SecOpsLogsRetryLogic.is_retriable_error(&error));
}

#[tokio::test]
async fn google_error_body_gives_the_message() {
    let body =
        br#"{"error":{"code":400,"message":"Invalid log type: FOO","status":"INVALID_ARGUMENT"}}"#;
    let addr = serve_once(ScriptedResponse::complete("400 Bad Request", body)).await;

    let (result, _) = call(addr).await;

    assert_eq!(
        status_of(result),
        (
            StatusCode::BAD_REQUEST,
            Some("Invalid log type: FOO".to_string())
        )
    );
}

#[tokio::test]
async fn empty_server_error_body_is_retriable() {
    let addr = serve_once(ScriptedResponse::complete("503 Service Unavailable", b"")).await;

    let (result, _) = call(addr).await;

    let (code, message) = status_of(result);
    assert_eq!(
        (code, message.as_deref()),
        (StatusCode::SERVICE_UNAVAILABLE, None)
    );
    let error = SecOpsLogsError::Status { code, message };
    assert!(SecOpsLogsRetryLogic.is_retriable_error(&error));
}

#[tokio::test]
async fn late_status_with_stalled_body_is_not_elapsed() {
    let mut response =
        ScriptedResponse::new("429 Too Many Requests", 1000, b"0123456789", BodyEnd::Stall);
    response.head_delay = Duration::from_millis(1700);
    let addr = serve_once(response).await;

    let (result, elapsed) = call(addr).await;

    assert_eq!(status_of(result), (StatusCode::TOO_MANY_REQUESTS, None));
    assert!(elapsed < ATTEMPT_TIMEOUT, "{elapsed:?}");
}

#[tokio::test]
async fn large_text_body_gives_a_short_prefix() {
    let body: &'static [u8] = "x".repeat(10 * 1024).leak().as_bytes();
    let addr = serve_once(ScriptedResponse::complete("400 Bad Request", body)).await;

    let (result, _) = call(addr).await;

    assert_eq!(
        status_of(result),
        (StatusCode::BAD_REQUEST, Some("x".repeat(256)))
    );
}

#[tokio::test]
async fn google_error_body_over_the_read_limit_gives_its_raw_prefix() {
    let body = format!(
        r#"{{"error":{{"code":429,"message":"{}"}}}}"#,
        "y".repeat(5000)
    );
    let body: &'static [u8] = body.leak().as_bytes();
    let addr = serve_once(ScriptedResponse::new(
        "429 Too Many Requests",
        body.len(),
        body,
        BodyEnd::Stall,
    ))
    .await;

    let (result, elapsed) = call(addr).await;

    let (code, message) = status_of(result);
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    let message = message.unwrap();
    assert!(
        message.starts_with(r#"{"error":{"code":429,"message":"yyy"#),
        "{message}"
    );
    assert_eq!(message.chars().count(), 256);
    assert!(elapsed < ATTEMPT_TIMEOUT, "{elapsed:?}");
}

#[test]
fn read_budget_ends_before_the_attempt_timeout() {
    let secs = Duration::from_secs;
    let millis = Duration::from_millis;
    assert_eq!(
        diagnostic_read_budget(secs(2), Duration::ZERO),
        millis(1500)
    );
    assert_eq!(diagnostic_read_budget(secs(60), secs(1)), secs(2));
    assert_eq!(
        diagnostic_read_budget(secs(2), millis(1700)),
        Duration::ZERO
    );
    assert_eq!(diagnostic_read_budget(secs(2), secs(3)), Duration::ZERO);
}

#[test]
fn raw_text_message_is_printable_and_short() {
    let body = format!("line one\nline\ttwo {}", "x".repeat(1000));
    let message = error_message(body.as_bytes()).unwrap();
    assert_eq!(message.chars().count(), 256);
    assert!(message.starts_with("line one line two x"), "{message}");
    assert!(!message.chars().any(char::is_control));
}

#[test]
fn whitespace_body_gives_no_message() {
    assert_eq!(error_message(b""), None);
    assert_eq!(error_message(b" \r\n"), None);
}

async fn healthcheck(addr: SocketAddr, healthcheck_timeout: Duration) -> crate::Result<()> {
    let client = HttpClient::new(None.into(), &ProxyConfig::default()).unwrap();
    let uri = format!("http://{addr}/v1/projects/p/locations/us/instances/i")
        .parse()
        .unwrap();
    let check = crate::sinks::gcp_secops_logs::healthcheck::build_healthcheck(
        client,
        uri,
        GcpAuthenticator::None,
        healthcheck_timeout,
    );
    // Vector applies `healthcheck.timeout` around the whole check, as here.
    tokio::time::timeout(healthcheck_timeout, check)
        .await
        .expect("the healthcheck ended before healthcheck.timeout")
}

#[tokio::test]
async fn healthcheck_keeps_the_status_when_the_body_stalls() {
    let addr = serve_once(ScriptedResponse::new(
        "403 Forbidden",
        1000,
        b"0123456789",
        BodyEnd::Stall,
    ))
    .await;

    let error = healthcheck(addr, Duration::from_secs(2))
        .await
        .unwrap_err()
        .to_string();

    assert!(error.starts_with("Permission denied (403);"), "{error}");
}

#[tokio::test]
async fn healthcheck_keeps_google_message_for_other_statuses() {
    let body = br#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Read requests'.","status":"RESOURCE_EXHAUSTED"}}"#;
    let addr = serve_once(ScriptedResponse::complete("429 Too Many Requests", body)).await;

    let error = healthcheck(addr, Duration::from_secs(10))
        .await
        .unwrap_err()
        .to_string();

    assert_eq!(
        error,
        "Unexpected status: 429 Too Many Requests: Quota exceeded for quota metric 'Read requests'."
    );
}

async fn run_transient_layer(error: crate::Error) -> Result<SecOpsLogsResponse, crate::Error> {
    let mut error = Some(error);
    let service = ServiceBuilder::new()
        .layer(TransientErrorAsErroredLayer)
        .service(service_fn(move |_: SecOpsLogsRequest| {
            futures::future::ready(Err::<SecOpsLogsResponse, crate::Error>(
                error.take().unwrap(),
            ))
        }));
    let request = SecOpsLogsRequest {
        uri: "http://127.0.0.1/v1/logs:import".parse().unwrap(),
        body: Bytes::from_static(b"{}"),
        content_encoding: None,
        finalizers: EventFinalizers::default(),
        metadata: RequestMetadata::default(),
    };
    service.oneshot(request).await
}

#[tokio::test]
async fn transient_errors_map_to_errored_response() {
    let errors: Vec<crate::Error> = vec![
        SecOpsLogsError::Status {
            code: StatusCode::SERVICE_UNAVAILABLE,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::TOO_MANY_REQUESTS,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::REQUEST_TIMEOUT,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::UNAUTHORIZED,
            message: None,
        }
        .into(),
        SecOpsLogsError::Http {
            error: HttpError::new(io::Error::from(io::ErrorKind::ConnectionRefused)),
        }
        .into(),
        Elapsed::new().into(),
    ];

    for error in errors {
        let response = run_transient_layer(error).await.unwrap();
        assert_eq!(response.event_status(), EventStatus::Errored);
    }
}

#[tokio::test]
async fn permanent_errors_propagate_for_rejection() {
    let build_error = http::Request::builder()
        .header("bad\r\nheader", "v")
        .body(())
        .unwrap_err();
    let errors: Vec<crate::Error> = vec![
        SecOpsLogsError::Status {
            code: StatusCode::BAD_REQUEST,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::FORBIDDEN,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::NOT_FOUND,
            message: None,
        }
        .into(),
        SecOpsLogsError::Status {
            code: StatusCode::NOT_IMPLEMENTED,
            message: None,
        }
        .into(),
        SecOpsLogsError::BuildRequest {
            source: build_error,
        }
        .into(),
    ];

    for error in errors {
        assert!(run_transient_layer(error).await.is_err());
    }
}
