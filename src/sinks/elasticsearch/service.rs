use std::{
    collections::BTreeMap,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures::future::BoxFuture;
use http::{
    HeaderName, HeaderValue, Request, Response, Uri,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE},
};
use http_body_util::BodyExt;
use tower::{Service, service_fn};
use tower_http::decompression::Decompression;
use vector_http::full_body;
use vector_lib::{
    ByteSizeOf,
    internal_event::emit,
    json_size::JsonSize,
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};

use super::{ElasticsearchCommon, ElasticsearchConfig};
use crate::{
    event::{EventFinalizers, EventStatus, Finalizable},
    http::HttpClient,
    internal_events::{EndpointBytesSent, SinkRequestBuildError},
    sinks::{
        elasticsearch::{encoder::ProcessedEvent, request_builder::ElasticsearchRequestBuilder},
        util::{Compression, ElementCount, auth::Auth, uri::protocol_endpoint},
    },
};

#[derive(Clone, Debug)]
pub struct ElasticsearchRequest {
    pub payload: Bytes,
    pub finalizers: EventFinalizers,
    pub batch_size: usize,
    pub events_byte_size: JsonSize,
    pub metadata: RequestMetadata,
    pub original_events: Vec<ProcessedEvent>, //store original_events for reconstruct request when retrying
    pub elasticsearch_request_builder: ElasticsearchRequestBuilder,
    /// Per-batch rendered values for dynamic (`request.headers`) templates.
    pub headers: BTreeMap<String, String>,
}

impl ByteSizeOf for ElasticsearchRequest {
    fn allocated_bytes(&self) -> usize {
        self.payload.allocated_bytes() + self.finalizers.allocated_bytes()
    }
}

impl ElementCount for ElasticsearchRequest {
    fn element_count(&self) -> usize {
        self.batch_size
    }
}

impl Finalizable for ElasticsearchRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.finalizers)
    }
}

impl MetaDescriptive for ElasticsearchRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.metadata
    }
}

/// Sends bulk requests through the shared native HTTP client.
///
/// Bulk requests may need asynchronous AWS signing with a service-specific payload hash, so
/// this service builds requests itself instead of using the generic `http::HttpService`.
/// It requests and decodes compressed responses.
#[derive(Clone)]
pub struct ElasticsearchService {
    client: HttpClient,
    http_request_builder: Arc<HttpRequestBuilder>,
    protocol: Arc<str>,
    endpoint: Arc<str>,
}

impl ElasticsearchService {
    pub fn new(
        http_client: HttpClient,
        http_request_builder: HttpRequestBuilder,
    ) -> ElasticsearchService {
        let (protocol, endpoint) = protocol_endpoint(http_request_builder.bulk_uri.clone());
        ElasticsearchService {
            client: http_client,
            http_request_builder: Arc::new(http_request_builder),
            protocol: protocol.into(),
            endpoint: endpoint.into(),
        }
    }
}

pub struct HttpRequestBuilder {
    pub bulk_uri: Uri,
    pub auth: Option<Auth>,
    pub service_type: crate::sinks::elasticsearch::OpenSearchServiceType,
    pub compression: Compression,
    /// Non-templated `request.headers` values applied to every bulk request.
    pub static_headers: BTreeMap<String, String>,
}

impl HttpRequestBuilder {
    pub fn new(
        common: &ElasticsearchCommon,
        config: &ElasticsearchConfig,
        static_headers: BTreeMap<String, String>,
    ) -> HttpRequestBuilder {
        HttpRequestBuilder {
            bulk_uri: common.bulk_uri.clone(),
            auth: common.auth.clone(),
            service_type: common.service_type.clone(),
            compression: config.compression,
            static_headers,
        }
    }

    /// Builds and authenticates a bulk request.
    ///
    /// # Errors
    /// Returns an error if headers are invalid for HTTP, AWS credentials cannot be loaded, or the
    /// request cannot be signed.
    #[cfg_attr(
        not(feature = "aws-core"),
        expect(
            clippy::unused_async,
            reason = "AWS request signing requires await when aws-core is enabled."
        )
    )]
    pub async fn build_request(
        &self,
        es_req: ElasticsearchRequest,
    ) -> Result<Request<Bytes>, crate::Error> {
        let mut builder = Request::post(self.bulk_uri.clone());

        builder = builder.header(CONTENT_TYPE, "application/x-ndjson");

        if let Some(ce) = self.compression.content_encoding() {
            builder = builder.header(CONTENT_ENCODING, ce);
        }

        if let Some(ae) = self.compression.accept_encoding() {
            builder = builder.header(ACCEPT_ENCODING, ae);
        }

        let headers = builder.headers_mut().expect(
            "Failed to access headers in http::Request builder- builder has errors.",
        );

        for (header, value) in &self.static_headers {
            let header = HeaderName::from_bytes(header.as_bytes())
                .map_err(|e| format!("Invalid header name '{header}': {e}"))?;
            // Omit the raw value from the error — it may contain credentials.
            let value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|e| format!("Invalid header value for '{header}': {e}"))?;
            headers.append(header, value);
        }

        // Rendered template values can include bytes HTTP rejects (e.g. newlines).
        // Validate like the HTTP sink instead of panicking in `.body(...).expect(...)`.
        for (header, value) in &es_req.headers {
            let header = HeaderName::from_bytes(header.as_bytes())
                .map_err(|e| format!("Invalid header name '{header}': {e}"))?;
            let value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|e| format!("Invalid header value for '{header}': {e}"))?;
            headers.append(header, value);
        }

        let mut request = builder
            .body(es_req.payload)
            .map_err(|e| format!("Invalid Elasticsearch bulk request: {e}"))?;

        if let Some(auth) = &self.auth {
            match auth {
                Auth::Basic(auth) => {
                    auth.apply(&mut request);
                }
                #[cfg(feature = "aws-core")]
                Auth::Aws {
                    credentials_provider: provider,
                    region,
                } => {
                    crate::sinks::elasticsearch::sign_request(
                        &self.service_type,
                        &mut request,
                        provider,
                        Some(region),
                    )
                    .await?;
                }
            }
        }

        Ok(request)
    }
}

