use futures::future::BoxFuture;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use prost::Message;
use snafu::Snafu;
use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::task::{Context, Poll};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::{Request, Status};
use tower::Service;
use vector_http::{GrpcTransport, HttpError};
use vector_lib::internal_event::emit;
use vector_lib::{
    event::EventStatus,
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};

use crate::sinks::util::metadata::RequestMetadataBuilder;
use crate::sinks::util::retries::{RetryAction, RetryLogic};

use super::proto::google::cloud::bigquery::storage::v1 as proto;
use crate::event::{EventFinalizers, Finalizable};
use crate::gcp::GcpAuthenticator;
use crate::internal_events::{GcpBigqueryRetriesExhaustedError, GcpBigqueryRowsRejectedError};

/// Characters left unescaped in the `x-goog-request-params` header.
const REQUEST_PARAMS_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone)]
pub(super) struct RequestAuth {
    auth: GcpAuthenticator,
    request_params: MetadataValue<Ascii>,
}

impl RequestAuth {
    /// Metadata for `AppendRows`, which routes on the `write_stream` field.
    pub(super) fn for_append_rows(
        auth: GcpAuthenticator,
        write_stream: &str,
    ) -> crate::Result<Self> {
        Self::new(auth, "write_stream", write_stream)
    }

    /// Metadata for `GetWriteStream`, which routes on the `name` field.
    pub(super) fn for_get_write_stream(
        auth: GcpAuthenticator,
        write_stream: &str,
    ) -> crate::Result<Self> {
        Self::new(auth, "name", write_stream)
    }

    /// `param` is the request field BigQuery routes on which varies depending on the API.
    /// gRPC callers must send it so that requests to datasets outside the US multi-region
    /// reach the correct region.
    fn new(auth: GcpAuthenticator, param: &str, write_stream: &str) -> crate::Result<Self> {
        let request_params = format!(
            "{param}={}",
            utf8_percent_encode(write_stream, REQUEST_PARAMS_ESCAPE)
        )
        .parse()?;
        Ok(Self {
            auth,
            request_params,
        })
    }

    /// Wraps `message` in a request carrying the current token and the routing metadata.
    pub(super) fn request<T>(&self, message: T) -> Result<Request<T>, Status> {
        let mut request = Request::new(message);
        if let Some(token) = self.auth.make_token() {
            let value: MetadataValue<_> = token
                .parse()
                .map_err(|e| tonic::Status::unauthenticated(format!("{e:?}")))?;
            request.metadata_mut().insert("authorization", value);
        }
        request
            .metadata_mut()
            .insert("x-goog-request-params", self.request_params.clone());
        Ok(request)
    }
}

/// A row's event finalizers and metadata so rows can be individually rejected.
#[derive(Clone)]
pub(super) struct BigqueryRow {
    pub finalizers: EventFinalizers,
    pub metadata: RequestMetadataBuilder,
}

impl std::fmt::Debug for BigqueryRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BigqueryRow")
            .field("finalizers", &self.finalizers)
            .finish_non_exhaustive()
    }
}

impl BigqueryRow {
    /// Merges the finalizers and metadata of the rows in a request.
    pub(super) fn merged(rows: &[Self]) -> (EventFinalizers, RequestMetadataBuilder) {
        let mut finalizers = EventFinalizers::DEFAULT;
        let mut metadata = RequestMetadataBuilder::new(
            0,
            0,
            vector_lib::config::telemetry().create_request_count_byte_size(),
        );
        for row in rows {
            finalizers.merge(row.finalizers.clone());
            metadata.merge(row.metadata.clone());
        }
        (finalizers, metadata)
    }
}

/// Rows removed from a request because BigQuery reported errors for them.
///
/// Their final status is decided once the outcome of the other rows is known. Rejecting them right away
/// would make a batch notifier they share with the other rows report `Rejected`, even if the other
/// rows later fail transiently and should be redelivered.
#[derive(Clone, Debug, Default)]
pub(super) struct FlaggedRows {
    finalizers: EventFinalizers,
    /// Number of rows, tracked separately because an event can have any number of finalizers.
    count: usize,
    reasons: Vec<String>,
}

impl FlaggedRows {
    /// Rejects the rows, once the other rows were delivered.
    ///
    /// `Rejected` takes precedence over the `Delivered` status the driver later applies to the
    /// whole request.
    fn reject(&self) {
        if self.count == 0 {
            return;
        }
        self.finalizers.update_status(EventStatus::Rejected);
        emit(GcpBigqueryRowsRejectedError {
            reason: self.reasons.join("; "),
            count: self.count,
        });
    }
}

