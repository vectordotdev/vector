use std::{
    collections::HashSet,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use pin_project::pin_project;
use tower::{Layer, Service};
use vector_lib::configurable::configurable_component;

const PREFLIGHT_VARY: HeaderValue = HeaderValue::from_static(
    "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
);

/// Cross-origin resource sharing (CORS) configuration.
///
/// Note that preflight requests do not generate events.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct CorsConfig {
    /// Origins permitted to send cross-origin requests.
    ///
    /// Each origin must be an HTTP or HTTPS origin, including its port when non-default,
    /// without a path or trailing slash. Use `["*"]` to allow any origin.
    /// Subdomain wildcards and credentialed browser requests are not supported.
    #[configurable(metadata(docs::examples = "https://app.example.com"))]
    pub allowed_origins: Vec<String>,

    /// Additional HTTP headers permitted in cross-origin requests.
    ///
    /// `Content-Type` and `Content-Encoding` are always permitted.
    /// Add `Authorization` here when using HTTP authentication.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "Authorization"))]
    pub allowed_headers: Vec<String>,

    /// Maximum time a browser may cache a successful preflight response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    pub max_age_secs: Option<u32>,
}

#[derive(Debug)]
enum AllowedOrigins {
    Any,
    Exact(HashSet<HeaderValue>),
}

/// Validated CORS policy evaluated directly on incoming request headers.
#[derive(Debug)]
pub struct CorsPolicy {
    allowed_origins: AllowedOrigins,
    allowed_method: Method,
    allowed_method_header: HeaderValue,
    allowed_headers: HashSet<HeaderName>,
    allowed_headers_header: HeaderValue,
    max_age_header: Option<HeaderValue>,
}

enum CorsDecision<ResBody> {
    NotCors,
    ShortCircuit(Response<ResBody>),
    Allow {
        allow_origin: HeaderValue,
        vary_origin: bool,
    },
}

impl CorsConfig {
    pub(crate) fn build(&self, method: Method) -> crate::Result<Arc<CorsPolicy>> {
        let allowed_origins = if self.allowed_origins.iter().any(|origin| origin == "*") {
            if self.allowed_origins.len() != 1 {
                return Err("cors.allowed_origins: `*` must be the only origin".into());
            }
            AllowedOrigins::Any
        } else {
            let mut origins = HashSet::with_capacity(self.allowed_origins.len());
            for origin in &self.allowed_origins {
                let url = url::Url::parse(origin)
                    .map_err(|_| format!("cors.allowed_origins: invalid origin `{origin}`"))?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host_str().is_some_and(|host| host.contains('*'))
                    || url.origin().ascii_serialization() != *origin
                {
                    return Err(format!(
                        "cors.allowed_origins: expected an HTTP or HTTPS origin, got `{origin}`"
                    )
                    .into());
                }
                let header = HeaderValue::from_str(origin).map_err(|_| {
                    format!(
                        "cors.allowed_origins: expected an HTTP or HTTPS origin, got `{origin}`"
                    )
                })?;
                origins.insert(header);
            }
            AllowedOrigins::Exact(origins)
        };

        let mut allowed_headers = HashSet::with_capacity(self.allowed_headers.len() + 2);
        allowed_headers.insert(header::CONTENT_TYPE);
        allowed_headers.insert(header::CONTENT_ENCODING);
        for header in &self.allowed_headers {
            let header = HeaderName::from_bytes(header.as_bytes())
                .map_err(|_| format!("cors.allowed_headers: invalid header name `{header}`"))?;
            allowed_headers.insert(header);
        }

        let mut header_names: Vec<&str> = allowed_headers.iter().map(HeaderName::as_str).collect();
        header_names.sort_unstable();
        let allowed_headers_header = HeaderValue::from_str(&header_names.join(", "))
            .map_err(|_| "cors.allowed_headers: failed to format allowed headers")?;
        let allowed_method_header = HeaderValue::from_str(method.as_str())
            .map_err(|_| "cors: failed to format allowed method")?;
        let max_age_header = self.max_age_secs.map(HeaderValue::from);

        Ok(Arc::new(CorsPolicy {
            allowed_origins,
            allowed_method: method,
            allowed_method_header,
            allowed_headers,
            allowed_headers_header,
            max_age_header,
        }))
    }
}

