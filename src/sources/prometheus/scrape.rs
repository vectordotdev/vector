#[cfg(unix)]
use std::path::PathBuf;
use std::{borrow::Cow, collections::HashMap, time::Duration};

use bytes::Bytes;
use chrono::{DateTime, Utc};
#[cfg(feature = "kubernetes")]
use futures::Stream;
use futures::{StreamExt, stream};
use http::{HeaderMap, HeaderValue, StatusCode, Uri, response::Parts, uri::Scheme};
use serde_with::serde_as;
use snafu::ResultExt;
use tokio_stream::wrappers::IntervalStream;
use vector_lib::{
    config::LogNamespace,
    configurable::configurable_component,
    event::{
        Event, Metric, MetricKind, MetricValue,
        metric::{MetricData, MetricSeries, MetricTime},
    },
    internal_event::emit,
    shutdown::ShutdownSignal,
};

#[cfg(feature = "kubernetes")]
use super::kubernetes_service_discovery::{self, KubernetesScrapeConfig};
use super::parser;
#[cfg(feature = "kubernetes")]
use crate::sources::util::http_client::run;
use crate::{
    Result, SourceSender,
    config::{GenerateConfig, SourceConfig, SourceContext, SourceOutput},
    http::{Auth, HttpClient, QueryParameters},
    internal_events::PrometheusParseError,
    sources::{
        self,
        util::{
            http::HttpMethod,
            http_client::{
                GenericHttpClientInputs, HttpClientBuilder, HttpClientContext, RequestOptions,
                build_headers, build_url, call, default_interval, default_timeout, forward,
                send_request, warn_if_interval_too_low,
            },
        },
    },
    tls::{TlsConfig, TlsSettings},
};

// pulled up, and split over multiple lines, because the long lines trip up rustfmt such that it
// gave up trying to format, but reported no error
static PARSE_ERROR_NO_PATH: &str = "No path is set on the endpoint and we got a parse error,\
                                    did you mean to use /metrics? This behavior changed in version 0.11.";
static NOT_FOUND_NO_PATH: &str = "No path is set on the endpoint and we got a 404,\
                                  did you mean to use /metrics?\
                                  This behavior changed in version 0.11.";

/// A group of scrape targets.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
#[configurable(metadata(docs::enum_tag_description = "The type of targets to discover."))]
pub(crate) enum TargetConfig {
    /// A static list of scrape URLs.
    Static {
        /// URLs to scrape.
        #[configurable(metadata(docs::examples = "http://localhost:9090/metrics"))]
        urls: Vec<String>,
    },
    /// Kubernetes Pod auto-discovery via `prometheus.io/*` annotations.
    #[cfg(feature = "kubernetes")]
    Kubernetes(KubernetesScrapeConfig),
}

/// Configuration for the `prometheus_scrape` source.
#[serde_as]
#[configurable_component(source(
    "prometheus_scrape",
    "Collect metrics from Prometheus exporters."
))]
#[derive(Clone, Debug)]
pub struct PrometheusScrapeConfig {
    /// Endpoints to scrape metrics from.
    #[configurable(required_one_of = "targets")]
    #[serde(alias = "hosts", default)]
    endpoints: Vec<PrometheusEndpoint>,

    /// Targets to scrape metrics from: fixed URLs, or Pods discovered automatically in Kubernetes.
    ///
    /// Each entry in the list configures a target group. Supported types are
    /// `static` (fixed URLs) and `kubernetes` (Pod annotation discovery).
    #[configurable(metadata(docs::examples = "static_target_example()"))]
    #[configurable(required_one_of = "targets")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    targets: Vec<TargetConfig>,

    /// The interval between scrapes. Requests are run concurrently so if a scrape takes longer
    /// than the interval a new scrape will be started. This can take extra resources, set the timeout
    /// to a value lower than the scrape interval to prevent this from happening.
    #[serde(default = "default_interval")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[serde(rename = "scrape_interval_secs")]
    #[configurable(metadata(docs::human_name = "Scrape Interval"))]
    interval: Duration,

    /// The timeout for each scrape request.
    #[serde(default = "default_timeout")]
    #[serde_as(as = "serde_with:: DurationSecondsWithFrac<f64>")]
    #[serde(rename = "scrape_timeout_secs")]
    #[configurable(metadata(docs::human_name = "Scrape Timeout"))]
    timeout: Duration,

    /// The tag name added to each event representing the scraped instance.
    ///
    /// The tag value is the host and port of the scraped instance, or the socket path for a Unix
    /// socket.
    instance_tag: Option<String>,

    /// The tag name added to each event representing the scraped instance's endpoint.
    ///
    /// The tag value is the endpoint of the scraped instance. For a Unix socket, it is
    /// `unix:<socket_path>:<metrics_path>`, plus any query parameters.
    endpoint_tag: Option<String>,

    /// Controls how tag conflicts are handled if the scraped source has tags to be added.
    ///
    /// If `true`, the new tag is not added if the scraped metric has the tag already. If `false`, the conflicting tag
    /// is renamed by prepending `exported_` to the original name.
    ///
    /// This matches Prometheus' `honor_labels` configuration.
    #[serde(default = "crate::serde::default_false")]
    honor_labels: bool,

    /// Emit Prometheus stale markers for gauges and counters from static targets.
    ///
    /// A missing series gets one marker on the next scrape. A failed scrape marks all
    /// previously seen series for that target stale. Shutdown and reload discard state.
    /// Discovered Kubernetes targets, histograms and summaries get no markers. Untyped
    /// samples are parsed as gauges. Use one sample per series per scrape.
    ///
    /// Scrapes of each target run sequentially. All samples use scrape time instead
    /// of exporter timestamps. Separate timestamp groups for the same histogram or
    /// summary receive consecutive milliseconds in event order. The next scrape
    /// starts after the latest assigned timestamp, even if the clock moves backward.
    /// Memory use scales with the scrape size. Ensure targets have distinct labels, for example
    /// with `endpoint_tag` and `honor_labels: false`.
    ///
    /// For `prometheus_remote_write`, set `batch.aggregate: false` to retain every sample
    /// and `request.concurrency: 1` to preserve request order. Transforms must preserve
    /// the exact NaN bits and series labels.
    ///
    /// Empty and absent labels match during scraping. Markers retain the last sample's
    /// original labels for tenant routing. After routing, the remote-write sink
    /// omits empty label values before grouping samples into series.
    ///
    /// A histogram or summary suppresses markers for matching component series.
    /// Route these metrics to the same tenant as their earlier scalar samples.
    /// Remote write evaluates tenant templates before expanding aggregates, so a
    /// name-based template can leave the old tenant without a marker.
    #[serde(default = "crate::serde::default_false")]
    send_stale_markers: bool,

    /// Custom parameters for the scrape request query string.
    ///
    /// One or more values for the same parameter key can be provided. The parameters provided in this option are
    /// appended to any parameters already in the scrape URLs. This option is especially useful when
    /// scraping the `/federate` endpoint.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "query_example()"))]
    query: QueryParameters,

    /// Headers to apply to the scrape requests.
    ///
    /// One or more values for the same header can be provided.
    #[serde(default)]
    #[configurable(metadata(
        docs::additional_props_description = "An HTTP request header and its value(s)."
    ))]
    #[configurable(metadata(docs::examples = "headers_example()"))]
    headers: HashMap<String, Vec<String>>,

    tls: Option<TlsConfig>,

    auth: Option<Auth>,
}

/// A Unix socket to scrape metrics from over HTTP.
#[cfg(unix)]
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnixEndpoint {
    /// The Unix socket path.
    #[configurable(metadata(docs::examples = "/path/to/socket"))]
    socket_path: PathBuf,

    /// The HTTP path to scrape.
    ///
    /// A leading `/` is added if missing.
    #[serde(default = "default_metrics_path")]
    #[configurable(metadata(docs::examples = "/metrics"))]
    metrics_path: String,
}

/// An endpoint to scrape metrics from.
#[configurable_component]
#[serde(untagged)]
#[derive(Clone, Debug)]
pub(crate) enum PrometheusEndpoint {
    /// A URL to scrape metrics from.
    #[configurable(metadata(docs::examples = "http://localhost:9090/metrics"))]
    Url(String),

    /// A Unix socket to scrape metrics from over HTTP. Only supported on Unix-like systems.
    #[cfg(unix)]
    Unix(UnixEndpoint),
}

impl From<std::string::String> for PrometheusEndpoint {
    fn from(str: std::string::String) -> Self {
        Self::Url(str)
    }
}

impl From<&str> for PrometheusEndpoint {
    fn from(value: &str) -> Self {
        Self::Url(value.to_owned())
    }
}

impl PrometheusEndpoint {
    fn uri(&self) -> std::result::Result<Uri, sources::BuildError> {
        match self {
            Self::Url(url) => url.parse().context(sources::UriParseSnafu),
            #[cfg(unix)]
            Self::Unix(unix) => {
                // The HTTP client's Unix connector reads the socket path, hex-encoded, from the
                // URI host.
                let host = hex::encode(unix.socket_path.to_string_lossy().as_bytes());
                let path = if unix.metrics_path.starts_with('/') {
                    unix.metrics_path.clone()
                } else {
                    format!("/{}", unix.metrics_path)
                };
                format!("unix://{host}:0{path}")
                    .parse()
                    .context(sources::UriParseSnafu)
            }
        }
    }
}

