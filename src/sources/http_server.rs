use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use bytes::{Bytes, BytesMut};
use chrono::Utc;
use http::StatusCode;
use http_serde;
use tokio_util::codec::Decoder as _;
use vector_lib::{
    codecs::decoding::{DeserializerConfig, FramingConfig},
    compile_vrl,
    config::{DataType, LegacyKey, LogNamespace},
    configurable::configurable_component,
    lookup::{lookup_v2::OptionalValuePath, owned_value_path, path},
    schema::Definition,
};
use vrl::{
    compiler::{
        CompilationResult, CompileConfig, Program, TypeState,
        state::{ExternalEnv, LocalEnv},
    },
    value::{Kind, kind::Collection},
};
use warp::http::HeaderMap;

use crate::{
    codecs::{Decoder, DecodingConfig},
    common::http::{ErrorMessage, server_auth::HttpServerAuthConfig},
    config::{Resource, SourceConfig, SourceContext, SourceOutput},
    event::Event,
    format_vrl_diagnostics,
    http::KeepaliveConfig,
    serde::default_decoding,
    sources::util::{
        HttpSource,
        http::{HttpMethod, add_headers, add_query_parameters},
    },
    tls::{TlsAcceptorReloader, TlsEnableableConfig},
};
const PATH: &str = "path";
const HEADERS: &str = "headers";
const QUERY_PARAMETERS: &str = "query_parameters";
const HOST: &str = "host";

/// Configuration for the `http_server` source.
#[configurable_component(source("http_server", "Host an HTTP endpoint to receive logs."))]
#[derive(Clone, Debug)]
pub struct SimpleHttpConfig {
    /// The socket address to listen for connections on.
    ///
    /// It _must_ include a port.
    #[configurable(metadata(docs::examples = "0.0.0.0:80"))]
    #[configurable(metadata(docs::examples = "localhost:80"))]
    address: SocketAddr,

    /// A list of HTTP headers to include in the log event.
    ///
    /// Accepts the wildcard (`*`) character for headers matching a specified pattern.
    ///
    /// Specifying "*" results in all headers included in the log event.
    ///
    /// These headers are not included in the JSON payload if a field with a conflicting name exists.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "User-Agent"))]
    #[configurable(metadata(docs::examples = "X-My-Custom-Header"))]
    #[configurable(metadata(docs::examples = "X-*"))]
    #[configurable(metadata(docs::examples = "*"))]
    headers: Vec<String>,

    /// A list of URL query parameters to include in the log event.
    ///
    /// Accepts the wildcard (`*`) character for query parameters matching a specified pattern.
    ///
    /// Specifying "*" results in all query parameters included in the log event.
    ///
    /// These override any values included in the body with conflicting names.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "application"))]
    #[configurable(metadata(docs::examples = "source"))]
    #[configurable(metadata(docs::examples = "param*"))]
    #[configurable(metadata(docs::examples = "*"))]
    query_parameters: Vec<String>,

    /// HTTP authentication configuration.
    ///
    /// Use HTTP authentication with HTTPS only. The authentication credentials are passed as an
    /// HTTP header without any additional encryption beyond what is provided by the transport itself.
    ///
    /// When using the `custom` strategy, the VRL program may write `%field = value` to enrich
    /// authenticated events. These metadata fields are injected into the event body (legacy
    /// namespace) or under `http_server.<field>` in event metadata (Vector namespace).
    auth: Option<HttpServerAuthConfig>,

    /// Whether or not to treat the configured `path` as an absolute path.
    ///
    /// If set to `true`, only requests using the exact URL path specified in `path` are accepted. Otherwise,
    /// requests sent to a URL path that starts with the value of `path` are accepted.
    ///
    /// With `strict_path` set to `false` and `path` set to `""`, the configured HTTP source accepts requests from
    /// any URL path.
    #[serde(default = "crate::serde::default_true")]
    strict_path: bool,

    /// The URL path on which log event POST requests are sent.
    #[serde(default = "default_path")]
    #[configurable(metadata(docs::examples = "/event/path"))]
    #[configurable(metadata(docs::examples = "/logs"))]
    path: String,

    /// The event key in which the requested URL path used to send the request is stored.
    #[serde(default = "default_path_key")]
    #[configurable(metadata(docs::examples = "vector_http_path"))]
    path_key: OptionalValuePath,

    /// If set, the name of the log field used to add the remote IP to each event
    #[serde(default = "default_host_key")]
    #[configurable(metadata(docs::examples = "hostname"))]
    host_key: OptionalValuePath,

    /// Specifies the action of the HTTP request.
    #[serde(default = "default_http_method")]
    method: HttpMethod,

    /// Specifies the HTTP response status code that will be returned on successful requests.
    #[configurable(metadata(docs::examples = 202))]
    #[configurable(metadata(docs::numeric_type = "uint"))]
    #[serde(with = "http_serde::status_code")]
    #[serde(default = "default_http_response_code")]
    response_code: StatusCode,

    /// The HTTP status code returned to the client when the `response_source` VRL program calls
    /// `abort`. Use `abort "message"` in your VRL program to suppress event forwarding and return
    /// this status code immediately, bypassing sink acknowledgements entirely.
    ///
    /// The appropriate code depends on the reason for rejection: for example, `400` for invalid
    /// input, `403` for an unauthorized source, or `429` for a rate limit. Defaults to `400`.
    ///
    /// To vary the status code per `abort` call rather than using a single fixed value, pass a
    /// JSON-encoded object as the abort message instead of a plain string:
    /// `abort encode_json({ "status": 403, "body": "forbidden" })`. The object accepts the same
    /// optional fields as the `response_source` return value: `status`, `body`, and `headers`.
    /// When `status` is omitted from the object, this `reject_code` is used as the fallback.
    #[configurable(metadata(docs::examples = 400))]
    #[configurable(metadata(docs::examples = 403))]
    #[configurable(metadata(docs::numeric_type = "uint"))]
    #[serde(with = "http_serde::status_code")]
    #[serde(default = "default_http_reject_code")]
    reject_code: StatusCode,

