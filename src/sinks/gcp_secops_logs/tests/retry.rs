use std::{io, time::Duration};

use bytes::Bytes;
use http::StatusCode;
use tokio::time::Instant;
use tower::{retry::Policy, timeout::error::Elapsed};
use vector_http::{HttpError, empty_body};
use vector_lib::{finalization::EventFinalizers, request_metadata::RequestMetadata};
use wiremock::MockServer;

use crate::{config::ProxyConfig, http::HttpClient};

use crate::sinks::{
    gcp_secops_logs::{
        config::SecOpsLogsTowerRequestConfigDefaults,
        service::{
            RetryFloors, SecOpsLogsError, SecOpsLogsRequest, SecOpsLogsRetryLogic,
            SecOpsRetryPolicy,
        },
    },
    gcs_common::service::GcsResponse,
    util::{
        TowerRequestConfig,
        retries::{FibonacciRetryPolicy, RetryLogic},
        service::TowerRequestSettings,
    },
};

type TestPolicy = SecOpsRetryPolicy<FibonacciRetryPolicy<SecOpsLogsRetryLogic>>;

fn connection_refused_error() -> SecOpsLogsError {
    SecOpsLogsError::Http {
        error: HttpError::new(io::Error::from(io::ErrorKind::ConnectionRefused)),
    }
}

fn status_error(code: StatusCode) -> SecOpsLogsError {
    SecOpsLogsError::Status {
        code,
        message: None,
    }
}

#[test]
fn retries_transient_secops_errors() {
    let retry = SecOpsLogsRetryLogic;
    for code in [
        StatusCode::UNAUTHORIZED,
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        assert!(retry.is_retriable_error(&status_error(code)), "{code}");
    }

    for code in [
        StatusCode::BAD_REQUEST,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::NOT_IMPLEMENTED,
    ] {
        assert!(!retry.is_retriable_error(&status_error(code)), "{code}");
    }

    assert!(retry.is_retriable_error(&connection_refused_error()));
}

#[test]
fn classification_ignores_the_message() {
    let retry = SecOpsLogsRetryLogic;
    let with_message = |code| SecOpsLogsError::Status {
        code,
        message: Some("Resource exhausted".to_string()),
    };
    assert!(retry.is_retriable_error(&with_message(StatusCode::TOO_MANY_REQUESTS)));
    assert!(!retry.is_retriable_error(&with_message(StatusCode::BAD_REQUEST)));
}

/// Request settings without jitter, unless `yaml` sets `retry_jitter_mode`.
fn settings(yaml: &str) -> TowerRequestSettings {
    let yaml = if yaml.contains("retry_jitter_mode") {
        yaml.to_string()
    } else {
        format!("retry_jitter_mode: None\n{yaml}")
    };
    let config: TowerRequestConfig<SecOpsLogsTowerRequestConfigDefaults> =
        serde_yaml::from_str(&yaml).unwrap();
    config.into_settings()
}

fn policy(settings: &TowerRequestSettings) -> TestPolicy {
    SecOpsRetryPolicy::new(
        settings.retry_policy(SecOpsLogsRetryLogic),
        RetryFloors::google(settings),
        settings.retry_jitter_mode,
    )
}

fn request() -> SecOpsLogsRequest {
    SecOpsLogsRequest {
        uri: "http://127.0.0.1/".parse().unwrap(),
        body: Bytes::new(),
        content_encoding: None,
        finalizers: EventFinalizers::default(),
        metadata: RequestMetadata::default(),
    }
}

/// Feeds one failed attempt per error to the policy and measures each wait. `None` means no
/// retry.
async fn waits(
    policy: &mut TestPolicy,
    errors: impl IntoIterator<Item = crate::Error>,
) -> Vec<Option<Duration>> {
    let mut request = request();
    let mut waits = Vec::new();
    for error in errors {
        let mut result: Result<GcsResponse, crate::Error> = Err(error);
        let wait = match policy.retry(&mut request, &mut result) {
            Some(future) => {
                let start = Instant::now();
                future.await;
                Some(start.elapsed())
            }
            None => None,
        };
        waits.push(wait);
    }
    waits
}