#[cfg(unix)]
fn default_metrics_path() -> String {
    "/metrics".to_string()
}

fn query_example() -> serde_json::Value {
    serde_json::json! ({
        "match[]": [
            "{job=\"somejob\"}",
            "{__name__=~\"job:.*\"}"
        ]
    })
}

fn static_target_example() -> serde_json::Value {
    serde_json::json!({
        "static": { "urls": ["http://localhost:9090/metrics"] }
    })
}

fn headers_example() -> serde_json::Value {
    serde_json::json!({
        "X-My-Header": ["value1", "value2"]
    })
}

impl GenerateConfig for PrometheusScrapeConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self {
            endpoints: vec!["http://localhost:9090/metrics".to_string().into()],
            targets: vec![],
            interval: default_interval(),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            tls: None,
            auth: None,
        })
        .unwrap()
    }
}

#[derive(Debug, snafu::Snafu)]
enum ConfigError {
    #[snafu(display("exactly one of `endpoints` or `targets` must be specified"))]
    EndpointsAndTargetsConflict,
    #[snafu(display("only one Kubernetes target group is currently supported"))]
    MultipleKubernetesTargetGroups,
    #[cfg(unix)]
    #[snafu(display("the `socket_path` of an endpoint must not be empty"))]
    EmptySocketPath,
}

#[async_trait::async_trait]
#[typetag::serde(name = "prometheus_scrape")]
impl SourceConfig for PrometheusScrapeConfig {
    async fn build(&self, cx: SourceContext) -> Result<sources::Source> {
        warn_if_interval_too_low(self.timeout, self.interval);

        // Collect static URLs
        let mut static_urls: Vec<Uri> = Vec::new();
        for endpoint in &self.endpoints {
            static_urls.push(endpoint.uri()?);
        }
        for target in &self.targets {
            match target {
                TargetConfig::Static { urls } => {
                    for s_url in urls {
                        let uri = s_url.parse::<Uri>().context(sources::UriParseSnafu)?;
                        static_urls.push(uri);
                    }
                }
                #[cfg(feature = "kubernetes")]
                TargetConfig::Kubernetes(_) => {}
            }
        }

        let static_urls: Vec<Uri> = static_urls
            .iter()
            .map(|uri| build_url(uri, &self.query))
            .collect();
        let tls = TlsSettings::from_options(self.tls.as_ref())?;
        let headers = build_headers(&self.headers)?;
        let client = HttpClient::new(tls.into(), &cx.proxy)?;
        let builder = PrometheusScrapeBuilder {
            honor_labels: self.honor_labels,
            instance_tag: self.instance_tag.clone(),
            endpoint_tag: self.endpoint_tag.clone(),
        };

        #[cfg(feature = "kubernetes")]
        if let Some(k8s_cfg) = self.targets.iter().find_map(|target| match target {
            TargetConfig::Kubernetes(k8s_cfg) => Some(k8s_cfg),
            TargetConfig::Static { .. } => None,
        }) {
            return self
                .build_kubernetes_source(k8s_cfg, static_urls, headers, client, builder, cx)
                .await;
        }

        let inputs = self.http_client_inputs(static_urls, headers, client, cx.shutdown);
        Ok(crate::sources::source_with_error(static_scrapes(
            inputs,
            builder,
            cx.out,
            self.send_stale_markers,
        )))
    }