pub struct ElasticsearchResponse {
    pub http_response: Response<Bytes>,
    pub event_status: EventStatus,
    pub events_byte_size: GroupedCountByteSize,
}

impl DriverResponse for ElasticsearchResponse {
    fn event_status(&self) -> EventStatus {
        self.event_status
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }
}

impl Service<ElasticsearchRequest> for ElasticsearchService {
    type Response = ElasticsearchResponse;
    type Error = crate::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    // Emission of an internal event in case of errors is handled upstream by the caller.
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    // Emission of internal events for errors and dropped events is handled upstream by the caller.
    fn call(&mut self, mut req: ElasticsearchRequest) -> Self::Future {
        let client = self.client.clone();
        let http_request_builder = Arc::clone(&self.http_request_builder);
        let protocol = Arc::clone(&self.protocol);
        let endpoint = Arc::clone(&self.endpoint);
        Box::pin(async move {
            let events_byte_size =
                std::mem::take(req.metadata_mut()).into_events_estimated_json_encoded_byte_size();
            let request = http_request_builder
                .build_request(req)
                .await
                .inspect_err(|error| {
                    emit(SinkRequestBuildError { error });
                })?;
            let byte_size = request.body().len();

            // Transport errors are emitted as `GotHttpWarning` by `HttpClient::send`; the driver
            // counts the component error once retries are exhausted.
            let mut service = Decompression::new(service_fn(|request| client.send(request)));
            let response = service.call(request.map(full_body)).await?;

            if response.status().is_success() {
                emit(EndpointBytesSent {
                    byte_size,
                    protocol: &protocol,
                    endpoint: &endpoint,
                });
            }

            let (parts, body) = response.into_parts();
            let http_response = Response::from_parts(parts, body.collect().await?.to_bytes());

            let event_status = get_event_status(&http_response);
            Ok(ElasticsearchResponse {
                http_response,
                event_status,
                events_byte_size,
            })
        })
    }
}

// This event is not part of the event framework but is kept because some users were depending on it
// to identify the number of errors returned by Elasticsearch. It can be dropped when we have better
// telemetry. Ref: #15886
fn emit_bad_response_error(response: &Response<Bytes>) {
    let error_code = format!("http_response_{}", response.status().as_u16());

    error!(
        message =  "Response contained errors.",
        error_code = error_code,
        response = ?response,
    );
}

fn get_event_status(response: &Response<Bytes>) -> EventStatus {
    let status = response.status();
    if status.is_success() {
        let body = String::from_utf8_lossy(response.body());
        if body.contains("\"errors\":true") {
            emit_bad_response_error(response);
            EventStatus::Rejected
        } else {
            EventStatus::Delivered
        }
    } else if status.is_server_error() {
        emit_bad_response_error(response);
        EventStatus::Errored
    } else {
        emit_bad_response_error(response);
        EventStatus::Rejected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sinks::elasticsearch::{
        OpenSearchServiceType,
        encoder::ElasticsearchEncoder,
        request_builder::ElasticsearchRequestBuilder,
    };
    use crate::codecs::Transformer;

    fn dummy_request(headers: BTreeMap<String, String>) -> ElasticsearchRequest {
        ElasticsearchRequest {
            payload: Bytes::from("{\"index\":{}}\n{}\n"),
            finalizers: EventFinalizers::default(),
            batch_size: 1,
            events_byte_size: JsonSize::zero(),
            metadata: RequestMetadata::default(),
            original_events: Vec::new(),
            elasticsearch_request_builder: ElasticsearchRequestBuilder {
                compression: Compression::None,
                encoder: ElasticsearchEncoder {
                    transformer: Transformer::default(),
                    doc_type: "_doc".into(),
                    suppress_type_name: true,
                },
            },
            headers,
        }
    }

    #[tokio::test]
    async fn invalid_rendered_header_value_returns_error_not_panic() {
        let builder = HttpRequestBuilder {
            bulk_uri: "http://localhost:9200/_bulk".parse().unwrap(),
            auth: None,
            service_type: OpenSearchServiceType::Managed,
            compression: Compression::None,
            static_headers: BTreeMap::new(),
        };
        let mut headers = BTreeMap::new();
        // Newline is rejected by http::HeaderValue; old code deferred that into
        // `.body(...).expect(...)` and paniced the sink task.
        headers.insert("X-Env".into(), "env-DEV\n".into());

        let err = builder
            .build_request(dummy_request(headers))
            .await
            .expect_err("invalid header must be a request-build error");
        assert!(
            err.to_string().contains("Invalid header value"),
            "unexpected error: {err}"
        );
    }
}