fn statuses(codes: &[u16]) -> Vec<crate::Error> {
    codes
        .iter()
        .map(|code| status_error(StatusCode::from_u16(*code).unwrap()).into())
        .collect()
}

fn secs(values: &[u64]) -> Vec<Option<Duration>> {
    values
        .iter()
        .map(|value| Some(Duration::from_secs(*value)))
        .collect()
}

async fn status_waits(yaml: &str, codes: &[u16]) -> Vec<Option<Duration>> {
    waits(&mut policy(&settings(yaml)), statuses(codes)).await
}

#[tokio::test(start_paused = true)]
async fn server_errors_wait_the_fibonacci_steps() {
    assert_eq!(status_waits("", &[503, 503, 500]).await, secs(&[1, 2, 3]));
}

#[tokio::test(start_paused = true)]
async fn timeouts_and_transport_errors_are_floored() {
    let errors: Vec<crate::Error> = vec![Elapsed::new().into(), connection_refused_error().into()];
    let mut policy = policy(&settings("retry_jitter_mode: Full\n"));
    for wait in waits(&mut policy, errors).await {
        assert!(wait.unwrap() >= Duration::from_secs(1), "{wait:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn jittered_server_errors_wait_at_least_one_second() {
    for _ in 0..200 {
        let mut policy = policy(&settings("retry_jitter_mode: Full\n"));
        for wait in waits(&mut policy, statuses(&[503, 503, 500])).await {
            assert!(wait.unwrap() >= Duration::from_secs(1), "{wait:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn too_many_requests_back_off_exponentially_to_the_cap() {
    let codes = [429; 6];
    assert_eq!(
        status_waits("", &codes).await,
        secs(&[30, 60, 120, 240, 300, 300])
    );
    assert_eq!(
        status_waits("retry_max_duration_secs: 600\n", &codes).await,
        secs(&[30, 60, 120, 240, 480, 600])
    );
    assert_eq!(
        status_waits("retry_max_duration_secs: 1\n", &codes).await,
        secs(&[30, 60, 120, 240, 300, 300])
    );
}

#[tokio::test(start_paused = true)]
async fn longer_inner_backoff_wins_over_the_floor() {
    let yaml = "retry_initial_backoff_secs: 45\nretry_max_duration_secs: 120\n";
    assert_eq!(status_waits(yaml, &[429]).await, secs(&[45]));
}

#[tokio::test(start_paused = true)]
async fn other_errors_reset_the_too_many_requests_count() {
    assert_eq!(status_waits("", &[429, 503, 429]).await, secs(&[30, 2, 30]));
}

#[tokio::test(start_paused = true)]
async fn jittered_too_many_requests_stay_within_twenty_percent() {
    let floors = [30, 60, 120, 240, 300];
    for _ in 0..50 {
        let mut policy = policy(&settings("retry_jitter_mode: Full\n"));
        let waits = waits(&mut policy, statuses(&[429; 5])).await;
        for (wait, floor) in waits.into_iter().zip(floors) {
            let wait = wait.unwrap();
            let floor = Duration::from_secs(floor);
            assert!(
                wait >= floor && wait <= floor.mul_f64(1.2),
                "{wait:?} for {floor:?}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn floors_never_add_attempts() {
    let waits = status_waits("retry_attempts: 2\n", &[503, 429, 503]).await;
    assert_eq!(
        waits,
        vec![
            Some(Duration::from_secs(1)),
            Some(Duration::from_secs(30)),
            None
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn permanent_errors_are_not_retried() {
    for code in [400, 403, 404] {
        assert_eq!(status_waits("", &[code]).await, vec![None], "{code}");
    }
}

#[tokio::test]
async fn success_is_not_retried() {
    let mut policy = policy(&settings(""));
    let server = MockServer::start().await;
    let client = HttpClient::new(None.into(), &ProxyConfig::default()).unwrap();
    let request_to_server = http::Request::get(server.uri()).body(empty_body()).unwrap();
    let mut result: Result<GcsResponse, crate::Error> = Ok(GcsResponse {
        inner: client.send(request_to_server).await.unwrap(),
        metadata: RequestMetadata::default(),
    });
    assert!(policy.retry(&mut request(), &mut result).is_none());
}