    /// A [VRL] program to generate the HTTP response sent back to the client.
    ///
    /// The program receives the decoded, enriched events where `.` is an array of event objects.
    /// It must return either:
    /// - A string, used directly as the response body with the configured `response_code`.
    /// - An object with optional fields: `status` (integer), `body` (string), `headers` (object).
    ///
    /// ## Event types
    ///
    /// The program only sees log events. When a decoder that emits metric or trace events is
    /// configured (for example `native`, `native_json`, or `otlp`), those events are still
    /// forwarded to the sink but are not included in `.`. Programs that count or inspect events
    /// (for example `length(.)`) therefore account only for log events.
    ///
    /// ## Aborting and early rejection
    ///
    /// Call `abort` in the program to suppress event forwarding entirely and respond immediately,
    /// bypassing sink acknowledgements. The abort message becomes the response body and
    /// [`reject_code`][Self::reject_code] is used as the status code.
    ///
    /// To control both the status code and body per `abort` call, pass a JSON-encoded object as
    /// the message: `abort encode_json({ "status": 403, "body": "forbidden" })`. The object
    /// accepts the same optional fields as the normal return value: `status`, `body`, and
    /// `headers`. Any field that is omitted falls back to the same default as the normal path
    /// (`status` defaults to `reject_code`, `body` defaults to empty, `headers` to none).
    ///
    /// ## Acknowledgements and sink failures
    ///
    /// When [acknowledgements] are enabled, the response defined by this program is only sent to
    /// the client if the downstream sink successfully delivers the events (`Delivered`). If the
    /// sink reports a failure (`Errored` or `Rejected`), the configured response is discarded and
    /// the client receives a `500 Internal Server Error` or `400 Bad Request` instead.
    ///
    /// Responses returned via `abort` are not subject to this. They are sent immediately before
    /// any events reach the sink, so acknowledgement results can never override them.
    ///
    /// ## Log namespace
    ///
    /// When [`log_namespace`][Self::log_namespace] is set to `vector`, request metadata such as
    /// the request path, headers, query parameters, and source IP are stored in event metadata
    /// rather than in the event fields that the program can access via `.`. Programs that rely
    /// on inspecting this context should use the default `legacy` log namespace, where all
    /// metadata is written directly into the event fields before the program runs.
    ///
    /// The remote IP is only present when [`host_key`][Self::host_key] is set, under that field
    /// name (for example `.hostname` when `host_key = "hostname"`).
    ///
    /// [acknowledgements]: https://vector.dev/docs/about/under-the-hood/architecture/end-to-end-acknowledgements/
    /// [VRL]: https://vector.dev/docs/reference/vrl
    #[configurable(metadata(
        docs::examples = "encode_json({ \"ids\": map_values(.) -> |e| { e.id } })",
        docs::examples = "parsed, err = parse_json(.[0].body)\nif err != null {\n  { \"status\": 400, \"body\": \"invalid JSON\" }\n} else {\n  { \"status\": 202, \"body\": encode_json(parsed), \"headers\": { \"x-request-id\": .[0].request_id } }\n}",
        docs::examples = "row, err = get_enrichment_table_record(\"ip_allowlist\", { \"ip\": .[0].hostname })\nif err != null {\n  abort encode_json({ \"status\": 403, \"body\": \"source address not permitted\" })\n} else {\n  { \"status\": 202, \"body\": encode_json({ \"accepted\": true }) }\n}",
        docs::syntax_override = "remap_program"
    ))]
    #[serde(default)]
    response_source: Option<String>,

    tls: Option<TlsEnableableConfig>,

    framing: Option<FramingConfig>,

    decoding: Option<DeserializerConfig>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,

    #[serde(default)]
    keepalive: KeepaliveConfig,
}

impl SimpleHttpConfig {
    /// Builds the `schema::Definition` for this source using the provided `LogNamespace`.
    fn schema_definition(&self, log_namespace: LogNamespace) -> Definition {
        let mut schema_definition = self
            .decoding
            .as_ref()
            .unwrap_or(&default_decoding())
            .schema_definition(log_namespace)
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                self.path_key.path.clone().map(LegacyKey::InsertIfEmpty),
                &owned_value_path!(PATH),
                Kind::bytes(),
                None,
            )
            // for metadata that is added to the events dynamically from the self.headers
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                None,
                &owned_value_path!(HEADERS),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            )
            // for metadata that is added to the events dynamically from the self.query_parameters
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                None,
                &owned_value_path!(QUERY_PARAMETERS),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            )
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                self.host_key.path.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(HOST),
                Kind::bytes().or_undefined(),
                None,
            )
            .with_standard_vector_source_metadata();

        // For metadata that is added to the events dynamically from config options.
        if log_namespace == LogNamespace::Legacy {
            // Custom auth programs can inject any VRL value, not just bytes; widen the unknown
            // field kind accordingly so schema-aware downstream components don't reject events.
            let unknown_kind = if matches!(self.auth, Some(HttpServerAuthConfig::Custom { .. })) {
                Kind::any()
            } else {
                Kind::bytes()
            };
            schema_definition = schema_definition.unknown_fields(unknown_kind);
        }

        schema_definition
    }

    fn get_decoding_config(&self) -> DecodingConfig {
        let decoding = self.decoding.clone().unwrap_or_else(default_decoding);
        let framing = self
            .framing
            .clone()
            .unwrap_or_else(|| decoding.default_stream_framing());

        DecodingConfig::new(
            framing,
            decoding,
            self.log_namespace.unwrap_or(false).into(),
        )
    }
}

impl Default for SimpleHttpConfig {
    fn default() -> Self {
        Self {
            address: "0.0.0.0:8080".parse().unwrap(),
            headers: Vec::new(),
            query_parameters: Vec::new(),
            tls: None,
            auth: None,
            path: default_path(),
            path_key: default_path_key(),
            host_key: default_host_key(),
            method: default_http_method(),
            response_code: default_http_response_code(),
            reject_code: default_http_reject_code(),
            response_source: None,
            strict_path: true,
            framing: None,
            decoding: Some(default_decoding()),
            log_namespace: None,
            keepalive: KeepaliveConfig::default(),
        }
    }
}

impl_generate_config_from_default!(SimpleHttpConfig);

const fn default_http_method() -> HttpMethod {
    HttpMethod::Post
}

fn default_path() -> String {
    "/".to_string()
}

fn default_path_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(PATH))
}

fn default_host_key() -> OptionalValuePath {
    OptionalValuePath::none()
}

const fn default_http_response_code() -> StatusCode {
    StatusCode::OK
}

const fn default_http_reject_code() -> StatusCode {
    StatusCode::BAD_REQUEST
}

fn compile_response_source(
    source: &str,
    enrichment_tables: &vector_lib::enrichment::TableRegistry,
    metrics_storage: &vector_vrl_metrics::MetricsStorage,
) -> crate::Result<Arc<Program>> {
    let functions = vector_vrl_functions::all();
    // At request time `.` holds the array of decoded log events, so compile against that shape.
    let state = TypeState {
        local: LocalEnv::default(),
        external: ExternalEnv::new_with_kind(
            Kind::array(Collection::any()),
            Kind::object(Collection::any()),
        ),
    };
    let mut config = CompileConfig::default();
    config.set_custom(enrichment_tables.clone());
    config.set_custom(metrics_storage.clone());
    let CompilationResult {
        program, warnings, ..
    } = compile_vrl(source, &functions, &state, config)
        .map_err(|diags| format_vrl_diagnostics(source, diags))?;
    if !warnings.is_empty() {
        let warnings_str = format_vrl_diagnostics(source, warnings);
        warn!(
            message = "VRL response source compilation warning.",
            warnings = %warnings_str
        );
    }

    // The runtime only knows how to turn a string (body) or an object (`status`/`body`/`headers`)
    // into a response; any other return type hits the `unexpected type` branch at request time,
    // returns a 500, and drops the batch. Require the result to be a subset of those supported
    // kinds, not merely to contain one of them, so a mixed union such as `if cond { "ok" } else
    // { 1 }` is rejected rather than dropping the batch on the unsupported branch. A program that
    // always `abort`s has a `never` result, which is a subset of any kind and so is allowed.
    // VRL tracks the kind of an explicit `return` apart from the final expression, so check both.
    let allowed = Kind::bytes().or_object(Collection::any());
    let result = program.final_type_info().result;
    if allowed.is_superset(result.kind()).is_err() || allowed.is_superset(result.returns()).is_err()
    {
        return Err("`response_source` must return a string or object.".into());
    }

    Ok(Arc::new(program))
}