#[derive(Clone)]
pub(super) struct BigqueryRequest {
    pub request: proto::AppendRowsRequest,
    pub metadata: RequestMetadata,
    pub finalizers: EventFinalizers,
    pub rows: Arc<[BigqueryRow]>,
    /// Rows earlier attempts removed because BigQuery reported errors for them.
    pub flagged: Arc<FlaggedRows>,
    pub uncompressed_size: usize,
}

impl BigqueryRequest {
    /// Returns the request without the rows at the `flagged` indices.
    fn without_rows(mut self, flagged: &BTreeSet<usize>, reason: &str) -> Self {
        let Some(proto::append_rows_request::Rows::ProtoRows(proto_data)) = &mut self.request.rows
        else {
            debug_assert!(false, "requests are always built with proto rows");
            return self;
        };
        let proto_rows = proto_data.rows.get_or_insert_default();
        let serialized_rows = std::mem::take(&mut proto_rows.serialized_rows);
        debug_assert_eq!(serialized_rows.len(), self.rows.len());
        let mut set_aside = FlaggedRows::clone(&self.flagged);
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut kept_serialized_rows = Vec::with_capacity(self.rows.len());
        for (index, (row, serialized_row)) in self.rows.iter().zip(serialized_rows).enumerate() {
            if flagged.contains(&index) {
                set_aside.finalizers.merge(row.finalizers.clone());
                set_aside.count += 1;
            } else {
                rows.push(row.clone());
                kept_serialized_rows.push(serialized_row);
            }
        }
        set_aside.reasons.push(reason.to_owned());
        proto_rows.serialized_rows = kept_serialized_rows;

        let size = NonZeroUsize::new(proto_data.encoded_len()).unwrap_or(NonZeroUsize::MIN);
        let (_, metadata) = BigqueryRow::merged(&rows);
        self.metadata = metadata.with_request_size(size);
        self.rows = rows.into();
        self.flagged = Arc::new(set_aside);
        self.uncompressed_size = self.request.encoded_len();
        self
    }
}

impl Finalizable for BigqueryRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.finalizers)
    }
}

impl MetaDescriptive for BigqueryRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

#[derive(Debug)]
pub(super) struct BigqueryResponse {
    /// `None` when the request failed with a transient error.
    body: Option<proto::AppendRowsResponse>,
    request_byte_size: GroupedCountByteSize,
    request_uncompressed_size: usize,
    /// The rows of the request this responds to.
    rows: Arc<[BigqueryRow]>,
    /// Rows removed because BigQuery reported errors for them.
    flagged: Arc<FlaggedRows>,
}

impl BigqueryResponse {
    /// A response for a request whose transient failure exhausted its retries.
    fn retries_exhausted() -> Self {
        Self {
            body: None,
            request_byte_size: vector_lib::config::telemetry().create_request_count_byte_size(),
            request_uncompressed_size: 0,
            rows: Vec::new().into(),
            flagged: Arc::default(),
        }
    }

    /// The indices of the rows BigQuery reported errors for, if it reported errors for some but
    /// not all rows, so the other rows can be retried.
    fn partially_flagged_rows(&self) -> Option<BTreeSet<usize>> {
        let flagged: BTreeSet<usize> = self
            .body
            .iter()
            .flat_map(|body| &body.row_errors)
            .filter_map(|error| usize::try_from(error.index).ok())
            .filter(|index| *index < self.rows.len())
            .collect();
        (!flagged.is_empty() && flagged.len() < self.rows.len()).then_some(flagged)
    }

    /// Short description of why BigQuery didn't accept the rows, for logging.
    fn error_summary(&self) -> String {
        let Some(body) = &self.body else {
            return "retries exhausted".to_owned();
        };
        if !body.row_errors.is_empty() {
            let shown: Vec<String> = body
                .row_errors
                .iter()
                .take(5)
                .map(|error| format!("row {}: {}", error.index, error.message))
                .collect();
            return format!(
                "{} row error(s): {}",
                body.row_errors.len(),
                shown.join("; ")
            );
        }
        match &body.response {
            Some(proto::append_rows_response::Response::Error(status)) => format!(
                "{:?} (code {}): {}",
                tonic::Code::from_i32(status.code),
                status.code,
                status.message
            ),
            Some(proto::append_rows_response::Response::AppendResult(_)) | None => {
                "no error details in response".to_owned()
            }
        }
    }
}