    fn validate_structure(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();

        // Empty lists are fine: `endpoints: []` loaded before `targets` existed and scrapes
        // nothing. The schema rejects a config that sets neither option.
        if !self.endpoints.is_empty() && self.has_any_targets() {
            errors.push(ConfigError::EndpointsAndTargetsConflict.to_string());
        }

        #[cfg(unix)]
        if self.endpoints.iter().any(
            |endpoint| matches!(endpoint, PrometheusEndpoint::Unix(unix) if unix.socket_path.as_os_str().is_empty()),
        ) {
            errors.push(ConfigError::EmptySocketPath.to_string());
        }

        #[cfg(feature = "kubernetes")]
        if self
            .targets
            .iter()
            .filter(|target| matches!(target, TargetConfig::Kubernetes(_)))
            .count()
            > 1
        {
            errors.push(ConfigError::MultipleKubernetesTargetGroups.to_string());
        }

        #[cfg(feature = "kubernetes")]
        for target in &self.targets {
            if let TargetConfig::Kubernetes(k8s_cfg) = target {
                errors.extend(
                    k8s_cfg.validate(self.instance_tag.as_deref(), self.endpoint_tag.as_deref()),
                );
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn outputs(&self, _global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        vec![SourceOutput::new_metrics()]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

impl PrometheusScrapeConfig {
    fn has_any_targets(&self) -> bool {
        self.targets.iter().any(|target| match target {
            TargetConfig::Static { urls } => !urls.is_empty(),
            #[cfg(feature = "kubernetes")]
            TargetConfig::Kubernetes(_) => true,
        })
    }

    fn http_client_inputs(
        &self,
        urls: Vec<Uri>,
        headers: HeaderMap<HeaderValue>,
        client: HttpClient,
        shutdown: ShutdownSignal,
    ) -> GenericHttpClientInputs {
        GenericHttpClientInputs {
            urls,
            interval: self.interval,
            timeout: self.timeout,
            headers,
            content_type: "text/plain".to_string(),
            auth: self.auth.clone(),
            client,
            shutdown,
        }
    }

    /// Builds the source when `targets` contains a Kubernetes group.
    ///
    /// Static URLs and discovered Pods are scraped by two loops that share the source's output.
    /// The source ends when both loops end or either one fails, which also stops the Pod watchers.
    #[cfg(feature = "kubernetes")]
    async fn build_kubernetes_source(
        &self,
        k8s_cfg: &KubernetesScrapeConfig,
        static_urls: Vec<Uri>,
        headers: HeaderMap<HeaderValue>,
        client: HttpClient,
        builder: PrometheusScrapeBuilder,
        cx: SourceContext,
    ) -> Result<sources::Source> {
        let discovery = k8s_cfg.start_discovery().await?;

        let static_scrape = (!static_urls.is_empty()).then(|| {
            static_scrapes(
                self.http_client_inputs(
                    static_urls,
                    headers.clone(),
                    client.clone(),
                    cx.shutdown.clone(),
                ),
                builder.clone(),
                cx.out.clone(),
                self.send_stale_markers,
            )
        });

        let options = RequestOptions {
            client,
            method: HttpMethod::Get,
            timeout: self.timeout,
            headers,
            content_type: "text/plain".to_string(),
            auth: self.auth.clone(),
        };
        let interval = self.interval;
        let query = self.query.clone();
        let shutdown = cx.shutdown;
        let out = cx.out;
        let discovered_scrape = async move {
            // Wait up to one scrape interval for the initial Pod list.
            if !discovery.wait_until_ready(interval, shutdown.clone()).await {
                return Ok(());
            }
            // `discovery` owns the watchers, so it lives as long as this loop.
            let requests = discovered_requests(&discovery, &builder, &query, interval, shutdown);
            run(requests, options, out).await
        };

        Ok(sources::source_with_error(async move {
            match static_scrape {
                Some(static_scrape) => futures::future::try_join(static_scrape, discovered_scrape)
                    .await
                    .map(|((), ())| ()),
                None => discovered_scrape.await,
            }
        }))
    }
}

async fn static_scrapes(
    inputs: GenericHttpClientInputs,
    builder: PrometheusScrapeBuilder,
    out: SourceSender,
    send_stale_markers: bool,
) -> vector_lib::source_sender::SendResult {
    if !send_stale_markers || inputs.urls.is_empty() {
        return call(inputs, builder, out, HttpMethod::Get).await;
    }

    let options = RequestOptions {
        client: inputs.client,
        method: HttpMethod::Get,
        timeout: inputs.timeout,
        headers: inputs.headers,
        content_type: inputs.content_type,
        auth: inputs.auth,
    };
    // Each target owns its history and completes a scrape before issuing the next.
    let targets = inputs.urls.into_iter().map(|url| {
        let options = &options;
        let builder = &builder;
        let mut history = ScrapeHistory::default();
        let mut ticks = tokio::time::interval(inputs.interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        IntervalStream::new(ticks)
            .take_until(inputs.shutdown.clone())
            .then(move |_| send_request(options, url.clone(), builder.build(&url)))
            .flat_map(move |events| stream::iter(history.update(events, Utc::now())))
            .boxed()
    });
    forward(stream::select_all(targets).boxed(), out).await
}

enum ScalarType {
    Gauge,
    Counter,
}

#[derive(Default)]
struct ScrapeHistory {
    previous: HashMap<MetricSeries, TrackedScalar>,
    last: Option<DateTime<Utc>>,
}

struct TrackedScalar {
    scalar: ScalarType,
    // Only store a second series when normalization changed the labels.
    original: Option<Box<MetricSeries>>,
}

// Prometheus treats empty label values as absent. Keep the live event intact.
fn history_key(series: &MetricSeries) -> Cow<'_, MetricSeries> {
    if let Some(tags) = series.tags()
        && (tags.is_empty() || tags.iter_single().any(|(_, value)| value.is_empty()))
    {
        let mut tags = tags.clone();
        tags.retain(|_, values| values.as_single().is_some_and(|value| !value.is_empty()));
        return Cow::Owned(MetricSeries {
            name: series.name.clone(),
            tags: tags.as_option(),
        });
    }
    Cow::Borrowed(series)
}

impl ScrapeHistory {
    // Mirror the series emitted by the Prometheus remote-write collector. An
    // exporter may start declaring a TYPE for previously untyped samples.
    fn suppress_aggregate_markers(&mut self, metric: &Metric) {
        let mut remove_common = |has_sum: bool| {
            let mut key = history_key(metric.series()).into_owned();
            let len = key.name.name.len();
            key.name.name.push_str("_count");
            self.previous.remove(&key);
            key.name.name.truncate(len);
            if has_sum {
                key.name.name.push_str("_sum");
                self.previous.remove(&key);
                key.name.name.truncate(len);
            }
            key
        };

        match metric.value() {
            MetricValue::AggregatedHistogram { buckets, sum, .. } => {
                let mut key = remove_common(sum.is_some());
                key.name.name.push_str("_bucket");
                key.replace_tag("le".into(), "+Inf".to_owned());
                self.previous.remove(&key);
                for bucket in buckets {
                    if self.previous.is_empty() {
                        break;
                    }
                    if !bucket.upper_limit.is_infinite() {
                        key.replace_tag("le".into(), bucket.upper_limit.to_string());
                        self.previous.remove(&key);
                    }
                }
            }
            MetricValue::AggregatedSummary { quantiles, .. } => {
                let mut key = remove_common(true);
                for quantile in quantiles {
                    if self.previous.is_empty() {
                        break;
                    }
                    key.replace_tag("quantile".into(), quantile.quantile.to_string());
                    self.previous.remove(&key);
                }
            }
            _ => {}
        }
    }

    // HTTP, body and parse failures all yield an empty batch, just like an empty scrape.
    fn update(&mut self, mut events: Vec<Event>, now: DateTime<Utc>) -> Vec<Event> {
        // Remote write timestamps have millisecond resolution.
        let time = self.last.map_or(now, |last| {
            now.max(last + chrono::Duration::milliseconds(1))
        });
        let mut latest = time;
        let mut aggregate_times = HashMap::new();
        let mut current = HashMap::new();
        for event in &mut events {
            let metric = event.as_mut_metric();
            let scalar = match metric.value() {
                MetricValue::Gauge { .. } => ScalarType::Gauge,
                MetricValue::Counter { .. } => ScalarType::Counter,
                _ => {
                    // Each parsed timestamp group can emit the same component
                    // series. Advance only that aggregate, in emission order.
                    let assigned = aggregate_times
                        .entry(history_key(metric.series()).into_owned())
                        .and_modify(|last| *last += chrono::Duration::milliseconds(1))
                        .or_insert(time);
                    latest = latest.max(*assigned);
                    metric.data_mut().time.timestamp = Some(*assigned);
                    continue;
                }
            };
            metric.data_mut().time.timestamp = Some(time);
            let key = history_key(metric.series());
            let original = match &key {
                Cow::Borrowed(_) => None,
                Cow::Owned(_) => Some(Box::new(metric.series().clone())),
            };
            let series = self
                .previous
                .remove_entry(key.as_ref())
                .map_or_else(|| key.into_owned(), |(series, _)| series);
            current.insert(series, TrackedScalar { scalar, original });
        }

        self.last = Some(latest);
        for event in &events {
            if self.previous.is_empty() {
                break;
            }
            self.suppress_aggregate_markers(event.as_metric());
        }

        for (key, tracked) in std::mem::replace(&mut self.previous, current) {
            let series = tracked.original.map_or(key, |original| *original);
            let value = f64::from_bits(0x7ff0_0000_0000_0002);
            let data = MetricData {
                time: MetricTime {
                    // Unrelated aggregate groups must not change time-based routing.
                    timestamp: Some(time),
                    interval_ms: None,
                },
                kind: MetricKind::Absolute,
                value: match tracked.scalar {
                    ScalarType::Gauge => MetricValue::Gauge { value },
                    ScalarType::Counter => MetricValue::Counter { value },
                },
            };
            events.push(Metric::from_parts(series, data, Default::default()).into());
        }
        events
    }
}

// InstanceInfo stores the scraped instance info and the tag to insert into the log event with. It
// is used to join these two pieces of info to avoid storing the instance if instance_tag is not
// configured
#[derive(Clone)]
struct InstanceInfo {
    tag: String,
    instance: String,
    honor_label: bool,
}

// EndpointInfo stores the scraped endpoint info and the tag to insert into the log event with. It
// is used to join these two pieces of info to avoid storing the endpoint if endpoint_tag is not
// configured
#[derive(Clone)]
struct EndpointInfo {
    tag: String,
    endpoint: String,
    honor_label: bool,
}

/// Captures the configuration options required to build request-specific context.
#[derive(Clone)]
struct PrometheusScrapeBuilder {
    honor_labels: bool,
    instance_tag: Option<String>,
    endpoint_tag: Option<String>,
}

impl PrometheusScrapeBuilder {
    /// Builds the context with the instance info and endpoint info for the current request.
    fn context(&self, instance: String, endpoint: String) -> PrometheusScrapeContext {
        let instance_info = self.instance_tag.as_ref().map(|tag| InstanceInfo {
            tag: tag.clone(),
            instance,
            honor_label: self.honor_labels,
        });
        let endpoint_info = self.endpoint_tag.as_ref().map(|tag| EndpointInfo {
            tag: tag.clone(),
            endpoint,
            honor_label: self.honor_labels,
        });
        PrometheusScrapeContext {
            instance_info,
            endpoint_info,
            honor_labels: self.honor_labels,
            discovery_tags: Vec::new(),
        }
    }
}

impl HttpClientBuilder for PrometheusScrapeBuilder {
    type Context = PrometheusScrapeContext;

    fn build(&self, url: &Uri) -> Self::Context {
        #[cfg(unix)]
        if let Some(socket_path) = unix_socket_path(url) {
            let path = url.path_and_query().map_or("/", |path| path.as_str());
            let endpoint = format!("unix:{socket_path}:{path}");
            return self.context(socket_path, endpoint);
        }
        let instance = format!(
            "{}:{}",
            url.host().unwrap_or_default(),
            url.port_u16().unwrap_or_else(|| match url.scheme() {
                Some(scheme) if scheme == &Scheme::HTTP => 80,
                Some(scheme) if scheme == &Scheme::HTTPS => 443,
                _ => 0,
            })
        );
        self.context(instance, url.to_string())
    }
}

/// Decodes the socket path of a Unix socket URI, which carries it hex-encoded as the host.
#[cfg(unix)]
fn unix_socket_path(url: &Uri) -> Option<String> {
    if url.scheme_str() != Some("unix") {
        return None;
    }
    let path = hex::decode(url.host()?).ok()?;
    Some(String::from_utf8_lossy(&path).into_owned())
}

/// The requests for discovered Pods: on every tick, one request per current target.
#[cfg(feature = "kubernetes")]
fn discovered_requests<'a>(
    discovery: &'a kubernetes_service_discovery::PodDiscovery,
    builder: &'a PrometheusScrapeBuilder,
    query: &'a QueryParameters,
    interval: Duration,
    shutdown: ShutdownSignal,
) -> impl Stream<Item = (Uri, PrometheusScrapeContext)> + Send + 'a {
    IntervalStream::new(tokio::time::interval(interval))
        .take_until(shutdown)
        .flat_map(move |_| stream::iter(discovery.targets(query)))
        .map(move |target| {
            let context = builder.context_for(&target);
            (target.uri, context)
        })
}

#[cfg(feature = "kubernetes")]
impl PrometheusScrapeBuilder {
    /// Builds the context for a discovered Pod target, which adds the Pod's tags.
    fn context_for(
        &self,
        target: &kubernetes_service_discovery::Target,
    ) -> PrometheusScrapeContext {
        let mut context = self.context(target.instance.clone(), target.uri.to_string());
        context.discovery_tags = target.discovery_tags();
        context
    }
}

/// Request-specific context required for decoding into events.
struct PrometheusScrapeContext {
    instance_info: Option<InstanceInfo>,
    endpoint_info: Option<EndpointInfo>,
    honor_labels: bool,
    /// Tags from Kubernetes discovery, such as `namespace` and `pod`. Empty for static targets.
    discovery_tags: Vec<(String, String)>,
}

impl HttpClientContext for PrometheusScrapeContext {
    fn enrich_events(&mut self, events: &mut Vec<Event>) {
        for event in events.iter_mut() {
            let metric = event.as_mut_metric();
            if let Some(InstanceInfo {
                tag,
                instance,
                honor_label,
            }) = &self.instance_info
            {
                super::merge_honor_label_tag(metric, tag, instance, *honor_label);
            }
            if let Some(EndpointInfo {
                tag,
                endpoint,
                honor_label,
            }) = &self.endpoint_info
            {
                super::merge_honor_label_tag(metric, tag, endpoint, *honor_label);
            }
            for (tag, value) in &self.discovery_tags {
                super::merge_honor_label_tag(metric, tag, value, self.honor_labels);
            }
        }
    }

    /// Parses the Prometheus HTTP response into metric events
    fn on_response(&mut self, url: &Uri, _header: &Parts, body: &Bytes) -> Option<Vec<Event>> {
        let body = String::from_utf8_lossy(body);

        match parser::parse_text(&body) {
            Ok(events) => Some(events),
            Err(error) => {
                if url.path() == "/" {
                    // https://github.com/vectordotdev/vector/pull/3801#issuecomment-700723178
                    warn!(
                        message = PARSE_ERROR_NO_PATH,
                        endpoint = %url,
                    );
                }
                emit(PrometheusParseError {
                    error,
                    url: url.clone(),
                    body,
                });
                None
            }
        }
    }

    fn on_http_response_error(&self, url: &Uri, header: &Parts) {
        if header.status == StatusCode::NOT_FOUND && url.path() == "/" {
            // https://github.com/vectordotdev/vector/pull/3801#issuecomment-700723178
            warn!(
                message = NOT_FOUND_NO_PATH,
                endpoint = %url,
            );
        }
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;
    use crate::config;

    fn config_with(
        endpoints: Vec<PrometheusEndpoint>,
        targets: Vec<TargetConfig>,
    ) -> PrometheusScrapeConfig {
        PrometheusScrapeConfig {
            endpoints,
            targets,
            interval: default_interval(),
            timeout: default_timeout(),
            instance_tag: None,
            endpoint_tag: None,
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            tls: None,
            auth: None,
        }
    }

    #[test]
    fn stale_markers_follow_series_and_scrape_time() {
        let mut history = ScrapeHistory::default();
        let now = Utc::now();
        let scrape = |body| parser::parse_text(body).unwrap();
        let body = "# TYPE hits counter\nhits{id=\"a\"} 1 1000\nhits{id=\"b\"} 2 1000\n";
        let first = history.update(scrape(body), now);
        let next = history.update(scrape("# TYPE hits counter\nhits{id=\"a\"} 3\n"), now);
        assert_eq!(next.len(), 2);
        let stale = next[1].as_metric();
        assert_eq!(stale.series(), first[1].as_metric().series());
        assert_eq!(stale.kind(), MetricKind::Absolute);
        assert!(matches!(
            stale.value(),
            MetricValue::Counter { value } if value.to_bits() == 0x7ff0_0000_0000_0002
        ));
        let millis = |metric: &Metric| metric.timestamp().unwrap().timestamp_millis();
        assert_eq!(millis(stale), now.timestamp_millis() + 1);
        let returned = history.update(scrape(body), now);
        assert_eq!(returned.len(), 2);
        assert_eq!(millis(returned[1].as_metric()), millis(stale) + 1);
        assert_eq!(history.update(Vec::new(), now).len(), 2);
        assert!(history.update(Vec::new(), now).is_empty());
    }

    #[test]
    fn empty_and_absent_labels_share_history() {
        for (absent, empty) in [
            ("load 1\n", "load{zone=\"\"} 2\n"),
            ("load{job=\"a\"} 1\n", "load{job=\"a\",zone=\"\"} 2\n"),
        ] {
            let mut history = ScrapeHistory::default();
            for body in [absent, empty, absent] {
                let events = parser::parse_text(body).unwrap();
                let series = events[0].as_metric().series().clone();
                let output = history.update(events, Utc::now());
                assert_eq!(output.len(), 1);
                assert_eq!(output[0].as_metric().series(), &series);
            }
            assert_eq!(history.update(Vec::new(), Utc::now()).len(), 1);
        }
    }

    #[test]
    fn stale_marker_uses_latest_raw_labels() {
        let absent = "load 1\n";
        let empty = "load{zone=\"\"} 2\n";
        let other = "load{region=\"\"} 3\n";
        for (first, last) in [(absent, empty), (empty, absent), (empty, other)] {
            let mut history = ScrapeHistory::default();
            let now = Utc::now();
            let scrape = |body| parser::parse_text(body).unwrap();
            assert_eq!(history.update(scrape(first), now).len(), 1);
            let live = history.update(scrape(last), now);
            assert_eq!(live.len(), 1);
            let markers = history.update(Vec::new(), now);
            assert_eq!(markers.len(), 1);
            let recovered = history.update(scrape(last), now);
            let series = markers[0].as_metric().series();
            assert_eq!(series, live[0].as_metric().series());
            assert_eq!(series, recovered[0].as_metric().series());
        }
    }

    #[test]
    fn typed_aggregates_suppress_only_live_scalar_markers() {
        let mut history = ScrapeHistory::default();
        let before = parser::parse_text(
            r#"
            duration_bucket{le="1"} 1
            duration_bucket{le="+Inf"} 2
            duration_bucket{le="2"} 2
            duration_count{zone=""} 2
            duration_sum 3
            latency{quantile="0.5"} 1
            latency_sum 1
            latency_count 1
            latency_count{job="other"} 1
            "#,
        )
        .unwrap();
        assert_eq!(history.update(before, Utc::now()).len(), 9);
        let after = parser::parse_text(
            r#"
            # TYPE duration histogram
            duration_bucket{le="1.0"} 1
            duration_bucket{le="+Inf"} 2
            duration_count 2
            # TYPE latency summary
            latency{quantile="0.50"} 1
            latency_sum 1
            latency_count 1
            "#,
        )
        .unwrap();
        let output = history.update(after, Utc::now());
        assert_eq!(output.len(), 5);
        let stale = &output[2..];
        assert!(stale.iter().any(|e| e.as_metric().tag_matches("le", "2")));
        assert!(stale.iter().any(|e| e.as_metric().name() == "duration_sum"));
        assert!(
            stale
                .iter()
                .any(|e| e.as_metric().tag_matches("job", "other"))
        );
        assert!(history.update(Vec::new(), Utc::now()).is_empty());
    }

    #[test]
    fn histogram_suppresses_only_the_matching_sum() {
        let mut history = ScrapeHistory::default();
        let now = Utc::now();
        let before = parser::parse_text(
            r#"
            duration_sum{job="a"} 1
            duration_sum{job="b",zone=""} 2
            "#,
        )
        .unwrap();
        assert_eq!(history.update(before, now).len(), 2);
        let after = parser::parse_text(
            r#"
            # TYPE duration histogram
            duration_bucket{job="a",zone="",le="+Inf"} 1
            duration_count{job="a",zone=""} 1
            duration_sum{job="a",zone=""} 1
            "#,
        )
        .unwrap();
        let output = history.update(after, now);
        assert_eq!(output.len(), 2);
        let marker = output[1].as_metric();
        assert_eq!(marker.name(), "duration_sum");
        assert!(marker.tag_matches("job", "b"));
        assert!(marker.tag_matches("zone", ""));
    }

    #[test]
    fn split_summary_suppresses_only_live_components_on_a_frozen_clock() {
        // The second summary group crosses midnight. The scalar marker must not.
        let now = DateTime::from_timestamp_millis(86_399_998).unwrap();
        let mut history = ScrapeHistory::default();
        let before = parser::parse_text("latency_count 1\nother 2\n").unwrap();
        assert_eq!(history.update(before, now).len(), 2);
        let summary = parser::parse_text(
            "# TYPE latency summary\nlatency_sum 2 1000\nlatency_count 1 1001\n",
        )
        .unwrap();
        let output = history.update(summary, now);
        assert_eq!(output.len(), 3);
        let millis = |event: &Event| event.as_metric().timestamp().unwrap().timestamp_millis();
        assert_eq!(millis(&output[0]), 86_399_999);
        assert_eq!(millis(&output[1]), 86_400_000);
        assert_eq!(output[2].as_metric().name(), "other");
        assert_eq!(millis(&output[2]), 86_399_999);
        let next = history.update(parser::parse_text("latency_count 2\n").unwrap(), now);
        assert_eq!(millis(&next[0]), 86_400_001);
    }

    #[test]
    fn aggregate_groups_stay_between_stale_markers_and_returning_scalars() {
        let now = DateTime::from_timestamp_millis(2000).unwrap();
        let earlier = now - chrono::Duration::seconds(1);
        let mut history = ScrapeHistory::default();
        let scalars = "latency_count 1\nduration_count 1\n";
        let before = parser::parse_text(scalars).unwrap();
        assert_eq!(history.update(before, now).len(), 2);
        let markers = history.update(Vec::new(), now);
        assert_eq!(markers.len(), 2);
        let millis = |event: &Event| event.as_metric().timestamp().unwrap().timestamp_millis();
        assert!(markers.iter().all(|event| millis(event) == 2001));

        let events = parser::parse_text(
            r#"
            # TYPE latency summary
            latency_sum 2 1000
            latency_count 1 1001
            # TYPE duration histogram
            duration_bucket{le="+Inf"} 1 1000
            duration_sum 2 1000
            duration_count 1 1001
            "#,
        )
        .unwrap();
        let output = history.update(events, earlier);
        for name in ["latency", "duration"] {
            let times = output
                .iter()
                .filter(|event| event.as_metric().name() == name)
                .map(millis)
                .collect::<Vec<_>>();
            assert_eq!(times, [2002, 2003], "{name}");
        }
        let returned = history.update(parser::parse_text(scalars).unwrap(), earlier);
        assert_eq!(returned.len(), 2);
        assert!(returned.iter().all(|event| millis(event) == 2004));
    }

    #[test]
    fn aggregates_use_scrape_time_during_transition_and_after_staleness() {
        let now = DateTime::from_timestamp_millis(2000).unwrap();
        for missing in [false, true] {
            let mut history = ScrapeHistory::default();
            let before =
                parser::parse_text("duration_count 1 1000\nlatency_count 1 1000\n").unwrap();
            assert_eq!(history.update(before, now).len(), 2);
            if missing {
                assert_eq!(history.update(Vec::new(), now).len(), 2);
            }
            let events = parser::parse_text(
                r#"
                # TYPE duration histogram
                duration_bucket{le="1"} 1 1500
                duration_bucket{le="+Inf"} 1 1500
                duration_sum 1 1500
                duration_count 1 1500
                # TYPE latency summary
                latency_sum 2 1500
                latency_count 1 1500
                "#,
            )
            .unwrap();
            let output = history.update(events, now);
            assert_eq!(output.len(), 2);
            let expected = now + chrono::Duration::milliseconds(if missing { 2 } else { 1 });
            for event in output {
                assert_eq!(event.as_metric().timestamp(), Some(expected));
            }
            assert!(history.update(Vec::new(), now).is_empty());
        }
    }

    #[tokio::test]
    async fn empty_static_scrapes_wait_for_shutdown() {
        let mut config = config_with(Vec::new(), Vec::new());
        config.send_stale_markers = true;
        let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
        let (out, _rx) = SourceSender::new_test();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        let mut source = config.build(cx).await.unwrap();
        assert!(futures::poll!(&mut source).is_pending());
        drop(trigger);
        source.await.unwrap();
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_in_flight_scrape() {
        use std::sync::Arc;

        use http::Response;
        use http_body_util::Full;
        use tokio::sync::Notify;

        use crate::test_util::http::spawn_blackhole_http_server;

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let base = spawn_blackhole_http_server({
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |_| {
                let release = Arc::clone(&release);
                started.notify_one();
                async move {
                    release.notified().await;
                    Ok(Response::new(Full::from("load 9\n")))
                }
            }
        })
        .await;
        let mut config = config_with(vec![base.to_string().into()], Vec::new());
        config.send_stale_markers = true;
        let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
        let (out, mut rx) = SourceSender::new_test();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        let mut source = config.build(cx).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = started.notified() => {}
                _ = &mut source => panic!("source exited before shutdown"),
            }
            drop(trigger);
            assert!(futures::poll!(&mut source).is_pending());
            release.notify_one();
            source.await.unwrap();
            assert_eq!(rx.next().await.unwrap().as_metric().name(), "load");
            assert!(rx.next().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn static_scrapes_mark_missing_and_failed_series_once() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use http::Response;
        use http_body_util::Full;

        use crate::test_util::http::spawn_blackhole_http_server;

        let requests = Arc::new(AtomicUsize::new(0));
        let base = spawn_blackhole_http_server(move |request: http::Request<_>| {
            let response = if request.uri().path() == "/steady" {
                Response::new(Full::from("load 9\n"))
            } else {
                match requests.fetch_add(1, Ordering::Relaxed) {
                    0 | 3 | 6 => Response::new(Full::from("load{instance=\"app\"} 1\n")),
                    1 | 2 => Response::new(Full::from("")),
                    4 | 5 => Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Full::from("unavailable"))
                        .unwrap(),
                    7 => Response::new(Full::from("load{\n")),
                    _ => Response::new(Full::from("load{instance=\"app\"} 2\n")),
                }
            };
            async move { Ok(response) }
        })
        .await;

        let mut config = config_with(
            vec![base.to_string().into(), format!("{base}steady").into()],
            Vec::new(),
        );
        config.interval = Duration::from_millis(20);
        config.send_stale_markers = true;
        config.instance_tag = Some("instance".into());
        config.endpoint_tag = Some("endpoint".into());
        let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
        let (out, mut rx) = SourceSender::new_test();
        let mut cx = SourceContext::new_test(out, None);
        cx.shutdown = shutdown;
        let task = tokio::spawn(config.build(cx).await.unwrap());
        let endpoint = base.to_string();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut count = 0;
            let mut steady = false;
            while count < 7 || !steady {
                let metric = rx.next().await.unwrap().into_metric();
                let MetricValue::Gauge { value } = metric.value() else {
                    panic!("expected a gauge");
                };
                if metric.tag_matches("endpoint", &endpoint) {
                    assert!(metric.tag_matches("exported_instance", "app"));
                    match count {
                        0 | 2 | 4 => assert_eq!(*value, 1.0),
                        1 | 3 | 5 => assert_eq!(value.to_bits(), 0x7ff0_0000_0000_0002),
                        _ => assert_eq!(*value, 2.0),
                    }
                    count += 1;
                } else {
                    assert_eq!(*value, 9.0);
                    steady = true;
                }
            }
        })
        .await
        .unwrap();
        drop(trigger);
        task.await.unwrap().unwrap();
        while let Some(event) = rx.next().await {
            assert!(matches!(
                event.as_metric().value(),
                MetricValue::Gauge { value } if value.is_finite()
            ));
        }
    }

    fn compilation_errors(config: PrometheusScrapeConfig) -> Vec<String> {
        let mut builder = config::Config::builder();
        builder.add_source("prometheus", config);
        builder.build().expect_err("config should be rejected")
    }

    #[test]
    fn rejects_endpoints_and_targets_together_during_config_compilation() {
        let errors = compilation_errors(config_with(
            vec!["http://localhost:9090/metrics".into()],
            vec![TargetConfig::Static {
                urls: vec!["http://localhost:9091/metrics".to_string()],
            }],
        ));
        assert!(errors.iter().any(|error| {
            error == "Source prometheus exactly one of `endpoints` or `targets` must be specified"
        }));
    }

    #[cfg(feature = "kubernetes")]
    #[test]
    fn rejects_multiple_kubernetes_groups_during_config_compilation() {
        let errors = compilation_errors(config_with(
            Vec::new(),
            vec![
                TargetConfig::Kubernetes(KubernetesScrapeConfig::default()),
                TargetConfig::Kubernetes(KubernetesScrapeConfig::default()),
            ],
        ));
        assert!(errors.iter().any(|error| {
            error == "Source prometheus only one Kubernetes target group is currently supported"
        }));
    }

    /// Loads and compiles a source with the given target options through the normal config
    /// loader, which also checks the config against the schema.
    fn load(targets: &str) -> std::result::Result<config::Config, Vec<String>> {
        let yaml = format!(
            "sources:\n  prom:\n    type: prometheus_scrape\n{targets}\
             sinks:\n  out:\n    type: prometheus_exporter\n    inputs: [prom]\n"
        );
        config::load_from_str(&yaml, config::Format::Yaml)
    }

    #[test]
    fn hosts_endpoints_and_targets_all_load() {
        for targets in [
            "    hosts: [http://localhost:9090/metrics]\n",
            "    endpoints: [http://localhost:9090/metrics]\n",
            "    targets: [{static: {urls: [http://localhost:9090/metrics]}}]\n",
            // Empty lists loaded before `targets` existed and still do.
            "    hosts: []\n",
            "    endpoints: []\n",
        ] {
            if let Err(errors) = load(targets) {
                panic!("`{targets}` should load: {errors:?}");
            }
        }
    }

    #[test]
    fn loader_rejects_missing_or_combined_targets() {
        // The schema requires one of the two options.
        let errors = load("").expect_err("a source without endpoints or targets");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("No matching oneOf variant")),
            "{errors:?}"
        );

        let errors = load(
            "    endpoints: [http://localhost:9090/metrics]\n    \
             targets: [{static: {urls: [http://localhost:9091/metrics]}}]\n",
        )
        .expect_err("a source with both endpoints and targets");
        assert!(
            errors.iter().any(|error| error
                == "Source prom exactly one of `endpoints` or `targets` must be specified"),
            "{errors:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_endpoints_load() {
        let targets =
            "    endpoints: [http://localhost:9090/metrics, {socket_path: /var/run/app.sock}]\n";
        if let Err(errors) = load(targets) {
            panic!("`{targets}` should load: {errors:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn loader_rejects_unknown_unix_socket_fields() {
        let errors =
            load("    endpoints: [{socket_path: /var/run/app.sock, metrics_pat: /federate}]\n")
                .expect_err("a misspelled `metrics_path`");
        assert!(
            errors.iter().any(|error| error
                .contains("data did not match any variant of untagged enum PrometheusEndpoint")),
            "{errors:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_endpoints_default_to_metrics_and_add_a_leading_slash() {
        let endpoints: Vec<PrometheusEndpoint> = serde_json::from_value(serde_json::json!([
            "http://localhost:9090/metrics",
            { "socket_path": "/var/run/app.sock" },
            { "socket_path": "/var/run/app.sock", "metrics_path": "api/metrics" },
        ]))
        .unwrap();
        let paths: Vec<_> = endpoints
            .iter()
            .map(|endpoint| endpoint.uri().unwrap().path().to_owned())
            .collect();
        assert_eq!(paths, ["/metrics", "/metrics", "/api/metrics"]);
    }

    // `hyperlocal::Uri::new` panics on a malformed path, so `uri()` builds the URI itself.
    #[cfg(unix)]
    #[test]
    fn malformed_unix_socket_metrics_path_is_an_error() {
        let endpoint: PrometheusEndpoint = serde_json::from_value(serde_json::json!(
            { "socket_path": "/var/run/app.sock", "metrics_path": "/bad path" }
        ))
        .unwrap();
        assert!(endpoint.uri().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_empty_unix_socket_path_during_config_compilation() {
        let errors = compilation_errors(config_with(
            vec![PrometheusEndpoint::Unix(UnixEndpoint {
                socket_path: PathBuf::new(),
                metrics_path: default_metrics_path(),
            })],
            Vec::new(),
        ));
        assert!(errors.iter().any(|error| {
            error == "Source prometheus the `socket_path` of an endpoint must not be empty"
        }));
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_tags_use_the_socket_path() {
        use vector_lib::event::{Metric, MetricKind, MetricValue};

        let builder = PrometheusScrapeBuilder {
            honor_labels: false,
            instance_tag: Some("instance".to_owned()),
            endpoint_tag: Some("endpoint".to_owned()),
        };
        let endpoint = PrometheusEndpoint::Unix(UnixEndpoint {
            socket_path: "/var/run/app.sock".into(),
            metrics_path: "/metrics".to_owned(),
        });
        let mut events = vec![Event::Metric(Metric::new(
            "up",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        ))];

        builder
            .build(&endpoint.uri().unwrap())
            .enrich_events(&mut events);

        let metric = events[0].as_metric();
        assert_eq!(
            metric.tag_value("instance").as_deref(),
            Some("/var/run/app.sock")
        );
        assert_eq!(
            metric.tag_value("endpoint").as_deref(),
            Some("unix:/var/run/app.sock:/metrics")
        );
    }

    #[cfg(feature = "kubernetes")]
    #[test]
    fn rejects_conflicting_kubernetes_tags_during_config_compilation() {
        let k8s_cfg: KubernetesScrapeConfig =
            serde_json::from_value(serde_json::json!({ "pod_label_tags": ["namespace"] })).unwrap();
        let errors = compilation_errors(config_with(
            Vec::new(),
            vec![TargetConfig::Kubernetes(k8s_cfg)],
        ));
        assert!(
            errors
                .iter()
                .any(|error| error.starts_with("Source prometheus ")
                    && error.contains("`pod_label_tags` entry `namespace`")),
            "{errors:?}"
        );
    }

    /// With `honor_labels` off, discovery tags handle conflicts like `instance_tag`: the scraped
    /// `namespace` moves to `exported_namespace`, replacing the value already there.
    #[cfg(feature = "kubernetes")]
    #[test]
    fn discovery_tags_follow_honor_labels_like_static_tags() {
        use vector_lib::event::{Metric, MetricKind, MetricValue};

        let builder = PrometheusScrapeBuilder {
            honor_labels: false,
            instance_tag: Some("instance".to_owned()),
            endpoint_tag: None,
        };
        let target = kubernetes_service_discovery::Target {
            uri: "http://10.0.0.1:9100/metrics".parse().unwrap(),
            instance: "10.0.0.1:9100".to_owned(),
            namespace: "monitoring".to_owned(),
            pod_name: "exporter-0".to_owned(),
            node_name: None,
            container_name: None,
            extra_tags: std::collections::BTreeMap::new(),
        };
        let mut metric = Metric::new(
            "up",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        metric.replace_tag("namespace".to_owned(), "app".to_owned());
        metric.replace_tag("exported_namespace".to_owned(), "old".to_owned());
        let mut events = vec![Event::Metric(metric)];

        builder.context_for(&target).enrich_events(&mut events);

        let metric = events[0].as_metric();
        assert_eq!(metric.tag_value("namespace").as_deref(), Some("monitoring"));
        assert_eq!(
            metric.tag_value("exported_namespace").as_deref(),
            Some("app")
        );
        assert_eq!(metric.tag_value("pod").as_deref(), Some("exporter-0"));
        assert_eq!(
            metric.tag_value("instance").as_deref(),
            Some("10.0.0.1:9100")
        );
    }
}

#[cfg(all(test, feature = "sinks-prometheus"))]
mod test {
    use std::convert::Infallible;

    use http::Response;
    use http_body_util::{BodyExt as _, Empty, Full};
    use hyper_util::{client::legacy::Client, rt::TokioExecutor};
    use similar_asserts::assert_eq;
    use tokio::time::{Duration, sleep};
    use vector_lib::event::Metric;
    use warp::Filter;

    use super::*;
    use crate::{
        config::{self, AcknowledgementsConfig},
        http::{ParameterValue, QueryParameterValue},
        sinks::prometheus::exporter::PrometheusExporterConfig,
        test_util::{
            addr::next_addr,
            components::{
                COMPONENT_ERROR_TAGS, HTTP_PULL_SOURCE_TAGS, run_and_assert_source_compliance,
                run_and_assert_source_error,
            },
            http::{SlowBody, spawn_blackhole_http_server, spawn_slow_body_http_server},
            start_topology, trace_init, wait_for_tcp,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<PrometheusScrapeConfig>();
    }

    #[tokio::test]
    async fn test_prometheus_sets_headers() {
        let (_guard, in_addr) = next_addr();

        let dummy_endpoint = warp::path!("metrics")
            .and(warp::header::exact("Accept", "application/openmetrics-text"))
            .and(warp::header::exact("X-My-Header", "custom-value"))
            .map(|| {
                r#"
                    promhttp_metric_handler_requests_total{endpoint="http://example.com", instance="localhost:9999", code="200"} 100 1612411516789
                    "#
            });

        tokio::spawn(warp::serve(dummy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![format!("http://{in_addr}/metrics").into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: true,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::from([
                (
                    "Accept".to_string(),
                    vec!["application/openmetrics-text".to_string()],
                ),
                ("X-My-Header".to_string(), vec!["custom-value".to_string()]),
            ]),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);
    }

    #[tokio::test]
    async fn test_prometheus_stalled_body_times_out_without_blocking_other_endpoints() {
        let stalled = spawn_slow_body_http_server(SlowBody::Stall).await;

        let (_guard, in_addr) = next_addr();
        let healthy_endpoint = warp::path!("metrics").map(|| {
            r#"
                promhttp_metric_handler_requests_total{code="200"} 100 1612411516789
                "#
        });
        tokio::spawn(warp::serve(healthy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![
                stalled.to_string().into(),
                format!("http://{in_addr}/metrics").into(),
            ],
            targets: Vec::new(),
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events =
            run_and_assert_source_error(config, Duration::from_secs(3), &COMPONENT_ERROR_TAGS)
                .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prometheus_unix_stalled_body_times_out_without_blocking_other_endpoints() {
        use crate::test_util::wait_for_unix_socket;
        use tempfile::tempdir;
        use tokio::net::UnixListener;

        let stalled = spawn_slow_body_http_server(SlowBody::Stall).await;

        let healthy_endpoint = warp::path!("metrics").map(|| {
            r#"
                promhttp_metric_handler_requests_total{code="200"} 100 1612411516789
                "#
        });

        // Clean up once dropped
        let dir = tempdir().unwrap();
        let addr = dir.path().join("stalled_body_blocks.sock");
        let listener = UnixListener::bind(&addr).unwrap();

        tokio::spawn(warp::serve(healthy_endpoint).incoming(listener).run());
        wait_for_unix_socket(addr.clone()).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![
                stalled.to_string().into(),
                sources::prometheus::scrape::PrometheusEndpoint::Unix(UnixEndpoint {
                    socket_path: addr.clone(),
                    metrics_path: "/metrics".to_string(),
                }),
            ],
            targets: Vec::new(),
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events =
            run_and_assert_source_error(config, Duration::from_secs(3), &COMPONENT_ERROR_TAGS)
                .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);
    }

    #[tokio::test]
    async fn test_prometheus_honor_labels() {
        let (_guard, in_addr) = next_addr();

        let dummy_endpoint = warp::path!("metrics").map(|| {
                r#"
                    promhttp_metric_handler_requests_total{endpoint="http://example.com", instance="localhost:9999", code="200"} 100 1612411516789
                    "#
        });

        tokio::spawn(warp::serve(dummy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![format!("http://{in_addr}/metrics").into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: true,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);

        let metrics: Vec<_> = events.into_iter().map(Event::into_metric).collect();

        for metric in metrics {
            assert_eq!(
                metric.tag_value("instance"),
                Some(String::from("localhost:9999"))
            );
            assert_eq!(
                metric.tag_value("endpoint"),
                Some(String::from("http://example.com"))
            );
            assert_eq!(metric.tag_value("exported_instance"), None,);
            assert_eq!(metric.tag_value("exported_endpoint"), None,);
        }
    }

    #[tokio::test]
    async fn test_prometheus_do_not_honor_labels() {
        let (_guard, in_addr) = next_addr();

        let dummy_endpoint = warp::path!("metrics").map(|| {
                r#"
                    promhttp_metric_handler_requests_total{endpoint="http://example.com", instance="localhost:9999", code="200"} 100 1612411516789
                "#
        });

        tokio::spawn(warp::serve(dummy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![format!("http://{in_addr}/metrics").into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);

        let metrics: Vec<_> = events.into_iter().map(Event::into_metric).collect();

        for metric in metrics {
            assert_eq!(
                metric.tag_value("instance"),
                Some(format!("{}:{}", in_addr.ip(), in_addr.port()))
            );
            assert_eq!(
                metric.tag_value("endpoint"),
                Some(format!(
                    "http://{}:{}/metrics",
                    in_addr.ip(),
                    in_addr.port()
                ))
            );
            assert_eq!(
                metric.tag_value("exported_instance"),
                Some(String::from("localhost:9999"))
            );
            assert_eq!(
                metric.tag_value("exported_endpoint"),
                Some(String::from("http://example.com"))
            );
        }
    }

    /// According to the [spec](https://github.com/OpenObservability/OpenMetrics/blob/main/specification/OpenMetrics.md?plain=1#L115)
    /// > Label names MUST be unique within a LabelSet.
    /// Prometheus itself will reject the metric with an error. Largely to remain backward compatible with older versions of Vector,
    /// we accept the metric, but take the last label in the list.
    #[tokio::test]
    async fn test_prometheus_duplicate_tags() {
        let (_guard, in_addr) = next_addr();

        let dummy_endpoint = warp::path!("metrics").map(|| {
            r#"
                    metric_label{code="200",code="success"} 100 1612411516789
            "#
        });

        tokio::spawn(warp::serve(dummy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![format!("http://{in_addr}/metrics").into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: true,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);

        let metrics: Vec<Metric> = events.into_iter().map(Event::into_metric).collect();
        let metric = &metrics[0];

        assert_eq!(metric.name(), "metric_label");

        let code_tag = metric
            .tags()
            .unwrap()
            .iter_all()
            .filter(|(name, _value)| *name == "code")
            .map(|(_name, value)| value)
            .collect::<Vec<_>>();

        assert_eq!(1, code_tag.len());
        assert_eq!("success", code_tag[0].unwrap());
    }

    #[tokio::test]
    async fn test_prometheus_request_query() {
        let (_guard, in_addr) = next_addr();

        let dummy_endpoint = warp::path!("metrics").and(warp::query::raw()).map(|query| {
            format!(
                r#"
                    promhttp_metric_handler_requests_total{{query="{query}"}} 100 1612411516789
                "#
            )
        });

        tokio::spawn(warp::serve(dummy_endpoint).run(in_addr));
        wait_for_tcp(in_addr).await;

        let config = PrometheusScrapeConfig {
            endpoints: vec![format!("http://{in_addr}/metrics?key1=val1").into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: default_timeout(),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::from([
                (
                    "key1".to_string(),
                    QueryParameterValue::MultiParams(vec![ParameterValue::String(
                        "val2".to_string(),
                    )]),
                ),
                (
                    "key2".to_string(),
                    QueryParameterValue::MultiParams(vec![
                        ParameterValue::String("val1".to_string()),
                        ParameterValue::String("val2".to_string()),
                    ]),
                ),
            ]),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);

        let metrics: Vec<_> = events.into_iter().map(Event::into_metric).collect();

        let expected = HashMap::from([
            (
                "key1".to_string(),
                vec!["val1".to_string(), "val2".to_string()],
            ),
            (
                "key2".to_string(),
                vec!["val1".to_string(), "val2".to_string()],
            ),
        ]);

        for metric in metrics {
            let query = metric.tag_value("query").expect("query must be tagged");
            let mut got: HashMap<String, Vec<String>> = HashMap::new();
            for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                got.entry(k.to_string()).or_default().push(v.to_string());
            }
            for v in got.values_mut() {
                v.sort();
            }
            assert_eq!(got, expected);
        }
    }

    // Intentionally not using assert_source_compliance here because this is a round-trip test which
    // means source and sink will both emit `EventsSent` , triggering multi-emission check.
    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[tokio::test]
    async fn test_prometheus_routing() {
        trace_init();
        let (_out_guard, out_addr) = next_addr();

        let in_uri = spawn_blackhole_http_server(|_| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                r#"
                    # HELP promhttp_metric_handler_requests_total Total number of scrapes by HTTP status code.
                    # TYPE promhttp_metric_handler_requests_total counter
                    promhttp_metric_handler_requests_total{code="200"} 100 1612411516789
                    promhttp_metric_handler_requests_total{code="404"} 7 1612411516789
                    prometheus_remote_storage_samples_in_total 57011636 1612411516789
                    # A histogram, which has a pretty complex representation in the text format:
                    # HELP http_request_duration_seconds A histogram of the request duration.
                    # TYPE http_request_duration_seconds histogram
                    http_request_duration_seconds_bucket{le="0.05"} 24054 1612411516789
                    http_request_duration_seconds_bucket{le="0.1"} 33444 1612411516789
                    http_request_duration_seconds_bucket{le="0.2"} 100392 1612411516789
                    http_request_duration_seconds_bucket{le="0.5"} 129389 1612411516789
                    http_request_duration_seconds_bucket{le="1"} 133988 1612411516789
                    http_request_duration_seconds_bucket{le="+Inf"} 144320 1612411516789
                    http_request_duration_seconds_sum 53423 1612411516789
                    http_request_duration_seconds_count 144320 1612411516789
                    # Finally a summary, which has a complex representation, too:
                    # HELP rpc_duration_seconds A summary of the RPC duration in seconds.
                    # TYPE rpc_duration_seconds summary
                    rpc_duration_seconds{code="200",quantile="0.01"} 3102 1612411516789
                    rpc_duration_seconds{code="200",quantile="0.05"} 3272 1612411516789
                    rpc_duration_seconds{code="200",quantile="0.5"} 4773 1612411516789
                    rpc_duration_seconds{code="200",quantile="0.9"} 9001 1612411516789
                    rpc_duration_seconds{code="200",quantile="0.99"} 76656 1612411516789
                    rpc_duration_seconds_sum{code="200"} 1.7560473e+07 1612411516789
                    rpc_duration_seconds_count{code="200"} 2693 1612411516789
                    "#
                .as_bytes(),
            ))))
        })
        .await;
        let in_addr = in_uri.authority().unwrap();

        let mut config = config::Config::builder();
        config.add_source(
            "in",
            PrometheusScrapeConfig {
                endpoints: vec![format!("http://{in_addr}").into()],
                targets: vec![],
                instance_tag: None,
                endpoint_tag: None,
                honor_labels: false,
                send_stale_markers: false,
                query: HashMap::new(),
                headers: HashMap::new(),
                interval: Duration::from_secs(1),
                timeout: default_timeout(),
                tls: None,
                auth: None,
            },
        );
        config.add_sink(
            "out",
            &["in"],
            PrometheusExporterConfig {
                address: out_addr,
                auth: None,
                tls: None,
                default_namespace: Some("vector".into()),
                buckets: vec![1.0, 2.0, 4.0],
                quantiles: vec![],
                distributions_as_summaries: false,
                flush_period_secs: Duration::from_secs(3),
                suppress_timestamp: false,
                acknowledgements: AcknowledgementsConfig::default(),
            },
        );

        let (topology, _) = start_topology(config.build().unwrap(), false).await;
        sleep(Duration::from_secs(1)).await;

        let response = Client::builder(TokioExecutor::new())
            .build_http::<Empty<Bytes>>()
            .get(format!("http://{out_addr}/metrics").parse().unwrap())
            .await
            .unwrap();

        assert!(response.status().is_success());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let lines = std::str::from_utf8(&body)
            .unwrap()
            .lines()
            .collect::<Vec<_>>();

        assert_eq!(
            lines,
            vec![
                "# HELP vector_http_request_duration_seconds http_request_duration_seconds",
                "# TYPE vector_http_request_duration_seconds histogram",
                "vector_http_request_duration_seconds_bucket{le=\"0.05\"} 24054 1612411516789",
                "vector_http_request_duration_seconds_bucket{le=\"0.1\"} 33444 1612411516789",
                "vector_http_request_duration_seconds_bucket{le=\"0.2\"} 100392 1612411516789",
                "vector_http_request_duration_seconds_bucket{le=\"0.5\"} 129389 1612411516789",
                "vector_http_request_duration_seconds_bucket{le=\"1\"} 133988 1612411516789",
                "vector_http_request_duration_seconds_bucket{le=\"+Inf\"} 144320 1612411516789",
                "vector_http_request_duration_seconds_sum 53423 1612411516789",
                "vector_http_request_duration_seconds_count 144320 1612411516789",
                "# HELP vector_prometheus_remote_storage_samples_in_total prometheus_remote_storage_samples_in_total",
                "# TYPE vector_prometheus_remote_storage_samples_in_total gauge",
                "vector_prometheus_remote_storage_samples_in_total 57011636 1612411516789",
                "# HELP vector_promhttp_metric_handler_requests_total promhttp_metric_handler_requests_total",
                "# TYPE vector_promhttp_metric_handler_requests_total counter",
                "vector_promhttp_metric_handler_requests_total{code=\"200\"} 100 1612411516789",
                "vector_promhttp_metric_handler_requests_total{code=\"404\"} 7 1612411516789",
                "# HELP vector_rpc_duration_seconds rpc_duration_seconds",
                "# TYPE vector_rpc_duration_seconds summary",
                "vector_rpc_duration_seconds{code=\"200\",quantile=\"0.01\"} 3102 1612411516789",
                "vector_rpc_duration_seconds{code=\"200\",quantile=\"0.05\"} 3272 1612411516789",
                "vector_rpc_duration_seconds{code=\"200\",quantile=\"0.5\"} 4773 1612411516789",
                "vector_rpc_duration_seconds{code=\"200\",quantile=\"0.9\"} 9001 1612411516789",
                "vector_rpc_duration_seconds{code=\"200\",quantile=\"0.99\"} 76656 1612411516789",
                "vector_rpc_duration_seconds_sum{code=\"200\"} 17560473 1612411516789",
                "vector_rpc_duration_seconds_count{code=\"200\"} 2693 1612411516789",
            ],
        );

        topology.stop().await;
    }
}

#[cfg(all(test, feature = "prometheus-integration-tests"))]
mod integration_tests {
    use tokio::time::Duration;

    use super::*;
    use crate::{
        event::{MetricKind, MetricValue},
        test_util::components::{HTTP_PULL_SOURCE_TAGS, run_and_assert_source_compliance},
    };

    #[tokio::test]
    async fn scrapes_metrics() {
        let config = PrometheusScrapeConfig {
            endpoints: vec!["http://prometheus:9090/metrics".into()],
            targets: vec![],
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
            instance_tag: Some("instance".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            honor_labels: false,
            send_stale_markers: false,
            query: HashMap::new(),
            headers: HashMap::new(),
            auth: None,
            tls: None,
        };

        let events = run_and_assert_source_compliance(
            config,
            Duration::from_secs(3),
            &HTTP_PULL_SOURCE_TAGS,
        )
        .await;
        assert_ne!(events, [] as [vector_lib::event::Event; 0]);

        let metrics: Vec<_> = events.into_iter().map(Event::into_metric).collect();

        let find_metric = |name: &str| {
            metrics
                .iter()
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("Missing metric {name:?}"))
        };

        // Sample some well-known metrics
        let build = find_metric("prometheus_build_info");
        assert!(matches!(build.kind(), MetricKind::Absolute));
        assert!(matches!(build.value(), &MetricValue::Gauge { .. }));
        assert!(build.tags().unwrap().contains_key("branch"));
        assert!(build.tags().unwrap().contains_key("version"));
        assert_eq!(
            build.tag_value("instance"),
            Some("prometheus:9090".to_string())
        );
        assert_eq!(
            build.tag_value("endpoint"),
            Some("http://prometheus:9090/metrics".to_string())
        );

        let queries = find_metric("prometheus_engine_queries");
        assert!(matches!(queries.kind(), MetricKind::Absolute));
        assert!(matches!(queries.value(), &MetricValue::Gauge { .. }));
        assert_eq!(
            queries.tag_value("instance"),
            Some("prometheus:9090".to_string())
        );
        assert_eq!(
            queries.tag_value("endpoint"),
            Some("http://prometheus:9090/metrics".to_string())
        );

        let go_info = find_metric("go_info");
        assert!(matches!(go_info.kind(), MetricKind::Absolute));
        assert!(matches!(go_info.value(), &MetricValue::Gauge { .. }));
        assert!(go_info.tags().unwrap().contains_key("version"));
        assert_eq!(
            go_info.tag_value("instance"),
            Some("prometheus:9090".to_string())
        );
        assert_eq!(
            go_info.tag_value("endpoint"),
            Some("http://prometheus:9090/metrics".to_string())
        );
    }
}

#[cfg(all(test, feature = "kubernetes"))]
mod kubernetes_tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    use http::Response;
    use http_body_util::Full;
    use k8s_openapi::{
        api::core::v1::{Pod, PodSpec, PodStatus},
        apimachinery::pkg::apis::meta::v1::ObjectMeta,
    };
    use kube::runtime::{reflector, watcher};
    use tokio::time::sleep;

    use super::*;
    use crate::{
        SourceSender,
        config::ProxyConfig,
        http::{ParameterValue, QueryParameterValue},
        test_util::http::spawn_blackhole_http_server,
        tls::MaybeTlsSettings,
    };

    const INTERVAL: Duration = Duration::from_millis(50);

    fn pod(name: &str, path: &str, port: u16) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some(name.to_owned()),
                namespace: Some("ns".to_owned()),
                annotations: Some(BTreeMap::from([
                    ("prometheus.io/scrape".to_owned(), "true".to_owned()),
                    ("prometheus.io/port".to_owned(), port.to_string()),
                    ("prometheus.io/path".to_owned(), path.to_owned()),
                ])),
                ..ObjectMeta::default()
            },
            spec: Some(PodSpec::default()),
            status: Some(PodStatus {
                pod_ip: Some("127.0.0.1".to_owned()),
                ..PodStatus::default()
            }),
        }
    }

    /// Waits until the server has seen a request for every path in `expected`, then clears the
    /// record and checks that the next few ticks only hit those paths.
    async fn assert_scraped_paths(requests: &Mutex<Vec<String>>, expected: &[&str]) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let seen = requests.lock().unwrap().clone();
                if expected
                    .iter()
                    .all(|path| seen.iter().any(|request| request.starts_with(path)))
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected requests for {expected:?}"));

        requests.lock().unwrap().clear();
        sleep(INTERVAL * 4).await;
        let seen = requests.lock().unwrap().clone();
        assert!(
            !seen.is_empty()
                && seen
                    .iter()
                    .all(|request| expected.iter().any(|path| request.starts_with(path))),
            "expected only {expected:?}, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn discovered_pods_are_scraped_as_they_change() {
        // The server records the path, query, `x-test` header, and `Authorization` header of every
        // request.
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let base = spawn_blackhole_http_server(move |request: http::Request<_>| {
            let recorded = Arc::clone(&recorded);
            async move {
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned()
                };
                let line = format!(
                    "{} {} {}",
                    request.uri(),
                    header("x-test"),
                    header("authorization")
                );
                recorded.lock().unwrap().push(line);
                Ok(Response::new(Full::from("up 1\n")))
            }
        })
        .await;
        let port = base.port_u16().unwrap();

        let mut writer = reflector::store::Writer::<Pod>::default();
        let discovery = kubernetes_service_discovery::PodDiscovery::from_stores(
            vec![writer.as_reader()],
            &KubernetesScrapeConfig::default(),
        );
        writer.apply_watcher_event(&watcher::Event::Init);
        writer.apply_watcher_event(&watcher::Event::InitApply(pod("a", "/a", port)));
        writer.apply_watcher_event(&watcher::Event::InitDone);

        let builder = PrometheusScrapeBuilder {
            honor_labels: false,
            instance_tag: None,
            endpoint_tag: None,
        };
        let query = HashMap::from([(
            "key".to_owned(),
            QueryParameterValue::SingleParam(ParameterValue::String("value".to_owned())),
        )]);
        let mut headers = HeaderMap::new();
        headers.insert("x-test", HeaderValue::from_static("yes"));
        let options = RequestOptions {
            client: HttpClient::new(MaybeTlsSettings::Raw(()), &ProxyConfig::default()).unwrap(),
            method: HttpMethod::Get,
            timeout: Duration::from_secs(1),
            headers,
            content_type: "text/plain".to_owned(),
            auth: Some(Auth::Bearer {
                token: "secret".to_owned().into(),
            }),
        };
        let (out, rx) = SourceSender::new_test();
        let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
        let scrape = tokio::spawn(async move {
            let requests = discovered_requests(&discovery, &builder, &query, INTERVAL, shutdown);
            run(requests, options, out).await
        });
        // Keep reading events so the source never blocks on a full output.
        let drain = tokio::spawn(rx.for_each(|_| async {}));

        // The source query, headers, and auth apply to discovered targets too.
        assert_scraped_paths(&requests, &["/a?key=value yes Bearer secret"]).await;

        // An update changes the target.
        writer.apply_watcher_event(&watcher::Event::Apply(pod("a", "/b", port)));
        assert_scraped_paths(&requests, &["/b?"]).await;

        // A new Pod is picked up on a later tick.
        writer.apply_watcher_event(&watcher::Event::Apply(pod("c", "/c", port)));
        assert_scraped_paths(&requests, &["/b?", "/c?"]).await;

        // A deleted Pod gets no new requests.
        writer.apply_watcher_event(&watcher::Event::Delete(pod("a", "/b", port)));
        assert_scraped_paths(&requests, &["/c?"]).await;

        // A re-list, as after a watcher reconnects, leaves no stale targets behind.
        writer.apply_watcher_event(&watcher::Event::Init);
        writer.apply_watcher_event(&watcher::Event::InitApply(pod("d", "/d", port)));
        writer.apply_watcher_event(&watcher::Event::InitDone);
        assert_scraped_paths(&requests, &["/d?"]).await;

        drop(trigger);
        tokio::time::timeout(Duration::from_secs(5), scrape)
            .await
            .expect("shutdown should stop the scrape loop")
            .unwrap()
            .unwrap();
        drain.await.unwrap();
    }
}