impl CorsPolicy {
    fn allow_origin_header(&self, origin: &HeaderValue) -> Option<(HeaderValue, bool)> {
        match &self.allowed_origins {
            AllowedOrigins::Any => Some((HeaderValue::from_static("*"), false)),
            AllowedOrigins::Exact(origins) => {
                origins.contains(origin).then(|| (origin.clone(), true))
            }
        }
    }

    fn is_preflight_method_allowed(&self, headers: &HeaderMap) -> Option<bool> {
        let mut methods = headers
            .get_all(header::ACCESS_CONTROL_REQUEST_METHOD)
            .iter();
        let requested = methods.next()?;
        if methods.next().is_some() {
            return Some(false);
        }
        Some(
            Method::from_bytes(requested.as_bytes())
                .is_ok_and(|method| method == self.allowed_method),
        )
    }

    fn are_preflight_headers_allowed(&self, headers: &HeaderMap) -> bool {
        for value in headers.get_all(header::ACCESS_CONTROL_REQUEST_HEADERS) {
            let Ok(value) = value.to_str() else {
                return false;
            };
            for name in value
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
                    return false;
                };
                if !self.allowed_headers.contains(&header_name) {
                    return false;
                }
            }
        }
        true
    }

    fn forbidden_response<ResBody: Default>(preflight: bool) -> Response<ResBody> {
        let mut response = Response::new(ResBody::default());
        *response.status_mut() = StatusCode::FORBIDDEN;
        response.headers_mut().append(
            header::VARY,
            if preflight {
                PREFLIGHT_VARY
            } else {
                HeaderValue::from_static("Origin")
            },
        );
        response
    }

    fn preflight_response<ResBody: Default>(&self, allow_origin: HeaderValue) -> Response<ResBody> {
        let mut response = Response::new(ResBody::default());
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            self.allowed_method_header.clone(),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            self.allowed_headers_header.clone(),
        );
        if let Some(max_age) = &self.max_age_header {
            headers.insert(header::ACCESS_CONTROL_MAX_AGE, max_age.clone());
        }
        headers.append(header::VARY, PREFLIGHT_VARY);
        response
    }

    fn evaluate<ResBody: Default>(
        &self,
        method: &Method,
        headers: &HeaderMap,
    ) -> CorsDecision<ResBody> {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        let Some(origin) = origins.next() else {
            return CorsDecision::NotCors;
        };
        let preflight_method = if method == Method::OPTIONS {
            self.is_preflight_method_allowed(headers)
        } else {
            None
        };
        let is_preflight = preflight_method.is_some();

        if origins.next().is_some() {
            return CorsDecision::ShortCircuit(Self::forbidden_response(is_preflight));
        }

        let Some((allow_origin, vary_origin)) = self.allow_origin_header(origin) else {
            return CorsDecision::ShortCircuit(Self::forbidden_response(is_preflight));
        };

        if let Some(method_allowed) = preflight_method {
            if !method_allowed || !self.are_preflight_headers_allowed(headers) {
                return CorsDecision::ShortCircuit(Self::forbidden_response(true));
            }
            return CorsDecision::ShortCircuit(self.preflight_response(allow_origin));
        }

        CorsDecision::Allow {
            allow_origin,
            vary_origin,
        }
    }
}

/// Apply the validated CORS policy outside admission, authentication, and body processing.
#[derive(Clone)]
pub(crate) struct CorsLayer(pub(crate) Arc<CorsPolicy>);

impl<S> Layer<S> for CorsLayer {
    type Service = CorsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CorsService {
            inner,
            policy: Arc::clone(&self.0),
        }
    }
}

#[derive(Clone)]
pub(crate) struct CorsService<S> {
    inner: S,
    policy: Arc<CorsPolicy>,
}

