//! The HTTP service, retry classification and retry timing of the `gcp_secops_logs` sink.

use std::{task::Poll, time::Duration};

use bytes::Bytes;
use futures::{
    FutureExt as _,
    future::{self, BoxFuture},
};
use http::{
    Request, StatusCode, Uri,
    header::{self, HeaderValue},
};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use snafu::Snafu;
use tokio::time::{Instant, Sleep, sleep, timeout};
use tower::{
    Layer, Service, limit::RateLimit, retry::Policy, retry::Retry, timeout::Timeout,
    timeout::error::Elapsed,
};
use vector_http::{HttpError, RequestBody, full_body};
use vector_lib::{
    event::EventStatus,
    finalization::{EventFinalizers, Finalizable},
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};

use crate::{
    gcp::GcpAuthenticator,
    http::HttpClient,
    sinks::util::{
        adaptive_concurrency::AdaptiveConcurrencyLimit,
        retries::{FibonacciRetryPolicy, JitterMode, RetryLogic},
        service::TowerRequestSettings,
    },
};

const MAX_DIAGNOSTIC_READ: Duration = Duration::from_secs(2);
const DIAGNOSTIC_READ_MARGIN: Duration = Duration::from_millis(500);
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const MAX_RAW_MESSAGE_CHARS: usize = 256;

pub(super) type SecOpsLogsServiceStack = TransientErrorAsErrored<
    RateLimit<
        AdaptiveConcurrencyLimit<
            Retry<
                SecOpsRetryPolicy<FibonacciRetryPolicy<SecOpsLogsRetryLogic>>,
                Timeout<SecOpsLogsService>,
            >,
            SecOpsLogsRetryLogic,
        >,
    >,
>;

#[derive(Debug)]
pub(super) struct SecOpsLogsResponse {
    status: EventStatus,
    metadata: RequestMetadata,
}

impl SecOpsLogsResponse {
    pub(super) const fn delivered(metadata: RequestMetadata) -> Self {
        Self {
            status: EventStatus::Delivered,
            metadata,
        }
    }

    pub(super) fn errored() -> Self {
        Self {
            status: EventStatus::Errored,
            metadata: RequestMetadata::default(),
        }
    }
}

impl DriverResponse for SecOpsLogsResponse {
    fn event_status(&self) -> EventStatus {
        self.status
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        self.metadata.events_estimated_json_encoded_byte_size()
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.metadata.request_encoded_size())
    }
}

#[derive(Clone, Debug)]
pub(super) struct SecOpsLogsRequest {
    pub(super) uri: Uri,
    pub(super) body: Bytes,
    pub(super) content_encoding: Option<&'static str>,
    pub(super) finalizers: EventFinalizers,
    pub(super) metadata: RequestMetadata,
}

impl Finalizable for SecOpsLogsRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.finalizers)
    }
}

impl MetaDescriptive for SecOpsLogsRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

#[derive(Debug, Snafu)]
pub(super) enum SecOpsLogsError {
    #[snafu(display("Server responded with an error: {}{}", code, format_message(message.as_deref())))]
    Status {
        code: StatusCode,
        message: Option<String>,
    },
    #[snafu(display("Failed to make HTTP(S) request: {}", error))]
    Http { error: HttpError },
    #[snafu(display("Failed to build HTTP request: {}", source))]
    BuildRequest { source: http::Error },
}