impl DriverResponse for BigqueryResponse {
    fn event_status(&self) -> EventStatus {
        let Some(body) = &self.body else {
            // Transient failure, let acknowledging sources redeliver the events.
            return EventStatus::Errored;
        };
        if !body.row_errors.is_empty() {
            // BigQuery appended none of the rows. When only some rows were flagged, the others are
            // retried, or reported as errored once retries are exhausted, so this is final only when
            // every row was flagged.
            return EventStatus::Rejected;
        }
        match &body.response {
            Some(proto::append_rows_response::Response::AppendResult(_)) => EventStatus::Delivered,
            Some(proto::append_rows_response::Response::Error(status)) => {
                // `google.rpc.Code` values are the gRPC status codes.
                match tonic::Code::from_i32(status.code) {
                    // We really shouldn't be able to get here, but just in case
                    tonic::Code::Ok => EventStatus::Delivered,
                    // Permanent errors - retrying won't help
                    tonic::Code::InvalidArgument
                    | tonic::Code::NotFound
                    | tonic::Code::AlreadyExists
                    // PermissionDenied requires human action (IAM changes) to resolve.
                    | tonic::Code::PermissionDenied
                    | tonic::Code::FailedPrecondition
                    | tonic::Code::OutOfRange
                    | tonic::Code::Unimplemented
                    | tonic::Code::DataLoss => EventStatus::Rejected,
                    // Everything else (including Unauthenticated, since a bearer token may have
                    // just expired and a retry will pick up the refreshed token) is transient.
                    _ => EventStatus::Errored,
                }
            }
            // Unexpected response from BigQuery. We should mark the request as Errored.
            None => EventStatus::Errored,
        }
    }
    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.request_byte_size
    }
    fn bytes_sent(&self) -> Option<usize> {
        Some(self.request_uncompressed_size)
    }
}

#[derive(Debug, Snafu)]
pub(super) enum BigqueryServiceError {
    #[snafu(display("BigQuery request failure: {}", status))]
    Request { status: tonic::Status },
    #[snafu(display("BigQuery response stream closed"))]
    ResponseStreamClosed,
}

impl BigqueryServiceError {
    /// Whether this error should be retried.
    pub(super) fn is_retryable(&self) -> bool {
        match self {
            Self::ResponseStreamClosed => true,
            Self::Request { status } if is_transport_failure(status) => true,
            // Allow transient gRPC status codes to be retried.
            Self::Request { status } => matches!(
                status.code(),
                tonic::Code::Unavailable
                | tonic::Code::ResourceExhausted
                | tonic::Code::DeadlineExceeded
                // Internal is documented as a retriable server-side error in `AppendRowsResponse`.
                | tonic::Code::Internal
                // Unauthenticated is included because a bearer token may expire between the token
                // refresher updating it and the request being sent. A retry will pick up a new token.
                | tonic::Code::Unauthenticated
                // Aborted is returned when the server closes the stream (e.g. on restart) and advises
                // clients to reconnect.
                | tonic::Code::Aborted
                // Unknown also covers HTTP errors without a gRPC status.
                | tonic::Code::Unknown
                | tonic::Code::Cancelled
            ),
        }
    }
}

impl From<tonic::Status> for BigqueryServiceError {
    fn from(status: tonic::Status) -> Self {
        Self::Request { status }
    }
}

pub(super) type Transport = GrpcTransport<tonic::body::Body>;

pub(super) type BigQueryWriteClient = proto::big_query_write_client::BigQueryWriteClient<Transport>;

#[derive(Clone)]
pub(super) struct BigqueryService {
    service: BigQueryWriteClient,
    auth: RequestAuth,
}

/// Whether the status was caused by a retriable connection-level failure rather than an error
/// returned by BigQuery.
fn is_transport_failure(status: &tonic::Status) -> bool {
    let mut source = std::error::Error::source(status);
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<HttpError>() {
            return error.is_retriable();
        }
        // Failures reading the response body, such as a connection reset mid-stream.
        if error.is::<std::io::Error>() || error.is::<hyper::Error>() {
            return true;
        }
        source = error.source();
    }
    false
}

#[derive(Clone, Debug)]
pub(super) struct BigqueryRetryLogic;

impl RetryLogic for BigqueryRetryLogic {
    type Error = BigqueryServiceError;
    type Request = BigqueryRequest;
    type Response = BigqueryResponse;

    fn is_retriable_error(&self, error: &Self::Error) -> bool {
        error.is_retryable()
    }

