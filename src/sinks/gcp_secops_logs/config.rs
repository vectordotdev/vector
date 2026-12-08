//! Configuration for the `gcp_secops_logs` sink.

use std::collections::HashMap;

use goauth::scopes::Scope;
use http::Uri;
use indoc::indoc;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use snafu::Snafu;
use vector_lib::sensitive_string::SensitiveString;
use vrl::value::Kind;

use super::{
    healthcheck::build_healthcheck,
    request_builder::SecOpsLogsRequestBuilder,
    service::{
        RetryFloors, SecOpsLogsRetryLogic, SecOpsLogsService, SecOpsLogsServiceStack,
        SecOpsRetryPolicy, TransientErrorAsErroredLayer,
    },
    sink::SecOpsLogsSink,
};
use crate::{
    config::{ProxyConfig, ValidatedSink},
    gcp::{GcpAuthenticator, GcpCredentialsConfig},
    http::{HttpClient, get_http_scheme_from_uri},
    schema,
    sinks::{
        gcp_chronicle_unstructured::{
            compression::ChronicleCompression, partitioner::ChroniclePartitioner,
        },
        prelude::*,
        util::{
            adaptive_concurrency::AdaptiveConcurrencyLimitLayer,
            service::{TowerRequestConfigDefaults, TowerRequestSettings},
        },
    },
    template::UnconfinedTemplate,
};

/// The Chronicle API rejects requests over 4 MB. Decimal, so it is also below 4 MiB.
pub(super) const MAX_REQUEST_BYTES: usize = 4_000_000;

const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_');

#[derive(Clone, Copy, Debug, Default)]
pub struct SecOpsLogsDefaultBatchSettings;

// Google recommends batches of about 2 MB for the best throughput.
impl SinkBatchSettings for SecOpsLogsDefaultBatchSettings {
    const MAX_EVENTS: Option<usize> = None;
    const MAX_BYTES: Option<usize> = Some(2_000_000);
    const TIMEOUT_SECS: f64 = 15.0;
}

#[derive(Clone, Copy, Debug)]
pub struct SecOpsLogsTowerRequestConfigDefaults;

impl TowerRequestConfigDefaults for SecOpsLogsTowerRequestConfigDefaults {
    const RATE_LIMIT_NUM: u64 = 1_000;
}

#[derive(Debug, Snafu, PartialEq, Eq)]
pub(super) enum SecOpsLogsConfigError {
    #[snafu(display("customer_id must be a UUID: {customer_id:?}"))]
    InvalidCustomerId { customer_id: String },
    #[snafu(display(
        "project_id must contain only letters, digits, '.', '_', ':' or '-', and must not be empty, \".\" or \"..\": {project_id:?}"
    ))]
    InvalidProjectId { project_id: String },
    #[snafu(display(
        "location must be lowercase letters and digits in parts joined by '-', for example \"us\" or \"europe-west2\": {location:?}"
    ))]
    InvalidLocation { location: String },
    // Holds no copy of the endpoint, which can carry a password or token.
    #[snafu(display(
        "endpoint must be an http or https origin with no path, query, fragment or user info, for example \"https://us-chronicle.googleapis.com\""
    ))]
    InvalidEndpoint,
    #[snafu(display(
        "endpoint must use https, because requests carry an OAuth token; http is accepted only for a loopback host such as 127.0.0.1"
    ))]
    PlaintextEndpoint,
    #[snafu(display("log_type must not be empty"))]
    EmptyLogType,
    #[snafu(display("fallback_log_type must not be empty when set"))]
    EmptyFallbackLogType,
    #[snafu(display("forwarder must be a full resource name that starts with \"projects/\""))]
    InvalidForwarder,
    #[snafu(display(
        "api_key is not supported: the Chronicle API needs OAuth credentials; use credentials_path or the instance service account"
    ))]
    ApiKeyNotSupported,
}

/// Configuration for the `gcp_secops_logs` sink.
#[configurable_component(sink(
    "gcp_secops_logs",
    "Store unstructured log events in Google SecOps using the Chronicle API."
))]
#[derive(Clone, Debug)]
pub struct SecOpsLogsConfig {
    /// The unique identifier (UUID) of the Google Security Operations instance.
    #[configurable(validation(format = "uuid"))]
    #[configurable(metadata(docs::examples = "c8c65bfa-5f2c-42d4-9189-64bb7b939f2c"))]
    pub customer_id: String,