pub(super) fn format_message(message: Option<&str>) -> String {
    message
        .map(|message| format!(": {message}"))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SecOpsLogsRetryLogic;

impl RetryLogic for SecOpsLogsRetryLogic {
    type Error = SecOpsLogsError;
    type Request = SecOpsLogsRequest;
    type Response = SecOpsLogsResponse;

    fn is_retriable_error(&self, error: &Self::Error) -> bool {
        match error {
            SecOpsLogsError::Http { error } => error.is_retriable(),
            SecOpsLogsError::Status { code, .. } => is_retriable_status(*code),
            SecOpsLogsError::BuildRequest { .. } => false,
        }
    }
}

fn is_retriable_status(code: StatusCode) -> bool {
    matches!(
        code,
        StatusCode::UNAUTHORIZED | StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
    ) || (code.is_server_error() && code != StatusCode::NOT_IMPLEMENTED)
}

#[derive(Clone, Debug)]
pub(super) struct SecOpsLogsService {
    client: HttpClient,
    creds: GcpAuthenticator,
    attempt_timeout: Duration,
}

impl SecOpsLogsService {
    pub(super) const fn new(
        client: HttpClient,
        creds: GcpAuthenticator,
        attempt_timeout: Duration,
    ) -> Self {
        Self {
            client,
            creds,
            attempt_timeout,
        }
    }

    fn http_request(
        &self,
        request: SecOpsLogsRequest,
    ) -> Result<Request<RequestBody>, http::Error> {
        let mut builder = Request::post(request.uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, request.body.len());
        if let Some(content_encoding) = request.content_encoding {
            builder = builder.header(
                header::CONTENT_ENCODING,
                HeaderValue::from_static(content_encoding),
            );
        }
        let mut http_request = builder.body(full_body(request.body))?;
        self.creds.apply(&mut http_request);
        Ok(http_request)
    }
}

impl Service<SecOpsLogsRequest> for SecOpsLogsService {
    type Response = SecOpsLogsResponse;
    type Error = SecOpsLogsError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: SecOpsLogsRequest) -> Self::Future {
        // The outer timeout starts as soon as `call` returns, so the attempt starts here, not at
        // the first poll.
        let started = Instant::now();
        let attempt_timeout = self.attempt_timeout;
        let metadata = std::mem::take(&mut request.metadata);
        let http_request = match self.http_request(request) {
            Ok(http_request) => http_request,
            Err(source) => {
                return Box::pin(future::ready(Err(SecOpsLogsError::BuildRequest { source })));
            }
        };

        let client = self.client.clone();
        Box::pin(async move {
            let response = client
                .send(http_request)
                .await
                .map_err(|error| SecOpsLogsError::Http { error })?;
            let code = response.status();
            if code.is_success() {
                return Ok(SecOpsLogsResponse::delivered(metadata));
            }
            let budget = diagnostic_read_budget(attempt_timeout, started.elapsed());
            let message = read_error_message(response.into_body(), budget).await;
            Err(SecOpsLogsError::Status { code, message })
        })
    }
}

/// Converts retry-exhausted transient errors into a response with [`EventStatus::Errored`].
///
/// Sits outside the retry and adaptive-concurrency layers so both still observe transient failures
/// as errors, while the driver finalizes exhausted transient requests as `Errored` and permanent
/// failures as `Rejected`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TransientErrorAsErroredLayer;

impl<S> Layer<S> for TransientErrorAsErroredLayer {
    type Service = TransientErrorAsErrored<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TransientErrorAsErrored { inner }
    }
}

#[derive(Clone, Debug)]
pub(super) struct TransientErrorAsErrored<S> {
    inner: S,
}

impl<S> Service<SecOpsLogsRequest> for TransientErrorAsErrored<S>
where
    S: Service<SecOpsLogsRequest, Response = SecOpsLogsResponse, Error = crate::Error>,
    S::Future: Send + 'static,
{
    type Response = SecOpsLogsResponse;
    type Error = crate::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: SecOpsLogsRequest) -> Self::Future {
        let future = self.inner.call(request);
        Box::pin(async move {
            match future.await {
                Ok(response) => Ok(response),
                Err(error) if is_transient_error(&error) => Ok(SecOpsLogsResponse::errored()),
                Err(error) => Err(error),
            }
        })
    }
}

fn is_transient_error(error: &crate::Error) -> bool {
    if let Some(error) = error.downcast_ref::<SecOpsLogsError>() {
        SecOpsLogsRetryLogic.is_retriable_error(error)
    } else {
        error.downcast_ref::<Elapsed>().is_some()
    }
}

// The status is already known. The read must end before the outer timeout (the attempt timeout,
// or `healthcheck.timeout` for the healthcheck), or the result would become `Elapsed` and lose
// the status.
pub(super) fn diagnostic_read_budget(attempt_timeout: Duration, elapsed: Duration) -> Duration {
    attempt_timeout
        .saturating_sub(elapsed)
        .saturating_sub(DIAGNOSTIC_READ_MARGIN)
        .min(MAX_DIAGNOSTIC_READ)
}

pub(super) async fn read_error_message(body: Incoming, budget: Duration) -> Option<String> {
    if budget.is_zero() {
        return None;
    }
    let prefix = timeout(budget, read_body_prefix(body, MAX_ERROR_BODY_BYTES))
        .await
        .ok()??;
    error_message(&prefix)
}

async fn read_body_prefix(mut body: Incoming, limit: usize) -> Option<Vec<u8>> {
    let mut prefix = Vec::new();
    while prefix.len() < limit {
        let Some(frame) = body.frame().await else {
            break;
        };
        if let Ok(chunk) = frame.ok()?.into_data() {
            let remaining = limit - prefix.len();
            prefix.extend_from_slice(chunk.get(..remaining).unwrap_or(&chunk));
        }
    }
    Some(prefix)
}