    fn should_retry_response(&self, response: &Self::Response) -> RetryAction<Self::Request> {
        // When rows are flagged, BigQuery appends none of the batch, so set the flagged rows aside
        // and retry the others.
        if let Some(flagged) = response.partially_flagged_rows() {
            let reason = response.error_summary();
            return RetryAction::RetryPartial(Box::new(move |request: BigqueryRequest| {
                request.without_rows(&flagged, &reason)
            }));
        }

        match response.event_status() {
            // Dropped means the event was abandoned without finalization.
            // It is never returned by `BigqueryResponse::event_status()` but treat it as a
            // no-op rather than a retriable error.
            EventStatus::Delivered | EventStatus::Recorded | EventStatus::Dropped => {
                RetryAction::Successful
            }
            EventStatus::Errored => RetryAction::Retry(
                format!(
                    "transient error in BigQuery response: {}",
                    response.error_summary()
                )
                .into(),
            ),
            EventStatus::Rejected => RetryAction::DontRetry(
                format!(
                    "permanent error in BigQuery response: {}",
                    response.error_summary()
                )
                .into(),
            ),
        }
    }
}

impl BigqueryService {
    pub(super) fn new(
        transport: Transport,
        origin: http::Uri,
        auth: GcpAuthenticator,
        write_stream: &str,
    ) -> crate::Result<Self> {
        let service = BigQueryWriteClient::with_origin(transport, origin)
            // AppendRowsResponse.row_errors is a repeated field
            // that can grow with batch size, so remove the cap to avoid decoding failures on large
            // error responses.
            .max_decoding_message_size(usize::MAX);
        Ok(Self {
            service,
            auth: RequestAuth::for_append_rows(auth, write_stream)?,
        })
    }
}

impl Service<BigqueryRequest> for BigqueryService {
    type Response = BigqueryResponse;
    type Error = BigqueryServiceError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: BigqueryRequest) -> Self::Future {
        let metadata = std::mem::take(request.metadata_mut());
        let request_byte_size = metadata.into_events_estimated_json_encoded_byte_size();
        let request_uncompressed_size = request.uncompressed_size;
        let rows = Arc::clone(&request.rows);
        let flagged = Arc::clone(&request.flagged);

        let mut client = self.service.clone();
        let auth = self.auth.clone();

        Box::pin(async move {
            // Ideally, we would maintain the gRPC stream, detect when auth expired and re-request with new auth.
            // But issuing a new request every time leads to more comprehensible code with reasonable performance.
            let stream = auth.request(tokio_stream::once(request.request))?;
            let response = client.append_rows(stream).await?;
            match response.into_inner().message().await? {
                Some(body) => {
                    trace!(message = "Received response body from BigQuery.", ?body,);
                    Ok(BigqueryResponse {
                        body: Some(body),
                        request_byte_size,
                        request_uncompressed_size,
                        rows,
                        flagged,
                    })
                }
                None => Err(BigqueryServiceError::ResponseStreamClosed),
            }
        })
    }
}

/// Tower layer, applied outside the retry layer, that reports transient errors which exhausted
/// their retries as an `Errored` response.
///
/// Without this layer the driver maps every `Err` from `Service::call` to
/// `EventStatus::Rejected`, which would drop transient-but-exhausted failures
/// as if they were permanent.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RetriesExhaustedAsErroredLayer;

impl<S> tower::Layer<S> for RetriesExhaustedAsErroredLayer {
    type Service = RetriesExhaustedAsErrored<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RetriesExhaustedAsErrored { inner }
    }
}

#[derive(Clone, Debug)]
pub(super) struct RetriesExhaustedAsErrored<S> {
    inner: S,
}