    /// The ID of the Google Cloud project that hosts the instance.
    #[configurable(metadata(docs::examples = "my-secops-project"))]
    pub project_id: String,

    /// The location of the instance.
    ///
    /// The location is the `locations/{location}` part of the request path and, unless `endpoint`
    /// is set, the prefix of the host name `{location}-chronicle.googleapis.com`.
    #[configurable(metadata(docs::examples = "us", docs::examples = "europe-west2"))]
    pub location: String,

    /// The origin to send requests to, instead of `https://{location}-chronicle.googleapis.com`.
    ///
    /// Only the scheme, host and port are used. `location` is still required, because it is part
    /// of the request path. The scheme must be `https`, because requests carry an OAuth token;
    /// `http` is accepted only for a loopback host, such as a local test server.
    #[configurable(metadata(
        docs::examples = "https://chronicle.us.rep.googleapis.com",
        docs::examples = "http://127.0.0.1:8080"
    ))]
    #[configurable(metadata(docs::advanced))]
    pub endpoint: Option<String>,

    /// The log type of the events, which selects the Google Security Operations parser.
    ///
    /// Google rejects requests for log types outside the [supported list][log_types].
    ///
    /// [log_types]: https://cloud.google.com/chronicle/docs/ingestion/parser-list/supported-default-parsers
    #[configurable(metadata(docs::examples = "WINDOWS_DNS", docs::examples = "{{ log_type }}"))]
    pub log_type: UnconfinedTemplate,

    /// The log type to use when the `log_type` template cannot be rendered or renders to an empty
    /// string.
    #[configurable(metadata(docs::examples = "VECTOR_DEV"))]
    pub fallback_log_type: Option<String>,

    /// The environment namespace to identify the data domain the logs originated from.
    ///
    /// It is sent with each log. An empty rendered value is not sent.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(
        docs::examples = "production",
        docs::examples = "production-{{ namespace }}",
    ))]
    #[configurable(metadata(docs::advanced))]
    pub namespace: Option<UnconfinedTemplate>,

    /// A set of labels that are attached to each log.
    #[configurable(metadata(docs::examples = "labels_examples()"))]
    #[configurable(metadata(docs::additional_props_description = "A Google SecOps label."))]
    pub labels: Option<HashMap<String, String>>,

    /// The full resource name of the forwarder to attribute the logs to.
    #[configurable(metadata(
        docs::examples = "projects/my-secops-project/locations/us/instances/c8c65bfa-5f2c-42d4-9189-64bb7b939f2c/forwarders/my-forwarder"
    ))]
    #[configurable(metadata(docs::advanced))]
    pub forwarder: Option<String>,

    #[serde(flatten)]
    auth: GcpCredentialsConfig,

    // Kept only to reject it: API keys do not authorize the Chronicle API, and a silently ignored
    // key would fall back to another identity.
    /// Not supported. The Chronicle API needs OAuth credentials.
    // Serialized, because a reload rebuilds only sinks whose serialized config changed.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub api_key: Option<SensitiveString>,

    pub encoding: EncodingConfig,

    #[serde(default)]
    pub compression: ChronicleCompression,

    #[serde(default)]
    pub batch: BatchConfig<SecOpsLogsDefaultBatchSettings>,

    /// Middleware settings for outbound requests.
    ///
    /// The `retry_*` settings shape the Fibonacci back-off. Each retry also waits at least the
    /// Chronicle API minimum: 1 second, or after a 429 response 30 seconds that double with each
    /// consecutive 429 up to the larger of 300 seconds and `retry_max_duration_secs`, plus up to
    /// 20% with `retry_jitter_mode` set to `Full`. So `retry_max_duration_secs` does not bound
    /// the wait after a 429.
    ///
    /// As in other Vector sinks, `rate_limit_num` limits the requests that start in each
    /// `rate_limit_duration_secs` window. Retries of a request do not count against it.
    #[serde(default)]
    pub request: TowerRequestConfig<SecOpsLogsTowerRequestConfigDefaults>,

    pub tls: Option<TlsConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::bool_or_struct",
        skip_serializing_if = "crate::serde::is_default"
    )]
    acknowledgements: AcknowledgementsConfig,
}