pub(super) fn error_message(body: &[u8]) -> Option<String> {
    google_error_message(body).or_else(|| raw_text_prefix(body))
}

fn google_error_message(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = value.get("error")?.get("message")?.as_str()?;
    Some(message.to_string())
}

fn raw_text_prefix(body: &[u8]) -> Option<String> {
    let text: String = String::from_utf8_lossy(body)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_RAW_MESSAGE_CHARS)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Minimum retry delays from the Chronicle API documentation: at least 1 s after a retriable
/// error, and an exponential back-off from 30 s after a 429.
#[derive(Clone, Copy, Debug)]
pub(super) struct RetryFloors {
    retriable: Duration,
    first_too_many_requests: Duration,
    max_too_many_requests: Duration,
}

impl RetryFloors {
    // The 300 s cap is this sink's choice; Google documents only the 30 s minimum.
    pub(super) fn google(settings: &TowerRequestSettings) -> Self {
        Self {
            retriable: Duration::from_secs(1),
            first_too_many_requests: Duration::from_secs(30),
            max_too_many_requests: settings.retry_max_duration.max(Duration::from_secs(300)),
        }
    }

    #[cfg(test)]
    pub(super) const fn new(
        retriable: Duration,
        first_too_many_requests: Duration,
        max_too_many_requests: Duration,
    ) -> Self {
        Self {
            retriable,
            first_too_many_requests,
            max_too_many_requests,
        }
    }

    fn too_many_requests(&self, consecutive: u32) -> Duration {
        let factor = 1_u32
            .checked_shl(consecutive.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.first_too_many_requests
            .saturating_mul(factor)
            .min(self.max_too_many_requests)
    }
}

/// Wraps the inner retry policy and never waits less than the floor for the outcome.
///
/// The inner policy decides whether to retry and how many attempts remain.
#[derive(Clone, Debug)]
pub(super) struct SecOpsRetryPolicy<P> {
    inner: P,
    floors: RetryFloors,
    jitter_mode: JitterMode,
    consecutive_too_many_requests: u32,
}

impl<P> SecOpsRetryPolicy<P> {
    pub(super) const fn new(inner: P, floors: RetryFloors, jitter_mode: JitterMode) -> Self {
        Self {
            inner,
            floors,
            jitter_mode,
            consecutive_too_many_requests: 0,
        }
    }

    fn next_floor<Res>(&mut self, result: &Result<Res, crate::Error>) -> Duration {
        if is_too_many_requests(result) {
            self.consecutive_too_many_requests =
                self.consecutive_too_many_requests.saturating_add(1);
            let floor = self
                .floors
                .too_many_requests(self.consecutive_too_many_requests);
            add_too_many_requests_jitter(floor, self.jitter_mode)
        } else {
            self.consecutive_too_many_requests = 0;
            self.floors.retriable
        }
    }
}

type FloorFuture<F> = future::Map<future::Join<F, Sleep>, fn(((), ()))>;

impl<P, Req, Res> Policy<Req, Res, crate::Error> for SecOpsRetryPolicy<P>
where
    P: Policy<Req, Res, crate::Error>,
{
    type Future = FloorFuture<P::Future>;

    fn retry(
        &mut self,
        req: &mut Req,
        result: &mut Result<Res, crate::Error>,
    ) -> Option<Self::Future> {
        let inner = self.inner.retry(req, result)?;
        let floor = self.next_floor(result);
        debug!(floor_ms = %floor.as_millis(), "Waiting at least the Chronicle API minimum before the retry.");
        Some(future::join(inner, sleep(floor)).map(ignore_outputs as fn(((), ()))))
    }

    fn clone_request(&mut self, req: &Req) -> Option<Req> {
        self.inner.clone_request(req)
    }
}

const fn ignore_outputs(_: ((), ())) {}

fn is_too_many_requests<Res>(result: &Result<Res, crate::Error>) -> bool {
    let Err(error) = result else {
        return false;
    };
    matches!(
        error.downcast_ref::<SecOpsLogsError>(),
        Some(SecOpsLogsError::Status { code, .. }) if *code == StatusCode::TOO_MANY_REQUESTS
    )
}

// Positive jitter only, so throttled sinks spread out without going below the floor.
fn add_too_many_requests_jitter(floor: Duration, jitter_mode: JitterMode) -> Duration {
    match jitter_mode {
        JitterMode::None => floor,
        JitterMode::Full => {
            let max_extra_ms = u64::try_from(floor.as_millis() / 5).unwrap_or(u64::MAX);
            floor.saturating_add(Duration::from_millis(rand::random_range(0..=max_extra_ms)))
        }
    }
}