/// Removes duplicates from the list, and logs a `warn!()` for each duplicate removed.
pub fn remove_duplicates(mut list: Vec<String>, list_name: &str) -> Vec<String> {
    list.sort();

    let mut dedup = false;
    for (idx, name) in list.iter().enumerate() {
        if idx < list.len() - 1 && list[idx] == list[idx + 1] {
            warn!(
                "`{list_name}` configuration contains duplicate entry for `{name}`. Removing duplicate."
            );
            dedup = true;
        }
    }

    if dedup {
        list.dedup();
    }
    list
}

/// Convert [`SocketAddr`] into a string, returning only the IP address.
fn socket_addr_to_ip_string(addr: &SocketAddr) -> String {
    addr.ip().to_string()
}

#[derive(Clone)]
pub enum HttpConfigParamKind {
    Glob(glob::Pattern),
    Exact(String),
}

///
/// # Errors
///
/// Returns an error if a wildcard parameter is not a valid glob pattern.
pub fn build_param_matcher(list: &[String]) -> crate::Result<Vec<HttpConfigParamKind>> {
    list.iter()
        .map(|s| {
            if s.contains('*') {
                Ok(HttpConfigParamKind::Glob(glob::Pattern::new(s)?))
            } else {
                Ok(HttpConfigParamKind::Exact(s.clone()))
            }
        })
        .collect::<crate::Result<Vec<HttpConfigParamKind>>>()
}

impl SimpleHttpConfig {
    /// The source's TLS configuration, if any. Exposed so a wrapping source can build a
    /// [`TlsAcceptorReloader`] and watch the certificate files for rotation.
    #[must_use]
    pub const fn tls_config(&self) -> Option<&TlsEnableableConfig> {
        self.tls.as_ref()
    }

    /// Build the source serving a runtime-swappable TLS acceptor when `tls_reloader` is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the decoder, TLS, or authentication cannot be built, or if `tls_reloader`
    /// is set but TLS is disabled.
    pub fn build_with_tls_reloader(
        &self,
        cx: SourceContext,
        tls_reloader: Option<TlsAcceptorReloader>,
    ) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        let decoder = self
            .get_decoding_config()
            .build()?
            .with_log_namespace(log_namespace);

        let response_source = self
            .response_source
            .as_deref()
            .map(|s| compile_response_source(s, &cx.enrichment_tables, &cx.metrics_storage))
            .transpose()?;

        let source = SimpleHttpSource {
            headers: build_param_matcher(&remove_duplicates(self.headers.clone(), "headers"))?,
            query_parameters: build_param_matcher(&remove_duplicates(
                self.query_parameters.clone(),
                "query_parameters",
            ))?,
            path_key: self.path_key.clone(),
            host_key: self.host_key.clone(),
            decoder,
            log_namespace,
            response_source,
            reject_code: self.reject_code,
        };
        source.run(
            self.address,
            self.path.as_str(),
            self.method,
            self.response_code,
            self.strict_path,
            self.tls.as_ref(),
            tls_reloader,
            self.auth.as_ref(),
            cx,
            self.keepalive.clone(),
        )
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "http_server")]
impl SourceConfig for SimpleHttpConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        self.build_with_tls_reloader(cx, None)
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        // There is a global and per-source `log_namespace` config.
        // The source config overrides the global setting and is merged here.
        let log_namespace = global_log_namespace.merge(self.log_namespace);

        let schema_definition = self.schema_definition(log_namespace);

        vec![SourceOutput::new_maybe_logs(
            self.decoding
                .as_ref()
                .map_or(DataType::Log, DeserializerConfig::output_type),
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        vec![Resource::tcp(self.address)]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

#[derive(Clone)]
struct SimpleHttpSource {
    headers: Vec<HttpConfigParamKind>,
    query_parameters: Vec<HttpConfigParamKind>,
    path_key: OptionalValuePath,
    host_key: OptionalValuePath,
    decoder: Decoder,
    log_namespace: LogNamespace,
    response_source: Option<Arc<Program>>,
    reject_code: StatusCode,
}

impl HttpSource for SimpleHttpSource {
    fn response_source(&self) -> Option<Arc<Program>> {
        self.response_source.clone()
    }

    fn reject_code(&self) -> StatusCode {
        self.reject_code
    }

    fn log_namespace(&self) -> LogNamespace {
        self.log_namespace
    }

    fn name() -> &'static str {
        SimpleHttpConfig::NAME
    }

    /// Enriches the log events with metadata for the `request_path` and for each of the headers.
    /// Non-log events are skipped.
    fn enrich_events(
        &self,
        events: &mut [Event],
        request_path: &str,
        headers: &HeaderMap,
        query_parameters: &HashMap<String, String>,
        source_ip: Option<&SocketAddr>,
    ) {
        let now = Utc::now();
        for event in events.iter_mut() {
            if let Event::Log(log) = event {
                // add request_path to each event
                self.log_namespace.insert_source_metadata(
                    SimpleHttpConfig::NAME,
                    log,
                    self.path_key.path.as_ref().map(LegacyKey::InsertIfEmpty),
                    path!(PATH),
                    request_path.to_owned(),
                );

                self.log_namespace.insert_standard_vector_source_metadata(
                    log,
                    SimpleHttpConfig::NAME,
                    now,
                );

                if let Some(addr) = source_ip {
                    self.log_namespace.insert_source_metadata(
                        SimpleHttpConfig::NAME,
                        log,
                        self.host_key.path.as_ref().map(LegacyKey::Overwrite),
                        path!(HOST),
                        socket_addr_to_ip_string(addr),
                    );
                }
            }
        }

        add_headers(
            events,
            &self.headers,
            headers,
            self.log_namespace,
            SimpleHttpConfig::NAME,
        );

        add_query_parameters(
            events,
            &self.query_parameters,
            query_parameters,
            self.log_namespace,
            SimpleHttpConfig::NAME,
        );
    }

    fn build_events(
        &self,
        body: Bytes,
        _header_map: &HeaderMap,
        _query_parameters: &HashMap<String, String>,
        _request_path: &str,
    ) -> Result<Vec<Event>, ErrorMessage> {
        let mut decoder = self.decoder.clone();
        let mut events = Vec::new();
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&body);

        loop {
            match decoder.decode_eof(&mut bytes) {
                Ok(Some((next, _))) => {
                    events.extend(next);
                }
                Ok(None) => break,
                Err(error) => {
                    // Error is logged / emitted by `vector_lib::codecs::Decoder`, no further
                    // handling is needed here
                    return Err(ErrorMessage::new(
                        StatusCode::BAD_REQUEST,
                        format!("Failed decoding body: {error}"),
                    ));
                }
            }
        }

        Ok(events)
    }

    fn enable_source_ip(&self) -> bool {
        self.host_key.path.is_some()
    }
}

#[cfg(test)]
mod tests {
    use crate::http::KeepaliveConfig;
    use std::{io::Write, net::SocketAddr, str::FromStr};