#[pin_project(project = CorsFutureProj)]
pub(crate) enum CorsFuture<F, ResBody> {
    ShortCircuit(Option<Response<ResBody>>),
    PassThrough(#[pin] F),
    WithHeaders {
        #[pin]
        inner: F,
        allow_origin: Option<HeaderValue>,
        vary_origin: bool,
    },
}

impl<F, ResBody, E> Future for CorsFuture<F, ResBody>
where
    F: Future<Output = Result<Response<ResBody>, E>>,
{
    type Output = Result<Response<ResBody>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            CorsFutureProj::ShortCircuit(response) => Poll::Ready(Ok(response
                .take()
                .expect("CorsFuture polled after completion"))),
            CorsFutureProj::PassThrough(inner) => inner.poll(cx),
            CorsFutureProj::WithHeaders {
                inner,
                allow_origin,
                vary_origin,
            } => {
                let mut response = std::task::ready!(inner.poll(cx))?;
                let headers = response.headers_mut();
                if let Some(allow_origin) = allow_origin.take() {
                    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
                }
                if *vary_origin {
                    headers.append(header::VARY, HeaderValue::from_static("Origin"));
                }
                Poll::Ready(Ok(response))
            }
        }
    }
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for CorsService<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    ResBody: Default,
{
    type Response = Response<ResBody>;
    type Error = S::Error;
    type Future = CorsFuture<S::Future, ResBody>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<ReqBody>) -> Self::Future {
        match self.policy.evaluate(request.method(), request.headers()) {
            CorsDecision::NotCors => CorsFuture::PassThrough(self.inner.call(request)),
            CorsDecision::ShortCircuit(response) => CorsFuture::ShortCircuit(Some(response)),
            CorsDecision::Allow {
                allow_origin,
                vary_origin,
            } => CorsFuture::WithHeaders {
                inner: self.inner.call(request),
                allow_origin: Some(allow_origin),
                vary_origin,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use tower::{ServiceExt, service_fn};

    use super::*;

    const ORIGIN: &str = "https://app.example.com";

    fn config() -> CorsConfig {
        CorsConfig {
            allowed_origins: vec![ORIGIN.into()],
            allowed_headers: vec!["Authorization".into()],
            max_age_secs: Some(3600),
        }
    }

    #[tokio::test]
    async fn cors_ordinary_options_preserve_ingestion_and_origin_validation() {
        let response = request(config(), Method::OPTIONS, Some(ORIGIN), None, None).await;
        assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN
        );
        let response = request(
            config(),
            Method::OPTIONS,
            Some("https://other.example.com"),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }

    #[cfg(feature = "sources-http_server")]
    #[tokio::test]
    async fn cors_http_server_ingests_ordinary_options_but_not_preflights() {
        use crate::{
            SourceSender,
            config::{SourceConfig, SourceContext},
            test_util::{addr::next_addr, wait_for_tcp},
        };
        use futures::StreamExt;
        use serde_json::json;
        use std::time::Duration;

        let (_guard, address) = next_addr();
        let source_config: Box<dyn SourceConfig> = serde_json::from_value(json!({
            "type": "http_server",
            "address": address,
            "method": "OPTIONS",
            "cors": {"allowed_origins": [ORIGIN]},
            "decoding": {"codec": "bytes"},
        }))
        .unwrap();
        let (sender, receiver) = SourceSender::new_test();
        let mut receiver = Box::pin(receiver);
        let source = source_config
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(source);
        wait_for_tcp(address).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!("http://{address}/");

        let preflight = client
            .request(Method::OPTIONS, &url)
            .header(header::ORIGIN, ORIGIN)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "OPTIONS")
            .body("preflight must not be ingested\n")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), http::StatusCode::OK);
        assert!(futures::poll!(receiver.next()).is_pending());

        let response = client
            .request(Method::OPTIONS, &url)
            .header(header::ORIGIN, ORIGIN)
            .body("ordinary OPTIONS\n")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN
        );
        let event = tokio::time::timeout(Duration::from_secs(5), receiver.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event.as_log()["message"].to_string_lossy(),
            "ordinary OPTIONS"
        );

        let response = client
            .request(Method::OPTIONS, url)
            .header(header::ORIGIN, "https://other.example.com")
            .body("forbidden OPTIONS\n")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
        assert!(futures::poll!(receiver.next()).is_pending());
    }

    #[cfg(any(feature = "sources-http_server", feature = "sources-opentelemetry"))]
    async fn assert_cors_source_respects_connection_age(source_type: &str) {
        use crate::{
            SourceSender,
            config::{SourceConfig, SourceContext},
            test_util::{addr::next_addr, wait_for_tcp},
        };
        use serde_json::json;

        let (_http_guard, address) = next_addr();
        let (_grpc_guard, grpc_address) = next_addr();
        let http_config = json!({
            "address": address,
            "keepalive": {"max_connection_age_secs": 0},
            "cors": {"allowed_origins": [ORIGIN]},
        });
        let source_config = if source_type == "opentelemetry" {
            json!({
                "type": source_type,
                "http": http_config,
                "grpc": {"address": grpc_address},
            })
        } else {
            let mut source_config = http_config;
            source_config["type"] = json!(source_type);
            source_config
        };
        let source_config: Box<dyn SourceConfig> = serde_json::from_value(source_config).unwrap();
        let (sender, _receiver) = SourceSender::new_test();
        let source = source_config
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap();
        // Dropping the set also stops the server if an assertion fails.
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(source);
        wait_for_tcp(address).await;

        let client = reqwest::Client::builder()
            .http1_only()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for (method, origin, status) in [
            (Method::OPTIONS, ORIGIN, http::StatusCode::OK),
            (
                Method::POST,
                "https://other.example.com",
                http::StatusCode::FORBIDDEN,
            ),
        ] {
            let response = client
                .request(method, format!("http://{address}/"))
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CONNECTION], "close");
        }
    }

    #[cfg(feature = "sources-http_server")]
    #[tokio::test]
    async fn cors_http_server_respects_connection_age() {
        assert_cors_source_respects_connection_age("http_server").await;
    }

    #[cfg(feature = "sources-opentelemetry")]
    #[tokio::test]
    async fn cors_opentelemetry_respects_connection_age() {
        assert_cors_source_respects_connection_age("opentelemetry").await;
    }

    async fn request(
        config: CorsConfig,
        method: Method,
        origin: Option<&str>,
        requested_method: Option<&str>,
        requested_headers: Option<&str>,
    ) -> Response<()> {
        // An ingestion error models authentication, decoding, and admission failures.
        let inner = service_fn(|_: Request<()>| async {
            Ok::<_, Infallible>(
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(())
                    .unwrap(),
            )
        });
        let service = CorsLayer(config.build(Method::POST).unwrap()).layer(inner);
        let mut request = Request::builder().method(method);
        for (name, value) in [
            (header::ORIGIN, origin),
            (header::ACCESS_CONTROL_REQUEST_METHOD, requested_method),
            (header::ACCESS_CONTROL_REQUEST_HEADERS, requested_headers),
        ] {
            if let Some(value) = value {
                request = request.header(name, value);
            }
        }
        service.oneshot(request.body(()).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn cors_preflight_bypasses_ingestion() {
        let response = request(
            config(),
            Method::OPTIONS,
            Some(ORIGIN),
            Some("POST"),
            Some("content-type, content-encoding, authorization"),
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "POST"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "authorization, content-encoding, content-type"
        );
        assert_eq!(response.headers()[header::ACCESS_CONTROL_MAX_AGE], "3600");
        assert_eq!(response.headers()[header::VARY], PREFLIGHT_VARY);
    }

    #[tokio::test]
    async fn cors_preflight_header_and_duplicate_edge_cases() {
        let inner = service_fn(|_: Request<()>| async {
            Ok::<_, Infallible>(Response::builder().status(StatusCode::OK).body(()).unwrap())
        });
        let service = CorsLayer(config().build(Method::POST).unwrap()).layer(inner);

        // Omitted, empty, whitespace-only, trailing-comma, and mixed-case ACRH values are allowed.
        for headers in [
            vec![],
            vec![""],
            vec!["   "],
            vec!["content-type, "],
            vec!["Content-Type", "AUTHORIZATION"],
        ] {
            let mut builder = Request::builder()
                .method(Method::OPTIONS)
                .header(header::ORIGIN, ORIGIN)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST");
            for value in headers {
                builder = builder.header(header::ACCESS_CONTROL_REQUEST_HEADERS, value);
            }
            let response = service
                .clone()
                .oneshot(builder.body(()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::VARY], PREFLIGHT_VARY);
        }

        // Duplicate Access-Control-Request-Method headers are rejected.
        let dup_method = Request::builder()
            .method(Method::OPTIONS)
            .header(header::ORIGIN, ORIGIN)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(())
            .unwrap();
        let response = service.clone().oneshot(dup_method).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::VARY], PREFLIGHT_VARY);

        // Duplicate Origin headers are rejected for exact and wildcard policies.
        for allowed_origins in [vec![ORIGIN.into()], vec!["*".into()]] {
            let mut cfg = config();
            cfg.allowed_origins = allowed_origins;
            let svc = CorsLayer(cfg.build(Method::POST).unwrap()).layer(service_fn(
                |_: Request<()>| async {
                    Ok::<_, Infallible>(
                        Response::builder().status(StatusCode::OK).body(()).unwrap(),
                    )
                },
            ));
            let dup_origin = Request::builder()
                .method(Method::POST)
                .header(header::ORIGIN, ORIGIN)
                .header(header::ORIGIN, ORIGIN)
                .body(())
                .unwrap();
            let response = svc.oneshot(dup_origin).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(response.headers()[header::VARY], "Origin");
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
        }
    }

    #[tokio::test]
    async fn cors_propagates_inner_service_errors() {
        let inner =
            service_fn(|_: Request<()>| async { Err::<Response<()>, &'static str>("boom") });
        let service = CorsLayer(config().build(Method::POST).unwrap()).layer(inner);

        let no_origin = Request::builder().method(Method::POST).body(()).unwrap();
        assert_eq!(
            service.clone().oneshot(no_origin).await.unwrap_err(),
            "boom"
        );

        let with_origin = Request::builder()
            .method(Method::POST)
            .header(header::ORIGIN, ORIGIN)
            .body(())
            .unwrap();
        assert_eq!(service.oneshot(with_origin).await.unwrap_err(), "boom");
    }

    #[tokio::test]
    async fn cors_rejects_disallowed_origins_methods_and_headers() {
        for (origin, method, headers) in [
            ("https://other.example.com", "POST", "content-type"),
            (ORIGIN, "DELETE", "content-type"),
            (ORIGIN, "POST", "x-not-allowed"),
        ] {
            let response = request(
                config(),
                Method::OPTIONS,
                Some(origin),
                Some(method),
                Some(headers),
            )
            .await;
            assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
        }
        let response = request(
            config(),
            Method::POST,
            Some("https://other.example.com"),
            None,
            None,
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn cors_preserves_errors_and_server_to_server_requests() {
        let response = request(config(), Method::POST, Some(ORIGIN), None, None).await;
        assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN
        );
        assert_eq!(response.headers()[header::VARY], "Origin");

        for method in [Method::POST, Method::OPTIONS] {
            let response = request(config(), method, None, None, None).await;
            assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
            assert!(!response.headers().contains_key(header::VARY));
        }
    }

    #[tokio::test]
    async fn cors_supports_any_origin_and_empty_allowlist() {
        let mut config = config();
        config.allowed_origins = vec!["*".into()];
        let response = request(config.clone(), Method::POST, Some(ORIGIN), None, None).await;
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
        assert!(!response.headers().contains_key(header::VARY));

        let preflight = request(
            config.clone(),
            Method::OPTIONS,
            Some(ORIGIN),
            Some("POST"),
            Some("content-type"),
        )
        .await;
        assert_eq!(preflight.status(), http::StatusCode::OK);
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "*"
        );

        config.allowed_origins.clear();
        let response = request(config, Method::POST, Some(ORIGIN), None, None).await;
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
    }

    #[test]
    fn cors_rejects_invalid_configuration() {
        for origin in [
            "not an origin",
            "https://app.example.com/path",
            "https://app.example.com/",
            "https://*.example.com",
            "ftp://app.example.com",
            "null",
            "https://app.example.com\r\ninjected: value",
        ] {
            let mut config = config();
            config.allowed_origins = vec![origin.into()];
            assert!(config.build(Method::POST).is_err(), "{origin}");
        }
        let mut config = config();
        config.allowed_origins.push("*".into());
        assert!(config.build(Method::POST).is_err());
        config.allowed_origins = vec![ORIGIN.into()];
        config.allowed_headers = vec!["not a header".into()];
        assert!(config.build(Method::POST).is_err());
    }
}