impl<S> Service<BigqueryRequest> for RetriesExhaustedAsErrored<S>
where
    S: Service<BigqueryRequest, Response = BigqueryResponse, Error = crate::Error>,
    S::Future: Send + 'static,
{
    type Response = BigqueryResponse;
    type Error = crate::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: BigqueryRequest) -> Self::Future {
        let count = request.get_metadata().event_count();
        let future = self.inner.call(request);
        Box::pin(async move {
            match future.await {
                Ok(mut response) => {
                    if response.partially_flagged_rows().is_some() {
                        // Retries ran out before the rows BigQuery didn't flag could be retried, so
                        // report every row, including flagged ones, as errored.
                        let reason = response.error_summary();
                        response.body = None;
                        emit(GcpBigqueryRetriesExhaustedError { reason, count });
                    } else {
                        match response.event_status() {
                            // The flagged rows can be rejected now that the others were delivered.
                            EventStatus::Delivered => response.flagged.reject(),
                            // The retry layer only returns an `Errored` response once a transient
                            // error has exhausted its retries. Every row, including flagged ones,
                            // is reported as errored so acknowledging sources can redeliver the
                            // batch.
                            EventStatus::Errored => emit(GcpBigqueryRetriesExhaustedError {
                                reason: response.error_summary(),
                                count,
                            }),
                            // The driver rejects and counts every row, including flagged ones.
                            _ => {}
                        }
                    }
                    Ok(response)
                }
                Err(error) => {
                    // Anything that isn't a `BigqueryServiceError` (eg request timeout) is retried, so it's transient.
                    let retriable = error
                        .downcast_ref::<BigqueryServiceError>()
                        .is_none_or(BigqueryServiceError::is_retryable);
                    if retriable {
                        emit(GcpBigqueryRetriesExhaustedError {
                            reason: error.to_string(),
                            count,
                        });
                        Ok(BigqueryResponse::retries_exhausted())
                    } else {
                        Err(error)
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio_stream::wrappers::UnboundedReceiverStream;
    use tonic::{Request, Response, Status};
    use tower::Service;
    use vector_lib::request_metadata::RequestMetadata;

    use vector_lib::event::{
        BatchNotifier, BatchStatus, EventArray, LogEvent, MetricValue, ObjectMap,
    };
    use vector_lib::metrics::Controller;

    use super::{
        BigqueryRequest, BigqueryService, EventFinalizers, GrpcTransport, Transport, proto,
    };
    use crate::config::SinkConfig;
    use crate::sinks::gcp::bigquery::BigqueryConfig;
    use crate::test_util::components::init_test;

    /// How the fake server handles `AppendRows` calls.
    enum AppendRows {
        /// Forward each request to the test, which sends the response.
        Forward,
        /// Fail every call with this status.
        Fail(Status),
        /// Panic on the first call, then forward.
        PanicOnFirstCall,
    }

    /// A dumb `BigQueryWrite` server that can be used to test the `BigqueryService`.
    struct BigqueryServer {
        behavior: AppendRows,
        append_rows_calls: Arc<AtomicUsize>,
        append_rows_request_sender: UnboundedSender<(
            proto::AppendRowsRequest,
            tokio::sync::oneshot::Sender<Result<proto::AppendRowsResponse, Status>>,
        )>,
    }

    #[async_trait::async_trait]
    impl proto::big_query_write_server::BigQueryWrite for BigqueryServer {
        async fn create_write_stream(
            &self,
            _request: Request<proto::CreateWriteStreamRequest>,
        ) -> Result<Response<proto::WriteStream>, Status> {
            unimplemented!()
        }

        type AppendRowsStream =
            UnboundedReceiverStream<std::result::Result<proto::AppendRowsResponse, Status>>;

        async fn append_rows(
            &self,
            request: Request<tonic::Streaming<proto::AppendRowsRequest>>,
        ) -> std::result::Result<Response<Self::AppendRowsStream>, Status> {
            let call = self.append_rows_calls.fetch_add(1, Ordering::SeqCst);
            match &self.behavior {
                AppendRows::Fail(status) => return Err(status.clone()),
                AppendRows::PanicOnFirstCall if call == 0 => {
                    panic!("fake BigQuery server panicked on purpose")
                }
                AppendRows::Forward | AppendRows::PanicOnFirstCall => {}
            }

            let mut streaming = request.into_inner();
            let (sender, receiver) =
                unbounded_channel::<Result<proto::AppendRowsResponse, Status>>();
            let message_sender = self.append_rows_request_sender.clone();
            tokio::spawn(async move {
                loop {
                    match streaming.message().await.unwrap() {
                        Some(message) => {
                            let (stream_sender, stream_receiver) = tokio::sync::oneshot::channel();
                            message_sender.send((message, stream_sender)).unwrap();
                            let response = stream_receiver.await.unwrap();
                            sender.send(response).unwrap();
                        }
                        None => {
                            return;
                        }
                    }
                }
            });
            let receiver_stream = UnboundedReceiverStream::new(receiver);
            Ok(Response::new(receiver_stream))
        }

        async fn get_write_stream(
            &self,
            _request: Request<proto::GetWriteStreamRequest>,
        ) -> std::result::Result<Response<proto::WriteStream>, Status> {
            unimplemented!()
        }

        async fn finalize_write_stream(
            &self,
            _request: Request<proto::FinalizeWriteStreamRequest>,
        ) -> std::result::Result<Response<proto::FinalizeWriteStreamResponse>, Status> {
            unimplemented!()
        }

        async fn batch_commit_write_streams(
            &self,
            _request: Request<proto::BatchCommitWriteStreamsRequest>,
        ) -> std::result::Result<Response<proto::BatchCommitWriteStreamsResponse>, Status> {
            unimplemented!()
        }

        async fn flush_rows(
            &self,
            _request: Request<proto::FlushRowsRequest>,
        ) -> std::result::Result<Response<proto::FlushRowsResponse>, Status> {
            unimplemented!()
        }
    }

    /// Create a `TcpListener` on some arbitrary local address and a plaintext transport and origin for it
    async fn create_tcp_listener() -> (tokio::net::TcpListener, Transport, http::Uri) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}").parse().unwrap();
        let client = vector_http::Http2Client::new(
            crate::tls::MaybeTlsSettings::Raw(()),
            &crate::config::ProxyConfig::default(),
            hyper_util::client::legacy::Builder::new(hyper_util::rt::TokioExecutor::new()),
        )
        .unwrap();
        (listener, GrpcTransport(client), origin)
    }

    type RequestReceiver = UnboundedReceiver<(
        proto::AppendRowsRequest,
        tokio::sync::oneshot::Sender<Result<proto::AppendRowsResponse, Status>>,
    )>;

    /// A running fake `BigqueryServer`.
    struct TestServer {
        transport: Transport,
        origin: http::Uri,
        receiver: RequestReceiver,
        append_rows_calls: Arc<AtomicUsize>,
        shutdown: tokio::sync::oneshot::Sender<()>,
        join_handle: tokio::task::JoinHandle<()>,
    }

    async fn start_server(behavior: AppendRows) -> TestServer {
        let (sender, receiver) = unbounded_channel();
        let append_rows_calls = Arc::new(AtomicUsize::new(0));
        let bigquery_server = BigqueryServer {
            behavior,
            append_rows_calls: Arc::clone(&append_rows_calls),
            append_rows_request_sender: sender,
        };
        let (listener, transport, origin) = create_tcp_listener().await;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let router = tonic::transport::server::Server::builder().add_service(
            proto::big_query_write_server::BigQueryWriteServer::new(bigquery_server),
        );
        let join_handle = tokio::spawn(async move {
            router
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    shutdown_rx.map(|x| x.unwrap()),
                )
                .await
                .unwrap();
        });
        TestServer {
            transport,
            origin,
            receiver,
            append_rows_calls,
            shutdown: shutdown_tx,
            join_handle,
        }
    }

    async fn run_server() -> (
        BigqueryService,
        RequestReceiver,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let server = start_server(AppendRows::Forward).await;
        let service = BigqueryService::new(
            server.transport,
            server.origin,
            crate::gcp::GcpAuthenticator::None,
            "test",
        )
        .unwrap();
        (
            service,
            server.receiver,
            server.shutdown,
            server.join_handle,
        )
    }

    fn append_result() -> proto::AppendRowsResponse {
        proto::AppendRowsResponse {
            response: Some(proto::append_rows_response::Response::AppendResult(
                proto::append_rows_response::AppendResult { offset: None },
            )),
            ..Default::default()
        }
    }

    fn row_error(index: i64) -> proto::AppendRowsResponse {
        proto::AppendRowsResponse {
            row_errors: vec![proto::RowError {
                index,
                code: proto::row_error::RowErrorCode::FieldsError as i32,
                message: "bad row".to_owned(),
            }],
            ..Default::default()
        }
    }

    fn body_error(code: tonic::Code) -> proto::AppendRowsResponse {
        proto::AppendRowsResponse {
            response: Some(proto::append_rows_response::Response::Error(
                super::super::proto::google::rpc::Status {
                    code: code as i32,
                    message: "bad request".to_owned(),
                    details: Vec::new(),
                },
            )),
            ..Default::default()
        }
    }

    fn serialized_rows(request: &proto::AppendRowsRequest) -> Vec<bytes::Bytes> {
        match &request.rows {
            Some(proto::append_rows_request::Rows::ProtoRows(data)) => {
                data.rows.clone().unwrap().serialized_rows
            }
            _ => panic!("request has no proto rows"),
        }
    }

    /// Asserts the sink sent the three rows, then retried only the rows BigQuery didn't flag
    /// (all but row 1).
    fn assert_retried_unflagged_rows(run: &SinkRun) {
        assert_eq!(run.calls, 2);
        let first = serialized_rows(&run.requests[0]);
        assert_eq!(first.len(), 3);
        assert_eq!(
            serialized_rows(&run.requests[1]),
            [first[0].clone(), first[2].clone()]
        );
    }

    /// The total of `component_discarded_events_total` across its series.
    fn discarded_events() -> f64 {
        Controller::get()
            .unwrap()
            .capture_metrics()
            .iter()
            .filter(|metric| metric.name() == "component_discarded_events_total")
            .map(|metric| match metric.value() {
                MetricValue::Counter { value } => *value,
                value => panic!("unexpected metric value {value:?}"),
            })
            .sum()
    }

    /// Which batch notifiers the events are attached to.
    enum Notifiers {
        /// Each event has its own notifier.
        PerEvent,
        /// All events share one notifier, as when they come from one upstream request.
        Shared,
    }

    struct SinkRun {
        statuses: Vec<BatchStatus>,
        calls: usize,
        requests: Vec<proto::AppendRowsRequest>,
    }

    async fn run_sink(
        append_rows: AppendRows,
        retry_attempts: usize,
        notifiers: Notifiers,
        respond: impl Fn(usize) -> Result<proto::AppendRowsResponse, Status> + Send + 'static,
    ) -> SinkRun {
        let mut server = start_server(append_rows).await;
        let responder = tokio::spawn(async move {
            let mut requests = vec![];
            while let Some((request, responder)) = server.receiver.recv().await {
                _ = responder.send(respond(requests.len()));
                requests.push(request);
            }
            requests
        });
        let desc_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("lib/codecs/tests/data/protobuf/integration.desc");
        let config = format!(
            r#"
            project = "testproject"
            dataset = "testdataset"
            table = "integration"
            endpoint = "{}"
            skip_authentication = true
            request.retry_attempts = {retry_attempts}
            request.retry_initial_backoff_secs = 1
            request.retry_jitter_mode = "None"
            encoding.protobuf.desc_file = {}
            encoding.protobuf.message_type = "test.Integration"
            "#,
            server.origin,
            toml::Value::String(desc_file.to_string_lossy().into_owned()),
        );
        let (config, cx) = crate::sinks::util::test::load_sink::<BigqueryConfig>(&config).unwrap();
        let (sink, _healthcheck) = config.build(cx).await.unwrap();

        let mut events = vec![];
        let mut receivers = vec![];
        let shared = matches!(notifiers, Notifiers::Shared).then(BatchNotifier::new_with_receiver);
        for count in 0..3_i64 {
            let batch = if let Some((batch, _)) = &shared {
                BatchNotifier::clone(batch)
            } else {
                let (batch, receiver) = BatchNotifier::new_with_receiver();
                receivers.push(receiver);
                batch
            };
            let event = LogEvent::from(ObjectMap::from([
                ("time".into(), 0.into()),
                ("count".into(), count.into()),
                ("message".into(), "hello".into()),
            ]))
            .with_batch_notifier(&batch);
            events.push(EventArray::from(event));
        }
        if let Some((batch, receiver)) = shared {
            // The batch completes once every reference to its notifier is dropped.
            drop(batch);
            receivers.push(receiver);
        }
        sink.run(futures::stream::iter(events)).await.unwrap();
        let mut statuses = vec![];
        for receiver in receivers {
            statuses.push(receiver.await);
        }

        let calls = server.append_rows_calls.load(Ordering::SeqCst);
        server.shutdown.send(()).unwrap();
        server.join_handle.await.unwrap();
        let requests = responder.await.unwrap();
        SinkRun {
            statuses,
            calls,
            requests,
        }
    }

    #[tokio::test]
    async fn permanent_rpc_error_is_rejected_without_retry() {
        let run = run_sink(
            AppendRows::Fail(Status::invalid_argument("bad rows")),
            3,
            Notifiers::PerEvent,
            |_| Ok(append_result()),
        )
        .await;
        assert_eq!(run.statuses, [BatchStatus::Rejected; 3]);
        assert_eq!(run.calls, 1);
    }

    #[tokio::test]
    async fn transient_rpc_error_is_errored_after_retries() {
        let run = run_sink(
            AppendRows::Fail(Status::unavailable("try again")),
            1,
            Notifiers::PerEvent,
            |_| Ok(append_result()),
        )
        .await;
        // Exhausted retries should not be reported as rejected so acknowledging sources can
        // redeliver the events.
        assert_eq!(run.statuses, [BatchStatus::Errored; 3]);
        assert_eq!(run.calls, 2);
    }

    /// A server-side stream reset is retried like other transport failures.
    #[tokio::test]
    async fn server_stream_reset_then_success_is_delivered() {
        let run = run_sink(AppendRows::PanicOnFirstCall, 2, Notifiers::PerEvent, |_| {
            Ok(append_result())
        })
        .await;
        assert_eq!(run.statuses, [BatchStatus::Delivered; 3]);
        assert_eq!(run.calls, 2);
    }

    #[tokio::test]
    async fn flagged_row_is_rejected_and_valid_rows_are_delivered() {
        let run = run_sink(
            AppendRows::Forward,
            1,
            Notifiers::PerEvent,
            |call| match call {
                0 => Ok(row_error(1)),
                _ => Ok(append_result()),
            },
        )
        .await;
        assert_eq!(
            run.statuses,
            [
                BatchStatus::Delivered,
                BatchStatus::Rejected,
                BatchStatus::Delivered
            ]
        );
        assert_retried_unflagged_rows(&run);
    }

    /// When the rows share a notifier and the retry of the valid rows fails transiently, the batch
    /// must stay retryable even though BigQuery flagged one of its rows.
    #[tokio::test]
    async fn shared_batch_is_errored_when_retry_after_flagged_row_fails() {
        let run = run_sink(
            AppendRows::Forward,
            1,
            Notifiers::Shared,
            |call| match call {
                0 => Ok(row_error(1)),
                _ => Err(Status::unavailable("try again")),
            },
        )
        .await;
        assert_retried_unflagged_rows(&run);
        assert_eq!(run.statuses, [BatchStatus::Errored]);
    }

    /// When no retries are left for the rows BigQuery didn't flag, the batch must stay retryable
    /// even though BigQuery flagged one of its rows.
    #[tokio::test]
    async fn shared_batch_is_errored_when_no_retries_are_left_after_flagged_row() {
        init_test();
        Controller::get().unwrap().reset();
        let run = run_sink(AppendRows::Forward, 0, Notifiers::Shared, |_| {
            Ok(row_error(1))
        })
        .await;
        assert_eq!(run.calls, 1);
        assert_eq!(run.statuses, [BatchStatus::Errored]);
        assert_eq!(discarded_events(), 3.0);
    }

    /// A flagged row is counted as discarded once when the retry of the other rows fails, whether
    /// the retry fails with an RPC error or a permanent error in the response.
    #[tokio::test]
    async fn flagged_rows_are_discarded_once_when_retry_fails() {
        init_test();
        for (retry_response, status) in [
            (Err(Status::unavailable("try again")), BatchStatus::Errored),
            (
                Ok(body_error(tonic::Code::InvalidArgument)),
                BatchStatus::Rejected,
            ),
        ] {
            Controller::get().unwrap().reset();
            let run = run_sink(
                AppendRows::Forward,
                1,
                Notifiers::PerEvent,
                move |call| match call {
                    0 => Ok(row_error(1)),
                    _ => retry_response.clone(),
                },
            )
            .await;
            assert_retried_unflagged_rows(&run);
            assert_eq!(run.statuses, [status; 3]);
            assert_eq!(discarded_events(), 3.0);
        }
    }

    #[tokio::test]
    async fn bigquery_service_stream() {
        let (mut service, mut receiver, shutdown, server_future) = run_server().await;
        // send a request and process the response
        let client_future = tokio::spawn(async move {
            assert!(
                service
                    .poll_ready(&mut std::task::Context::from_waker(
                        futures::task::noop_waker_ref(),
                    ))
                    .is_ready()
            );
            let response = service
                .call(BigqueryRequest {
                    request: proto::AppendRowsRequest {
                        write_stream: "test".to_string(),
                        offset: None,
                        trace_id: String::new(),
                        missing_value_interpretations: BTreeMap::new(),
                        default_missing_value_interpretation: 0,
                        rows: None,
                    },
                    metadata: RequestMetadata::default(),
                    finalizers: EventFinalizers::default(),
                    rows: Vec::new().into(),
                    flagged: Arc::default(),
                    uncompressed_size: 1,
                })
                .await
                .unwrap();
            assert_eq!("ack", response.body.unwrap().write_stream);
        });
        // validate the request
        let (request, responder) = receiver.recv().await.unwrap();
        assert_eq!("test", request.write_stream);
        // respond to the request
        responder
            .send(Ok(proto::AppendRowsResponse {
                response: Some(proto::append_rows_response::Response::AppendResult(
                    proto::append_rows_response::AppendResult { offset: None },
                )),
                write_stream: "ack".into(),
                updated_schema: None,
                row_errors: Vec::new(),
            }))
            .unwrap();
        // clean everything up
        shutdown.send(()).unwrap();
        client_future.await.unwrap();
        server_future.await.unwrap();
    }
}