    use flate2::{
        Compression,
        write::{GzEncoder, ZlibEncoder},
    };
    use futures::Stream;
    use headers::{Authorization, authorization::Credentials};
    use http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION};
    use similar_asserts::assert_eq;
    use vector_lib::{
        codecs::{
            BytesDecoderConfig, JsonDeserializerConfig,
            decoding::{DeserializerConfig, FramingConfig},
        },
        config::LogNamespace,
        event::LogEvent,
        lookup::{
            OwnedTargetPath, PathPrefix, event_path, lookup_v2::OptionalValuePath,
            owned_value_path, path,
        },
        schema::Definition,
        tls::{MaybeTlsSettings, TlsEnableableConfig, TlsError},
    };
    use vrl::{
        path::ValuePath as _,
        value::{Kind, ObjectMap, kind::Collection},
    };

    use super::{SimpleHttpConfig, remove_duplicates};
    use crate::{
        SourceSender,
        common::http::server_auth::HttpServerAuthConfig,
        components::validation::prelude::*,
        config::{SourceConfig, SourceContext, log_schema},
        event::{Event, EventStatus, Value},
        sources::http_server::HttpMethod,
        test_util::{
            addr::next_addr,
            collect_ready,
            components::{self, HTTP_PUSH_SOURCE_TAGS, assert_source_compliance},
            spawn_collect_n, wait_for_tcp,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SimpleHttpConfig>();
    }

    #[allow(clippy::too_many_arguments)]
    async fn source<'a>(
        headers: Vec<String>,
        query_parameters: Vec<String>,
        path_key: &'a str,
        host_key: &'a str,
        path: &'a str,
        method: &'a str,
        response_code: StatusCode,
        auth: Option<HttpServerAuthConfig>,
        strict_path: bool,
        status: EventStatus,
        acknowledgements: bool,
        framing: Option<FramingConfig>,
        decoding: Option<DeserializerConfig>,
    ) -> (impl Stream<Item = Event> + 'a, SocketAddr) {
        let (sender, recv) = SourceSender::new_test_finalize(status);
        let (_guard, address) = next_addr();
        let path = path.to_owned();
        let host_key = OptionalValuePath::from(owned_value_path!(host_key));
        let path_key = OptionalValuePath::from(owned_value_path!(path_key));
        let mut context = SourceContext::new_test(sender, None);
        context.acknowledgements = acknowledgements;
        let method = match Method::from_str(method).unwrap() {
            Method::GET => HttpMethod::Get,
            _ => HttpMethod::Post,
        };

        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                headers,
                query_parameters,
                response_code,
                reject_code: StatusCode::TOO_MANY_REQUESTS,
                response_source: None,
                tls: None,
                auth,
                strict_path,
                path_key,
                host_key,
                path,
                method,
                framing,
                decoding,
                log_namespace: None,
                keepalive: KeepaliveConfig::default(),
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address)
    }

    async fn send(address: SocketAddr, body: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_headers(address: SocketAddr, body: &str, headers: HeaderMap) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .headers(headers)
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_query(address: SocketAddr, body: &str, query: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}?{query}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_path(address: SocketAddr, body: &str, path: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_request(address: SocketAddr, method: &str, body: &str, path: &str) -> u16 {
        let method = Method::from_bytes(method.to_owned().as_bytes()).unwrap();
        reqwest::Client::new()
            .request(method, format!("http://{address}{path}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// Spawn an `http_server` source with a `response_source` and return the bound address.
    async fn source_with_program(
        response_source: &str,
        decoding: Option<DeserializerConfig>,
    ) -> (impl Stream<Item = Event>, SocketAddr) {
        let (sender, recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let context = SourceContext::new_test(sender, None);
        let program = response_source.to_owned();
        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                response_source: Some(program),
                decoding,
                ..SimpleHttpConfig::default()
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address)
    }

    /// Spawn an `http_server` source with a `response_source` and a custom `reject_code`.
    async fn source_with_program_and_reject_code(
        response_source: &str,
        reject_code: StatusCode,
    ) -> (impl Stream<Item = Event>, SocketAddr) {
        let (sender, recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let context = SourceContext::new_test(sender, None);
        let program = response_source.to_owned();
        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                response_source: Some(program),
                reject_code,
                ..SimpleHttpConfig::default()
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address)
    }

    /// POST `body` and return the full reqwest Response (status + headers + body text).
    async fn post_raw(address: SocketAddr, body: &str) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn response_source_string_return() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source_with_program(r#" "request received" "#, None).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "hello\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    assert_eq!(resp.text().await.unwrap(), "request received");
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn response_source_object_custom_status_and_body() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = r#"
                {
                    "status": 202,
                    "body": encode_json({ "count": length(.) })
                }
            "#;
            let (rx, addr) =
                source_with_program(program, Some(JsonDeserializerConfig::default().into())).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "{\"id\":1}\n{\"id\":2}\n").await;
                    assert_eq!(resp.status().as_u16(), 202);
                    let body: serde_json::Value =
                        serde_json::from_str(&resp.text().await.unwrap()).unwrap();
                    assert_eq!(body["count"], 2);
                },
                rx,
                2,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn response_source_custom_response_headers() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = r#"
                {
                    "body": encode_json({ "id": .[0].id }),
                    "headers": { "X-Event-Id": to_string!(.[0].id) }
                }
            "#;
            let (rx, addr) =
                source_with_program(program, Some(JsonDeserializerConfig::default().into())).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "{\"id\": 42}\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    assert_eq!(resp.headers()["x-event-id"], "42");
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    /// An invalid header name (spaces are not allowed) is skipped rather than failing the whole
    /// response, so the valid header and body are returned and the events are still forwarded.
    #[tokio::test]
    async fn response_source_invalid_header_name_skipped_and_events_forwarded() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = r#"
                {
                    "body": "ok",
                    "headers": { "Bad Header Name": "v", "X-Good": "yes" }
                }
            "#;
            let (rx, addr) = source_with_program(program, None).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "hello\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    assert!(resp.headers().get("bad header name").is_none());
                    assert_eq!(resp.headers()["x-good"], "yes");
                    assert_eq!(resp.text().await.unwrap(), "ok");
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    /// An invalid header value (CR/LF is not allowed) is skipped rather than failing the whole
    /// response, so the body is still returned and the events are still forwarded.
    #[tokio::test]
    async fn response_source_invalid_header_value_skipped_and_events_forwarded() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = r#"
                {
                    "body": "ok",
                    "headers": { "X-Test": "line1\nline2" }
                }
            "#;
            let (rx, addr) = source_with_program(program, None).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "hello\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    assert!(resp.headers().get("x-test").is_none());
                    assert_eq!(resp.text().await.unwrap(), "ok");
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn response_source_invalid_vrl_fails_at_build() {
        let result = SimpleHttpConfig {
            address: "0.0.0.0:0".parse().unwrap(),
            response_source: Some("this is not valid vrl !!!".to_owned()),
            ..SimpleHttpConfig::default()
        }
        .build(SourceContext::new_test(
            SourceSender::new_test_finalize(EventStatus::Delivered).0,
            None,
        ))
        .await;

        assert!(result.is_err(), "invalid VRL should fail at build time");
    }

    /// A program that compiles but returns a type the runtime cannot turn into a response (here an
    /// integer) is rejected at build time rather than producing a 500 and dropping events.
    #[tokio::test]
    async fn response_source_non_string_object_return_fails_at_build() {
        let result = SimpleHttpConfig {
            address: "0.0.0.0:0".parse().unwrap(),
            response_source: Some("1".to_owned()),
            ..SimpleHttpConfig::default()
        }
        .build(SourceContext::new_test(
            SourceSender::new_test_finalize(EventStatus::Delivered).0,
            None,
        ))
        .await;

        assert!(
            result.is_err(),
            "a non-string/object return type should fail at build time"
        );
    }

    /// A program whose result is a union of a supported and an unsupported kind (here string or
    /// integer) is rejected at build time. The integer branch would otherwise reach the runtime
    /// `unexpected type` path, return a 500, and drop the batch.
    #[tokio::test]
    async fn response_source_mixed_return_kinds_fails_at_build() {
        let result = SimpleHttpConfig {
            address: "0.0.0.0:0".parse().unwrap(),
            response_source: Some(r#"if exists(.[0].ok) { "ok" } else { 1 }"#.to_owned()),
            ..SimpleHttpConfig::default()
        }
        .build(SourceContext::new_test(
            SourceSender::new_test_finalize(EventStatus::Delivered).0,
            None,
        ))
        .await;

        assert!(
            result.is_err(),
            "a union with an unsupported return kind should fail at build time"
        );
    }

    /// An explicit `return` of an unsupported kind fails at build time, as the final expression
    /// does. Otherwise the request gets a 500 and the batch drops.
    #[tokio::test]
    async fn response_source_unsupported_explicit_return_fails_at_build() {
        let result = SimpleHttpConfig {
            address: "0.0.0.0:0".parse().unwrap(),
            response_source: Some("if exists(.[0].ok) { return 1 }\n\"ok\"".to_owned()),
            ..SimpleHttpConfig::default()
        }
        .build(SourceContext::new_test(
            SourceSender::new_test_finalize(EventStatus::Delivered).0,
            None,
        ))
        .await;

        assert!(
            result.is_err(),
            "an explicit return of an unsupported kind should fail at build time"
        );
    }

    /// The program compiles against `.` as the array of events, so functions that only accept an
    /// array work.
    #[tokio::test]
    async fn response_source_compiles_against_the_event_array() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = "encode_json(slice!(., 0, 1))";
            let (rx, addr) =
                source_with_program(program, Some(JsonDeserializerConfig::default().into())).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "{\"id\":1}\n{\"id\":2}\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    let body: serde_json::Value =
                        serde_json::from_str(&resp.text().await.unwrap()).unwrap();
                    assert_eq!(body.as_array().map(Vec::len), Some(1));
                },
                rx,
                2,
            )
            .await;
        })
        .await;
    }

    /// Hyper sets the framing headers from the body, so the program cannot override them.
    #[tokio::test]
    async fn response_source_framing_headers_are_skipped() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let program = r#"
                {
                    "body": "ok",
                    "headers": { "content-length": "100", "x-test": "kept" }
                }
            "#;
            let (rx, addr) = source_with_program(program, None).await;

            spawn_collect_n(
                async move {
                    let resp = post_raw(addr, "hello\n").await;
                    assert_eq!(resp.status().as_u16(), 200);
                    assert_eq!(resp.headers()["content-length"], "2");
                    assert_eq!(resp.headers()["x-test"], "kept");
                    assert_eq!(resp.text().await.unwrap(), "ok");
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    /// Events that the program drops count in `component_discarded_events_total`. An `abort` is
    /// an intentional drop and a failed program is an unintentional drop.
    #[tokio::test]
    async fn response_source_dropped_events_are_counted() {
        use tracing::Instrument;

        crate::test_util::trace_init();

        for (component_id, program, intentional) in [
            ("response_source_abort", r#"abort "rejected""#, "true"),
            (
                "response_source_failure",
                "to_string(to_int!(.[0].message))",
                "false",
            ),
        ] {
            let (_guard, address) = next_addr();
            let context = SourceContext::new_test(
                SourceSender::new_test_finalize(EventStatus::Delivered).0,
                None,
            );
            let config = SimpleHttpConfig {
                address,
                response_source: Some(program.to_owned()),
                ..SimpleHttpConfig::default()
            };
            // The span tags the metrics of this source, because other tests also count drops.
            let span = tracing::info_span!("source", component_id);
            tokio::spawn(
                async move { config.build(context).await.unwrap().await.unwrap() }.instrument(span),
            );
            wait_for_tcp(address).await;

            let resp = post_raw(address, "abc\ndef\n").await;
            assert!(
                !resp.status().is_success(),
                "{component_id} must not succeed"
            );

            let dropped: f64 = crate::metrics::Controller::get()
                .unwrap()
                .capture_metrics()
                .iter()
                .filter(|metric| {
                    metric.name() == "component_discarded_events_total"
                        && metric.tag_value("component_id").as_deref() == Some(component_id)
                        && metric.tag_value("intentional").as_deref() == Some(intentional)
                })
                .map(|metric| match metric.value() {
                    crate::event::MetricValue::Counter { value } => *value,
                    value => panic!("expected a counter, got {value:?}"),
                })
                .sum();
            assert_eq!(dropped, 2.0, "{component_id} must count both events");
        }
    }

    /// The program runs in the global timezone, not in the timezone of the host.
    #[tokio::test]
    async fn response_source_uses_the_global_timezone() {
        let (sender, rx) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let (_guard, address) = next_addr();
        let mut context = SourceContext::new_test(sender, None);
        context.globals.timezone = Some(vector_lib::TimeZone::Named(chrono_tz::Asia::Tokyo));
        let program = r#"
            to_string(to_unix_timestamp(parse_timestamp!("2024-01-01 00:00:00", "%Y-%m-%d %H:%M:%S")))
        "#;
        let config = SimpleHttpConfig {
            address,
            response_source: Some(program.to_owned()),
            ..SimpleHttpConfig::default()
        };
        tokio::spawn(async move { config.build(context).await.unwrap().await.unwrap() });
        wait_for_tcp(address).await;

        spawn_collect_n(
            async move {
                let resp = post_raw(address, "hello\n").await;
                assert_eq!(resp.status().as_u16(), 200);
                // Midnight in Tokyo is 15:00 UTC on the day before.
                assert_eq!(resp.text().await.unwrap(), "1704034800");
            },
            rx,
            1,
        )
        .await;
    }

    /// A program that unconditionally `abort`s has a `never` return type and must still build,
    /// so the return-type check does not reject valid reject-only programs.
    #[tokio::test]
    async fn response_source_abort_only_program_builds() {
        let result = SimpleHttpConfig {
            address: "0.0.0.0:0".parse().unwrap(),
            response_source: Some(r#"abort "rejected""#.to_owned()),
            ..SimpleHttpConfig::default()
        }
        .build(SourceContext::new_test(
            SourceSender::new_test_finalize(EventStatus::Delivered).0,
            None,
        ))
        .await;

        assert!(result.is_ok(), "an abort-only program should build");
    }

    /// Spawn an `http_server` source with a `response_source`, a specific `EventStatus` finalizer,
    /// and acknowledgements enabled. This lets us simulate sink failure while also having a custom
    /// VRL response configured.
    async fn source_with_program_and_status(
        response_source: &str,
        status: EventStatus,
    ) -> (impl Stream<Item = Event>, SocketAddr) {
        let (sender, recv) = SourceSender::new_test_finalize(status);
        let (_guard, address) = next_addr();
        let mut context = SourceContext::new_test(sender, None);
        context.acknowledgements = true;
        let program = response_source.to_owned();
        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                response_source: Some(program),
                ..SimpleHttpConfig::default()
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address)
    }

    /// When `response_source` calls `abort` with a plain string message, events are dropped
    /// immediately, the client receives `reject_code` as the status, and the message as the body.
    #[tokio::test]
    async fn response_source_abort_suppresses_events_and_returns_reject_code() {
        // Program that always aborts with a plain string message.
        let program = r#"abort "request rejected""#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::BAD_REQUEST).await;

        let resp = post_raw(addr, "hello\n").await;

        // Client receives reject_code (400) with the abort message as the body.
        assert_eq!(resp.status().as_u16(), 400);
        assert_eq!(resp.text().await.unwrap(), "request rejected");

        // No events should have been forwarded to the sink.
        // Give a brief window for any (erroneous) event to arrive, then assert the stream is empty.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(
            events.is_empty(),
            "abort should suppress event forwarding, but {n} event(s) reached the sink",
            n = events.len()
        );
    }

    /// When `response_source` calls `abort` with a JSON-encoded object containing both `status`
    /// and `body`, the client receives that exact status and body, not `reject_code`.
    #[tokio::test]
    async fn response_source_abort_json_object_overrides_status_and_body() {
        let program = r#"abort encode_json({ "status": 403, "body": "forbidden" })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::BAD_REQUEST).await;

        let resp = post_raw(addr, "hello\n").await;

        // Client receives the status and body from the JSON object, not reject_code.
        assert_eq!(resp.status().as_u16(), 403);
        assert_eq!(resp.text().await.unwrap(), "forbidden");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When the JSON object in `abort` omits `status`, `reject_code` is used as the fallback.
    #[tokio::test]
    async fn response_source_abort_json_object_status_falls_back_to_reject_code() {
        let program = r#"abort encode_json({ "body": "rejected" })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::UNPROCESSABLE_ENTITY).await;

        let resp = post_raw(addr, "hello\n").await;

        // No status in the object, so reject_code (422) is used.
        assert_eq!(resp.status().as_u16(), 422);
        assert_eq!(resp.text().await.unwrap(), "rejected");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When `abort` is called with a JSON object containing `headers`, those headers are present
    /// in the response.
    #[tokio::test]
    async fn response_source_abort_json_object_includes_headers() {
        let program = r#"abort encode_json({ "status": 429, "body": "rate limited", "headers": { "Retry-After": "60" } })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::BAD_REQUEST).await;

        let resp = post_raw(addr, "hello\n").await;

        assert_eq!(resp.status().as_u16(), 429);
        assert_eq!(resp.headers()["retry-after"], "60");
        assert_eq!(resp.text().await.unwrap(), "rate limited");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When `abort` is called with a JSON object whose `status` value is out of the valid u16
    /// range, the cast must not wrap, so `reject_code` is used as the fallback instead.
    #[tokio::test]
    async fn response_source_abort_json_out_of_range_status_falls_back_to_reject_code() {
        // 65736 wraps to 200 with `as u16`. With `u16::try_from` it is rejected and
        // `reject_code` (422) must be used instead.
        let program = r#"abort encode_json({ "status": 65736, "body": "wrapped" })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::UNPROCESSABLE_ENTITY).await;

        let resp = post_raw(addr, "hello\n").await;

        assert_eq!(
            resp.status().as_u16(),
            422,
            "out-of-range status must not wrap via as u16, reject_code should be used"
        );
        assert_eq!(resp.text().await.unwrap(), "wrapped");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When `abort` is called with a JSON object that contains no recognised control keys
    /// (`status`, `body`, `headers`), the entire message string is used as the response body
    /// rather than silently dropping its content.
    #[tokio::test]
    async fn response_source_abort_json_without_control_keys_used_as_plain_body() {
        // This object has no control keys, so it should be treated as a plain string body,
        // not as a (empty) control object that discards the content.
        let program = r#"abort encode_json({ "error": "bad request" })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::BAD_REQUEST).await;

        let resp = post_raw(addr, "hello\n").await;

        assert_eq!(resp.status().as_u16(), 400);
        // The full JSON string must be the body, content must not be silently dropped.
        assert_eq!(resp.text().await.unwrap(), r#"{"error":"bad request"}"#);

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When `abort` is called with a JSON object that has a control *key* but a value of the wrong
    /// type (here `status` is a string, not an integer), it is not a control payload. The entire
    /// message string must be used as the response body rather than silently dropping its content.
    #[tokio::test]
    async fn response_source_abort_json_with_non_control_value_used_as_plain_body() {
        // `status` is a string, so no control field is consumable; the JSON is a plain error body.
        let program = r#"abort encode_json({ "status": "error", "message": "bad" })"#;

        let (rx, addr) =
            source_with_program_and_reject_code(program, StatusCode::BAD_REQUEST).await;

        let resp = post_raw(addr, "hello\n").await;

        assert_eq!(resp.status().as_u16(), 400);
        // The full JSON string must be the body, content must not be silently dropped.
        assert_eq!(
            resp.text().await.unwrap(),
            r#"{"message":"bad","status":"error"}"#
        );

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(rx);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When `response_source` calls `abort` and acknowledgements are enabled, the response is
    /// returned immediately without ever touching the sink, so ack results cannot override it.
    #[tokio::test]
    async fn response_source_abort_not_overridden_by_ack_failure() {
        // Program that always aborts.
        let program = r#"abort "request rejected""#;

        // Use EventStatus::Errored + acknowledgements to prove that even a failing sink
        // cannot override the abort response, because we never reach handle_batch_status.
        let (sender, recv) = SourceSender::new_test_finalize(EventStatus::Errored);
        let (_guard, address) = next_addr();
        let mut context = SourceContext::new_test(sender, None);
        context.acknowledgements = true;
        let prog = program.to_owned();
        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                response_source: Some(prog),
                reject_code: StatusCode::BAD_REQUEST,
                ..SimpleHttpConfig::default()
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;

        let resp = post_raw(address, "hello\n").await;

        // Must be 400 from the abort, not 500 from the ack failure path.
        assert_eq!(
            resp.status().as_u16(),
            400,
            "abort response must not be overridden by ack failure"
        );
        assert_eq!(resp.text().await.unwrap(), "request rejected");

        // No events were forwarded, so the stream should be empty.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events = collect_ready(recv);
        assert!(events.is_empty(), "abort must not forward events to sink");
    }

    /// When a `response_source` is configured to return `{ "status": 200, "body": "ok" }` but the
    /// sink reports `Errored`, the acknowledgement path overrides the custom VRL response and the
    /// client receives a `500 Internal Server Error` instead.
    ///
    /// This test documents the current behaviour: a user-configured successful response is
    /// silently discarded whenever the downstream sink fails and acknowledgements are enabled.
    ///
    /// The `BatchNotifier` attached to each event only resolves (and thus unblocks
    /// `handle_batch_status`) once every cloned notifier is dropped, which happens when
    /// `new_test_finalize` finalizes the event on the consumer side. That means the HTTP response
    /// cannot complete until the event is actually pulled off the stream, so we must drive the
    /// stream concurrently with the HTTP request using `spawn_collect_n`.
    #[tokio::test]
    async fn response_source_overridden_by_ack_failure_on_sink_error() {
        // VRL program that unconditionally asks for a 200 OK with body "ok".
        let program = r#"{ "status": 200, "body": "ok" }"#;

        let (rx, addr) = source_with_program_and_status(program, EventStatus::Errored).await;

        // Drive the stream concurrently: the HTTP request is the "sender" future and we collect
        // exactly 1 event from the stream. The stream consumer finalizing the event fires the
        // BatchNotifier (with EventStatus::Errored), which unblocks handle_batch_status and lets
        // the HTTP response complete.
        //
        // The configured response_source returns { "status": 200, "body": "ok" }, but because
        // acknowledgements are enabled and the sink reports Errored, handle_batch_status discards
        // the VRL-built response entirely and returns a 500 rejection instead.
        spawn_collect_n(
            async move {
                let status = post_raw(addr, "hello\n").await.status().as_u16();
                assert_eq!(
                    status, 500,
                    "sink error with acks enabled overrides the configured response_source (bug: \
                     expected 200 from response_source but got 500 from ack failure path)"
                );
            },
            rx,
            1,
        )
        .await;
    }

    async fn send_bytes(address: SocketAddr, body: Vec<u8>, headers: HeaderMap) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .headers(headers)
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn spawn_ok_collect_n(
        send: impl std::future::Future<Output = u16> + Send + 'static,
        rx: impl Stream<Item = Event> + Unpin,
        n: usize,
    ) -> Vec<Event> {
        spawn_collect_n(async move { assert_eq!(200, send.await) }, rx, n).await
    }

    #[tokio::test]
    async fn http_multiline_text() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let body = "test body\ntest body 2";

            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 2).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
            assert_eq!(log["http_path"], "/".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body 2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_multiline_text2() {
        //same as above test but with a newline at the end
        let body = "test body\ntest body 2\n";

        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 2).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body 2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_bytes_codec_preserves_newlines() {
        let body = "foo\nbar";

        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                Some(BytesDecoderConfig::new().into()),
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 1).await
        })
        .await;

        assert_eq!(events.len(), 1);

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "foo\nbar".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_json_parsing() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(400, send(addr, "{").await); //malformed
                    assert_eq!(400, send(addr, r#"{"key"}"#).await); //key without value

                    assert_eq!(200, send(addr, "{}").await); //can be one object or array of objects
                    assert_eq!(200, send(addr, "[{},{},{}]").await);
                },
                rx,
                2,
            )
            .await
        })
        .await;

        assert!(events.remove(1).as_log().get_timestamp().is_some());
        assert!(events.remove(0).as_log().get_timestamp().is_some());
    }

    #[tokio::test]
    async fn http_json_values() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, r#"[{"key":"value"}]"#).await);
                    assert_eq!(200, send(addr, r#"{"key2":"value2"}"#).await);
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key"], "value".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_json_dotted_keys() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, r#"[{"dotted.key":"value"}]"#).await);
                    assert_eq!(
                        200,
                        send(addr, r#"{"nested":{"dotted.key2":"value2"}}"#).await
                    );
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(
                log.get(event_path!("dotted.key")).unwrap(),
                &Value::from("value")
            );
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            let mut map = ObjectMap::new();
            map.insert("dotted.key2".into(), Value::from("value2"));
            assert_eq!(log["nested"], map.into());
        }
    }

    #[tokio::test]
    async fn http_ndjson() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        200,
                        send(addr, r#"[{"key1":"value1"},{"key2":"value2"}]"#).await
                    );

                    assert_eq!(
                        200,
                        send(addr, "{\"key1\":\"value1\"}\n\n{\"key2\":\"value2\"}").await
                    );
                },
                rx,
                4,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
    }

    fn assert_event_metadata(log: &LogEvent) {
        assert!(log.get_timestamp().is_some());

        let source_type_key_value = log
            .get((PathPrefix::Event, log_schema().source_type_key().unwrap()))
            .unwrap()
            .to_str_lossy()
            .unwrap();
        assert_eq!(source_type_key_value, SimpleHttpConfig::NAME);
        assert_eq!(log["http_path"], "/".into());
    }

    #[tokio::test]
    async fn http_headers() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let mut headers = HeaderMap::new();
            headers.insert("User-Agent", "test_client".parse().unwrap());
            headers.insert("Upgrade-Insecure-Requests", "false".parse().unwrap());
            headers.insert("X-Test-Header", "true".parse().unwrap());

            let (rx, addr) = source(
                vec![
                    "User-Agent".to_string(),
                    "Upgrade-Insecure-Requests".to_string(),
                    "X-*".to_string(),
                    "AbsentHeader".to_string(),
                ],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_headers(addr, "{\"key1\":\"value1\"}", headers),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["\"User-Agent\""], "test_client".into());
            assert_eq!(log["\"Upgrade-Insecure-Requests\""], "false".into());
            assert_eq!(log["\"x-test-header\""], "true".into());
            assert_eq!(log["AbsentHeader"], Value::Null);
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_headers_wildcard() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let mut headers = HeaderMap::new();
            headers.insert("User-Agent", "test_client".parse().unwrap());
            headers.insert("X-Case-Sensitive-Value", "CaseSensitive".parse().unwrap());
            // Header that conflicts with an existing field.
            headers.insert("key1", "value_from_header".parse().unwrap());

            let (rx, addr) = source(
                vec!["*".to_string()],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_headers(addr, "{\"key1\":\"value1\"}", headers),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["\"user-agent\""], "test_client".into());
            assert_eq!(log["\"x-case-sensitive-value\""], "CaseSensitive".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_query() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![
                    "source".to_string(),
                    "region".to_string(),
                    "absent".to_string(),
                ],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_query(addr, "{\"key1\":\"value1\"}", "source=staging&region=gb"),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["source"], "staging".into());
            assert_eq!(log["region"], "gb".into());
            assert_eq!(log["absent"], Value::Null);
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_query_wildcard() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec!["*".to_string()],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_query(
                    addr,
                    "{\"key1\":\"value1\",\"key2\":\"value2\"}",
                    "source=staging&region=gb&key1=value_from_query",
                ),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value_from_query".into());
            assert_eq!(log["key2"], "value2".into());
            assert_eq!(log["source"], "staging".into());
            assert_eq!(log["region"], "gb".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_gzip_deflate() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let body = "test body";

            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(body.as_bytes()).unwrap();
            let body = encoder.finish().unwrap();

            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(body.as_slice()).unwrap();
            let body = encoder.finish().unwrap();

            let mut headers = HeaderMap::new();
            headers.insert("Content-Encoding", "gzip, deflate".parse().unwrap());

            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send_bytes(addr, body, headers), rx, 1).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_rejects_gzip_bomb_with_413() {
        // A modestly-sized gzipped blob of zeros that would expand past the default
        // 100 MiB cap if decompression were unbounded.
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let chunk = [0u8; 8 * 1024];
        for _ in 0..(200 * 1024 * 1024 / chunk.len()) {
            encoder.write_all(&chunk).unwrap();
        }
        let body = encoder.finish().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Content-Encoding", "gzip".parse().unwrap());

        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(413, send_bytes(addr, body, headers).await);
    }

    #[tokio::test]
    async fn http_path() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "vector_http_path",
                "vector_remote_ip",
                "/event/path",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path"),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["vector_http_path"], "/event/path".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
    }

    #[tokio::test]
    async fn http_path_no_restriction() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "vector_http_path",
                "vector_remote_ip",
                "/event",
                "POST",
                StatusCode::OK,
                None,
                false,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        200,
                        send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path1").await
                    );
                    assert_eq!(
                        200,
                        send_with_path(addr, "{\"key2\":\"value2\"}", "/event/path2").await
                    );
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["vector_http_path"], "/event/path1".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_eq!(log["vector_http_path"], "/event/path2".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
    }

    #[tokio::test]
    async fn http_wrong_path() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "vector_http_path",
            "vector_remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            Some(JsonDeserializerConfig::default().into()),
        )
        .await;

        assert_eq!(
            404,
            send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path").await
        );
    }

    #[tokio::test]
    async fn http_status_code() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::ACCEPTED,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        StatusCode::ACCEPTED,
                        send(addr, "{\"key1\":\"value1\"}").await
                    );
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn http_delivery_failure() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Rejected,
                true,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(400, send(addr, "test body\n").await);
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn ignores_disabled_acknowledgements() {
        let events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Rejected,
                false,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, "test body\n").await);
                },
                rx,
                1,
            )
            .await
        })
        .await;

        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn http_get_method() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(200, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_auth_is_missing() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(401, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_auth_is_wrong() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::basic("wrong", "test").0.encode(),
        );
        assert_eq!(401, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn http_get_with_correct_auth() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::basic("test", "test").0.encode(),
        );
        assert_eq!(200, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn returns_401_when_required_bearer_auth_is_missing() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(401, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_bearer_auth_is_wrong() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::bearer("wrong-token").unwrap().0.encode(),
        );
        assert_eq!(401, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn http_post_with_correct_bearer_auth() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::bearer("my-token").unwrap().0.encode(),
        );
        assert_eq!(200, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn tls_reloader_requires_tls() {
        let reloader =
            MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true)
                .unwrap()
                .reloadable_acceptor()
                .unwrap();
        assert!(reloader.is_some());

        let (sender, _recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let result = SimpleHttpConfig::default()
            .build_with_tls_reloader(SourceContext::new_test(sender, None), reloader);
        let error = result.err().expect("must not silently serve plaintext");
        assert!(
            matches!(error.downcast_ref(), Some(TlsError::ReloaderWithoutTls)),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = SimpleHttpConfig {
            log_namespace: Some(true),
            ..Default::default()
        };

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_meaning(OwnedTargetPath::event_root(), "message")
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "path"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "headers"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "query_parameters"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "host"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = SimpleHttpConfig::default();

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(
            &owned_value_path!("message"),
            Kind::bytes(),
            Some("message"),
        )
        .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
        .with_event_field(&owned_value_path!("timestamp"), Kind::timestamp(), None)
        .with_event_field(&owned_value_path!("path"), Kind::bytes(), None)
        .with_event_field(
            &owned_value_path!("host"),
            Kind::bytes().or_undefined(),
            None,
        )
        .unknown_fields(Kind::bytes());

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn validate_remove_duplicates() {
        let mut list = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];

        // no duplicates should be identical
        {
            let list_dedup = remove_duplicates(list.clone(), "foo");

            assert_eq!(list, list_dedup);
        }

        list.push("b".to_owned());

        // remove duplicate "b"
        {
            let list_dedup = remove_duplicates(list.clone(), "foo");
            assert_eq!(
                vec![
                    "a".to_owned(),
                    "b".to_owned(),
                    "c".to_owned(),
                    "d".to_owned()
                ],
                list_dedup
            );
        }
    }

    #[test]
    fn inject_auth_enrichment_does_not_clobber_vector_namespace_builtin_fields() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::codecs::BytesDeserializerConfig;
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
            response_source: None,
            reject_code: StatusCode::BAD_REQUEST,
        };

        let mut log = LogEvent::default();
        // Pre-populate %http_server.path as enrich_events would.
        log.insert(
            (
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("path")),
            ),
            "/real/path",
        );

        let mut events = vec![Event::Log(log)];
        let mut enrichment = ObjectMap::new();
        // Attempt to clobber the built-in `path` field and inject a new field.
        enrichment.insert(KeyString::from("path"), Value::from("/clobbered"));
        enrichment.insert(KeyString::from("tenant_id"), Value::from("t-123"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Log(log) = &events[0] else {
            panic!("expected log event");
        };
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("path")),
            )),
            Some(&Value::from("/real/path")),
            "auth enrichment must not overwrite built-in source metadata"
        );
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            )),
            Some(&Value::from("t-123")),
            "new auth enrichment field must be injected"
        );
    }

    #[test]
    fn inject_auth_enrichment_does_not_overwrite_existing_metadata_in_vector_namespace() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::codecs::BytesDeserializerConfig;
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
            response_source: None,
            reject_code: StatusCode::BAD_REQUEST,
        };

        let mut log = LogEvent::default();
        // Pre-populate a key (e.g. already written by enrich_events or the decoded event).
        log.insert(
            (
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            ),
            "existing",
        );

        let mut events = vec![Event::Log(log)];
        let mut enrichment = ObjectMap::new();
        enrichment.insert(KeyString::from("tenant_id"), Value::from("auth-value"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Log(log) = &events[0] else {
            panic!("expected log event");
        };
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            )),
            Some(&Value::from("existing")),
            "auth enrichment must not overwrite already-present metadata keys"
        );
    }

    #[test]
    fn inject_auth_enrichment_applies_to_non_log_events_in_vector_namespace() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::{
            codecs::BytesDeserializerConfig,
            event::{Metric, MetricKind, MetricValue},
        };
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
            response_source: None,
            reject_code: StatusCode::BAD_REQUEST,
        };

        let metric = Metric::new(
            "requests",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        );
        let mut events = vec![Event::Metric(metric)];

        let mut enrichment = ObjectMap::new();
        enrichment.insert(KeyString::from("tenant_id"), Value::from("t-456"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Metric(metric) = &events[0] else {
            panic!("expected metric event");
        };
        assert_eq!(
            metric
                .metadata()
                .value()
                .get(path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),),
            Some(&Value::from("t-456")),
            "auth enrichment must be written to non-log event metadata"
        );
    }

    impl ValidatableComponent for SimpleHttpConfig {
        fn validation_configuration() -> ValidationConfiguration {
            let config = Self {
                decoding: Some(DeserializerConfig::Json(JsonDeserializerConfig::default())),
                ..Default::default()
            };

            let log_namespace: LogNamespace = config.log_namespace.unwrap_or(false).into();

            let listen_addr_http = format!("http://{}/", config.address);
            let uri = http::Uri::try_from(&listen_addr_http).expect("should not fail to parse URI");

            let external_resource = ExternalResource::new(
                ResourceDirection::Push,
                HttpResourceConfig::from_parts(uri, Some(config.method.into())),
                config.get_decoding_config(),
            );

            ValidationConfiguration::from_source(
                Self::NAME,
                log_namespace,
                vec![ComponentTestCaseConfig::from_source(
                    config,
                    None,
                    Some(external_resource),
                )],
            )
        }
    }

    register_validatable_component!(SimpleHttpConfig);
}