fn labels_examples() -> HashMap<String, String> {
    HashMap::from([
        ("source".to_string(), "vector".to_string()),
        ("tenant".to_string(), "marketing".to_string()),
    ])
}

impl GenerateConfig for SecOpsLogsConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc! {r"
            credentials_path: /path/to/credentials.json
            customer_id: c8c65bfa-5f2c-42d4-9189-64bb7b939f2c
            project_id: my-secops-project
            location: us
            log_type: AZURE_AD
            encoding:
              codec: json
        "})
        .unwrap()
    }
}

/// Settings checked and derived once at build time.
pub struct ValidatedSecOpsLogs {
    pub(super) instance_url: String,
    pub(super) healthcheck_uri: Uri,
    pub(super) protocol: &'static str,
    pub(super) batch_settings: BatcherSettings,
}

#[async_trait::async_trait]
#[typetag::serde(name = "gcp_secops_logs")]
impl SinkConfig for SecOpsLogsConfig {
    fn input(&self) -> Input {
        let requirement =
            schema::Requirement::empty().optional_meaning("timestamp", Kind::timestamp());

        Input::log().with_schema_requirement(requirement)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[async_trait::async_trait]
impl ValidatedSink for SecOpsLogsConfig {
    type Validated = ValidatedSecOpsLogs;

    fn validate(&self) -> crate::Result<Self::Validated> {
        self.validate_fields()?;
        self.encoding.validate()?;
        let origin = match &self.endpoint {
            Some(endpoint) => endpoint_origin(endpoint)?,
            None => default_origin(&self.location),
        };
        let instance_url =
            instance_url(&origin, &self.project_id, &self.location, &self.customer_id);
        let healthcheck_uri = instance_url.parse::<Uri>()?;
        let protocol = get_http_scheme_from_uri(&healthcheck_uri);
        let batch_settings = self
            .batch
            .validate()?
            .limit_max_bytes(MAX_REQUEST_BYTES)?
            .into_batcher_settings()?;

        Ok(ValidatedSecOpsLogs {
            instance_url,
            healthcheck_uri,
            protocol,
            batch_settings,
        })
    }

    async fn build(
        &self,
        validated: &Self::Validated,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let request_builder = SecOpsLogsRequestBuilder::new(self, validated.instance_url.clone())?;
        let creds = self.auth.build(Scope::CloudPlatform, None).await?;
        let tls = TlsSettings::from_options(self.tls.as_ref())?;
        let client = HttpClient::new(tls.into(), &sink_proxy(validated.protocol, cx.proxy()))?;
        let healthcheck = build_healthcheck(
            client.clone(),
            validated.healthcheck_uri.clone(),
            creds.clone(),
            cx.healthcheck.timeout,
        );
        creds.spawn_regenerate_token();
        let sink = self.build_sink(validated, request_builder, client, creds, None);
        Ok((sink, healthcheck))
    }
}

impl SecOpsLogsConfig {
    fn validate_fields(&self) -> Result<(), SecOpsLogsConfigError> {
        if self.api_key.is_some() {
            return Err(SecOpsLogsConfigError::ApiKeyNotSupported);
        }
        if !is_hyphenated_uuid(&self.customer_id) {
            return Err(SecOpsLogsConfigError::InvalidCustomerId {
                customer_id: self.customer_id.clone(),
            });
        }
        if !is_valid_project_id(&self.project_id) {
            return Err(SecOpsLogsConfigError::InvalidProjectId {
                project_id: self.project_id.clone(),
            });
        }
        if !is_valid_location(&self.location) {
            return Err(SecOpsLogsConfigError::InvalidLocation {
                location: self.location.clone(),
            });
        }
        if !self.log_type.is_dynamic() && self.log_type.get_ref().is_empty() {
            return Err(SecOpsLogsConfigError::EmptyLogType);
        }
        if self.fallback_log_type.as_deref() == Some("") {
            return Err(SecOpsLogsConfigError::EmptyFallbackLogType);
        }
        if let Some(forwarder) = &self.forwarder
            && !forwarder.starts_with("projects/")
        {
            return Err(SecOpsLogsConfigError::InvalidForwarder);
        }
        Ok(())
    }

    /// `floors` replaces the Chronicle API retry minimums, for tests only.
    pub(super) fn build_sink(
        &self,
        validated: &ValidatedSecOpsLogs,
        request_builder: SecOpsLogsRequestBuilder,
        client: HttpClient,
        creds: GcpAuthenticator,
        floors: Option<RetryFloors>,
    ) -> VectorSink {
        let settings = self.request.into_settings();
        let floors = floors.unwrap_or_else(|| RetryFloors::google(&settings));
        let service = build_service(&settings, floors, client, creds);
        let sink = SecOpsLogsSink::new(
            service,
            request_builder,
            self.partitioner(),
            validated.batch_settings,
            validated.protocol,
        );
        VectorSink::from_event_streamsink(sink)
    }

    fn partitioner(&self) -> ChroniclePartitioner {
        ChroniclePartitioner::new(
            self.log_type.clone(),
            self.fallback_log_type.clone(),
            self.namespace.clone(),
        )
    }
}

// Validation allows `http` only for a loopback host. A proxy would carry those plaintext requests,
// with their OAuth token, off the host, so they bypass it.
fn sink_proxy(protocol: &str, proxy: &ProxyConfig) -> ProxyConfig {
    if protocol == "http" {
        ProxyConfig {
            enabled: false,
            ..ProxyConfig::default()
        }
    } else {
        proxy.clone()
    }
}

// Built by hand instead of `ServiceBuilderExt::settings`, so the retry policy can enforce the
// minimum delays from the Chronicle API documentation.
fn build_service(
    settings: &TowerRequestSettings,
    floors: RetryFloors,
    client: HttpClient,
    creds: GcpAuthenticator,
) -> SecOpsLogsServiceStack {
    let logic = SecOpsLogsRetryLogic;
    let policy = SecOpsRetryPolicy::new(
        settings.retry_policy(logic),
        floors,
        settings.retry_jitter_mode,
    );
    ServiceBuilder::new()
        .layer(TransientErrorAsErroredLayer)
        .rate_limit(settings.rate_limit_num, settings.rate_limit_duration)
        .layer(AdaptiveConcurrencyLimitLayer::new(
            settings.concurrency,
            settings.adaptive_concurrency,
            logic,
        ))
        .retry(policy)
        .timeout(settings.timeout)
        .service(SecOpsLogsService::new(client, creds, settings.timeout))
}

// `Uuid::parse_str` also accepts the braced, URN and simple forms, which do not belong in the
// request path.
fn is_hyphenated_uuid(customer_id: &str) -> bool {
    customer_id.len() == 36 && uuid::Uuid::parse_str(customer_id).is_ok()
}

fn is_valid_project_id(project_id: &str) -> bool {
    !matches!(project_id, "" | "." | "..")
        && project_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn is_valid_location(location: &str) -> bool {
    location.split('-').all(|part| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    })
}

fn default_origin(location: &str) -> String {
    format!("https://{location}-chronicle.googleapis.com")
}

fn endpoint_origin(endpoint: &str) -> Result<String, SecOpsLogsConfigError> {
    let url = url::Url::parse(endpoint).map_err(|_| SecOpsLogsConfigError::InvalidEndpoint)?;
    let is_origin_only = matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && is_written_as_origin(endpoint);
    if !is_origin_only {
        return Err(SecOpsLogsConfigError::InvalidEndpoint);
    }
    if url.scheme() == "http" && !is_loopback(url.host().as_ref()) {
        return Err(SecOpsLogsConfigError::PlaintextEndpoint);
    }
    Ok(url.origin().ascii_serialization())
}

const fn is_loopback(host: Option<&url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

// `Url` repairs `https:h` and removes dot segments, so `https://h/a/..` has the path `/`. Check
// the text as written.
fn is_written_as_origin(endpoint: &str) -> bool {
    endpoint.split_once("://").is_some_and(|(_, rest)| {
        rest.split_once(['/', '\\'])
            .is_none_or(|(_, path)| path.is_empty())
    })
}

pub(super) fn instance_url(
    origin: &str,
    project_id: &str,
    location: &str,
    customer_id: &str,
) -> String {
    format!("{origin}/v1/projects/{project_id}/locations/{location}/instances/{customer_id}")
}

pub(super) fn import_url(instance_url: &str, log_type: &str) -> String {
    let log_type = utf8_percent_encode(log_type, PATH_SEGMENT);
    format!("{instance_url}/logTypes/{log_type}/logs:import")
}
