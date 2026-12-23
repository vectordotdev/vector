use std::{
    convert::Infallible,
    hash::Hash,
    mem::{Discriminant, discriminant},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, RwLock},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use vector_lib::internal_event::{emit, register};

use async_trait::async_trait;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt, future, stream::BoxStream};
use http::{
    Method, Request, Response, StatusCode,
    header::{self, HeaderValue},
};
use http_body_util::Full;
use indexmap::{Equivalent, IndexMap};
use serde_with::serde_as;
use stream_cancel::{Trigger, Tripwire};
use tokio::sync::oneshot;
use tower::ServiceBuilder;
use tower_http::compression::CompressionLayer;
use tracing::{Instrument, Span};
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    configurable::configurable_component,
    internal_event::{
        ByteSize, BytesSent, CountByteSize, EventsSent, InternalEventHandle as _, Output, Protocol,
        Registered,
    },
    sink::SinkError,
};

use super::collector::{MetricCollector, StringCollector, metric_identifiers_have_no_line_breaks};
use crate::{
    config::{
        AcknowledgementsConfig, GenerateConfig, Input, Resource, SinkConfig, SinkContext,
        ValidatedSink,
    },
    event::{
        EventArray, EventContainer, EventStatus, Finalizable,
        metric::{
            Bucket, Metric, MetricData, MetricKind, MetricSeries, MetricTime, MetricValue, Quantile,
        },
    },
    http::{Auth, build_http_trace_layer, serve},
    internal_events::PrometheusInvalidMetricError,
    sinks::{
        Healthcheck, VectorSink,
        util::{StreamSink, statistic::validate_quantiles},
    },
    tls::{MaybeTlsSettings, TlsEnableableConfig},
};

const LOCK_FAILED: &str = "Prometheus exporter data lock is poisoned";
const MAX_BATCH_EVENTS: usize = 1024;

fn agg_histogram_discriminant() -> Discriminant<MetricValue> {
    discriminant(&MetricValue::AggregatedHistogram {
        buckets: Vec::new(),
        count: 0,
        sum: None,
    })
}

/// Configuration for the `prometheus_exporter` sink.
#[serde_as]
#[configurable_component(sink(
    "prometheus_exporter",
    "Expose metric events on a Prometheus compatible endpoint."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct PrometheusExporterConfig {
    /// The default namespace for any metrics sent.
    ///
    /// This namespace is only used if a metric has no existing namespace. When a namespace is
    /// present, it is used as a prefix to the metric name, and separated with an underscore (`_`).
    ///
    /// It should follow the Prometheus [naming conventions][prom_naming_docs].
    ///
    /// [prom_naming_docs]: https://prometheus.io/docs/practices/naming/#metric-names
    #[serde(alias = "namespace")]
    pub default_namespace: Option<String>,

    /// The address to expose for scraping.
    ///
    /// The metrics are exposed at the typical Prometheus exporter path, `/metrics`.
    #[serde(default = "default_address")]
    #[configurable(metadata(docs::examples = "192.160.0.10:9598"))]
    pub address: SocketAddr,

    pub auth: Option<Auth>,

    pub tls: Option<TlsEnableableConfig>,

    /// Default buckets to use for aggregating [distribution][dist_metric_docs] metrics into histograms.
    ///
    /// [dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
    #[serde(default = "super::default_histogram_buckets")]
    pub buckets: Vec<f64>,

    /// Quantiles to use for aggregating [distribution][dist_metric_docs] metrics into a summary.
    ///
    /// [dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
    #[serde(default = "super::default_summary_quantiles")]
    pub quantiles: Vec<f64>,

    /// Whether or not to render [distributions][dist_metric_docs] as an [aggregated histogram][prom_agg_hist_docs] or  [aggregated summary][prom_agg_summ_docs].
    ///
    /// While distributions as a lossless way to represent a set of samples for a
    /// metric is supported, Prometheus clients (the application being scraped, which is this sink) must
    /// aggregate locally into either an aggregated histogram or aggregated summary.
    ///
    /// [dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
    /// [prom_agg_hist_docs]: https://prometheus.io/docs/concepts/metric_types/#histogram
    /// [prom_agg_summ_docs]: https://prometheus.io/docs/concepts/metric_types/#summary
    #[serde(default = "default_distributions_as_summaries")]
    pub distributions_as_summaries: bool,

    /// The interval, in seconds, on which metrics are flushed.
    ///
    /// On the flush interval, if a metric has not been seen since the last flush interval, it is
    /// considered expired and is removed.
    ///
    /// Be sure to configure this value higher than your client’s scrape interval.
    ///
    /// Set to `0` to disable expiration entirely. Metrics will then accumulate for as long as the
    /// sink runs, which can result in unbounded memory growth if metric series cardinality is
    /// unbounded.
    #[serde(default = "default_flush_period_secs")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[configurable(metadata(docs::human_name = "Flush Interval"))]
    pub flush_period_secs: Duration,

    /// Suppresses timestamps on the Prometheus output.
    ///
    /// This can sometimes be useful when the source of metrics leads to their timestamps being too
    /// far in the past for Prometheus to allow them, such as when aggregating metrics over long
    /// time periods, or when replaying old metrics from a disk buffer.
    #[serde(default)]
    pub suppress_timestamp: bool,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,
}

impl Default for PrometheusExporterConfig {
    fn default() -> Self {
        Self {
            default_namespace: None,
            address: default_address(),
            auth: None,
            tls: None,
            buckets: super::default_histogram_buckets(),
            quantiles: super::default_summary_quantiles(),
            distributions_as_summaries: default_distributions_as_summaries(),
            flush_period_secs: default_flush_period_secs(),
            suppress_timestamp: default_suppress_timestamp(),
            acknowledgements: AcknowledgementsConfig::default(),
        }
    }
}

const fn default_address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9598)
}

const fn default_distributions_as_summaries() -> bool {
    false
}

const fn default_flush_period_secs() -> Duration {
    Duration::from_mins(1)
}

const fn default_suppress_timestamp() -> bool {
    false
}

impl GenerateConfig for PrometheusExporterConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self::default()).unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "prometheus_exporter")]
impl SinkConfig for PrometheusExporterConfig {
    fn input(&self) -> Input {
        Input::metric()
    }

    fn resources(&self) -> Vec<Resource> {
        vec![Resource::tcp(self.address)]
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[async_trait::async_trait]
impl ValidatedSink for PrometheusExporterConfig {
    type Validated = ();

    fn validate(&self) -> crate::Result<()> {
        validate_quantiles(&self.quantiles)?;

        Ok(())
    }

    async fn build(
        &self,
        _validated: &(),
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        if self.flush_period_secs.is_zero() {
            warn!(
                "Disabling `flush_period_secs` (setting it to `0`) disables metric expiration, \
                 which can result in unbounded memory growth if metric series cardinality is \
                 unbounded."
            );
        }

        let sink = PrometheusExporter::new(self.clone());
        let healthcheck = future::ok(()).boxed();

        Ok((VectorSink::Stream(Box::new(sink)), healthcheck))
    }
}

struct PrometheusExporter {
    /// Shutdown trigger of the running HTTP server, and a receiver that completes when the server
    /// closes its listener.
    server: Option<(Trigger, oneshot::Receiver<()>)>,
    config: PrometheusExporterConfig,
    metrics: Arc<RwLock<IndexMap<MetricRef, (Metric, MetricMetadata)>>>,
    #[cfg(test)]
    cutoff_captured: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    before_convert_distribution: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    on_record_histogram: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    clock: Option<Arc<dyn Fn() -> Instant + Send + Sync>>,
}

/// Accept stream that drops `_closed` after it closes its listener.
struct NotifyOnClose<S> {
    // Rust drops fields in declaration order, so the listener is closed before `_closed` is dropped.
    incoming: S,
    _closed: oneshot::Sender<()>,
}

impl<S: Stream + Unpin> Stream for NotifyOnClose<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        self.incoming.poll_next_unpin(cx)
    }
}

/// Expiration metadata for a metric.
#[derive(Clone, Copy, Debug)]
struct MetricMetadata {
    expiration_window: Duration,
    expires_at: Instant,
}

impl MetricMetadata {
    fn new_at(now: Instant, expiration_window: Duration) -> Self {
        Self {
            expiration_window,
            expires_at: now + expiration_window,
        }
    }

    /// Resets the expiration deadline.
    fn refresh_at(&mut self, now: Instant) {
        self.expires_at = now + self.expiration_window;
    }

    /// Whether or not the referenced metric has expired yet.
    ///
    /// A zero expiration window means expiration is disabled, so the metric never expires.
    fn has_expired(&self, now: Instant) -> bool {
        !self.expiration_window.is_zero() && now >= self.expires_at
    }
}

// Composite identifier that uniquely represents a metric.
//
// Instead of simply working off of the name (series) alone, we include the metric kind as well as
// the type (counter, gauge, etc) and any subtype information like histogram buckets.
//
// Specifically, though, we do _not_ include the actual metric value.  This type is used
// specifically to look up the entry in a map for a metric in the sense of "get the metric whose
// name is X and type is Y and has these tags".
#[derive(Clone, Debug)]
struct MetricRef {
    series: MetricSeries,
    value: Discriminant<MetricValue>,
    bounds: Option<Vec<f64>>,
}

impl MetricRef {
    /// Creates a `MetricRef` based on the given `Metric`.
    fn from_metric(metric: &Metric) -> Self {
        // Either the buckets for an aggregated histogram, or the quantiles for an aggregated summary.
        let bounds = match metric.value() {
            MetricValue::AggregatedHistogram { buckets, .. } => {
                Some(buckets.iter().map(|b| b.upper_limit).collect())
            }
            MetricValue::AggregatedSummary { quantiles, .. } => {
                Some(quantiles.iter().map(|q| q.quantile).collect())
            }
            _ => None,
        };

        Self {
            series: metric.series().clone(),
            value: discriminant(metric.value()),
            bounds,
        }
    }
}

impl PartialEq for MetricRef {
    fn eq(&self, other: &Self) -> bool {
        self.series == other.series && self.value == other.value && self.bounds == other.bounds
    }
}

impl Eq for MetricRef {}

impl Hash for MetricRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.series.hash(state);
        self.value.hash(state);
        if let Some(bounds) = &self.bounds {
            for bound in bounds {
                bound.to_bits().hash(state);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MetricBounds<'a> {
    None,
    Histogram(&'a [Bucket]),
    Summary(&'a [Quantile]),
    Slice(&'a [f64]),
}

struct MetricLookup<'a> {
    series: &'a MetricSeries,
    value: Discriminant<MetricValue>,
    bounds: MetricBounds<'a>,
}

impl<'a> MetricLookup<'a> {
    fn from_metric(metric: &'a Metric) -> Self {
        let bounds = match metric.value() {
            MetricValue::AggregatedHistogram { buckets, .. } => MetricBounds::Histogram(buckets),
            MetricValue::AggregatedSummary { quantiles, .. } => MetricBounds::Summary(quantiles),
            _ => MetricBounds::None,
        };
        Self {
            series: metric.series(),
            value: discriminant(metric.value()),
            bounds,
        }
    }
}

impl Hash for MetricLookup<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.series.hash(state);
        self.value.hash(state);
        match self.bounds {
            MetricBounds::None => {}
            MetricBounds::Histogram(buckets) => {
                for bucket in buckets {
                    bucket.upper_limit.to_bits().hash(state);
                }
            }
            MetricBounds::Summary(quantiles) => {
                for quantile in quantiles {
                    quantile.quantile.to_bits().hash(state);
                }
            }
            MetricBounds::Slice(bounds) => {
                for bound in bounds {
                    bound.to_bits().hash(state);
                }
            }
        }
    }
}

impl Equivalent<MetricRef> for MetricLookup<'_> {
    fn equivalent(&self, key: &MetricRef) -> bool {
        self.series == &key.series
            && self.value == key.value
            && match (self.bounds, key.bounds.as_deref()) {
                (MetricBounds::None, None) => true,
                (MetricBounds::Histogram(b), Some(o)) => {
                    b.len() == o.len() && b.iter().zip(o).all(|(x, y)| x.upper_limit == *y)
                }
                (MetricBounds::Summary(q), Some(o)) => {
                    q.len() == o.len() && q.iter().zip(o).all(|(x, y)| x.quantile == *y)
                }
                (MetricBounds::Slice(s), Some(o)) => s == o,
                _ => false,
            }
    }
}

fn authorized<T>(req: &Request<T>, auth: Option<&Auth>) -> bool {
    if let Some(auth) = auth {
        let headers = req.headers();
        if let Some(auth_header) = headers.get(header::AUTHORIZATION) {
            let encoded_credentials = match auth {
                Auth::Basic { user, password } => Some(HeaderValue::from_str(
                    format!(
                        "Basic {}",
                        BASE64_STANDARD.encode(format!("{user}:{}", password.inner()))
                    )
                    .as_str(),
                )),
                Auth::Bearer { token } => Some(HeaderValue::from_str(
                    format!("Bearer {}", token.inner()).as_str(),
                )),
                Auth::Custom { value } => Some(HeaderValue::from_str(value)),
                #[cfg(feature = "aws-core")]
                _ => None,
            };

            if let Some(Ok(encoded_credentials)) = encoded_credentials
                && auth_header == encoded_credentials
            {
                return true;
            }
        }
    } else {
        return true;
    }

    false
}

#[derive(Clone)]
struct Handler {
    auth: Option<Auth>,
    default_namespace: Option<String>,
    buckets: Box<[f64]>,
    quantiles: Box<[f64]>,
    bytes_sent: Registered<BytesSent>,
    events_sent: Registered<EventsSent>,
}

impl Handler {
    fn handle<T>(
        &self,
        req: &Request<T>,
        metrics: &RwLock<IndexMap<MetricRef, (Metric, MetricMetadata)>>,
    ) -> Response<Full<Bytes>> {
        let mut response = Response::new(Full::default());

        match (
            authorized(req, self.auth.as_ref()),
            req.method(),
            req.uri().path(),
        ) {
            (false, _, _) => {
                *response.status_mut() = StatusCode::UNAUTHORIZED;
                response.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic, Bearer"),
                );
            }

            (true, &Method::GET, "/metrics") => {
                let metrics = metrics.read().expect(LOCK_FAILED);

                let count = metrics.len();
                let byte_size = metrics
                    .iter()
                    .map(|(_, (metric, _))| metric.estimated_json_encoded_size_of())
                    .sum();

                let mut collector = StringCollector::new();

                for (_, (metric, _)) in metrics.iter() {
                    collector.encode_metric(
                        self.default_namespace.as_deref(),
                        &self.buckets,
                        &self.quantiles,
                        metric,
                    );
                }

                drop(metrics);

                let body = collector.finish();
                let body_size = body.size_of();

                *response.body_mut() = body.into();

                response.headers_mut().insert(
                    "Content-Type",
                    HeaderValue::from_static("text/plain; version=0.0.4"),
                );

                self.events_sent.emit(CountByteSize(count, byte_size));
                self.bytes_sent.emit(ByteSize(body_size));
            }

            (true, _, _) => {
                *response.status_mut() = StatusCode::NOT_FOUND;
            }
        }

        response
    }
}

impl PrometheusExporter {
    fn new(config: PrometheusExporterConfig) -> Self {
        Self {
            server: None,
            config,
            metrics: Arc::new(RwLock::new(IndexMap::new())),
            #[cfg(test)]
            cutoff_captured: None,
            #[cfg(test)]
            before_convert_distribution: None,
            #[cfg(test)]
            on_record_histogram: None,
            #[cfg(test)]
            clock: None,
        }
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock();
        }
        Instant::now()
    }

    async fn start_server_if_needed(&mut self) -> crate::Result<()> {
        if self.server.is_some() {
            return Ok(());
        }

        let handler = Handler {
            bytes_sent: register(BytesSent::from(Protocol::HTTP)),
            events_sent: register(EventsSent::from(Output(None))),
            default_namespace: self.config.default_namespace.clone(),
            buckets: self.config.buckets.clone().into(),
            quantiles: self.config.quantiles.clone().into(),
            auth: self.config.auth.clone(),
        };

        let span = Span::current();
        let metrics = Arc::clone(&self.metrics);

        let make_service = move |_: &_| {
            let span = Span::current();
            let metrics = Arc::clone(&metrics);
            let handler = handler.clone();

            ServiceBuilder::new()
                .layer(build_http_trace_layer(span))
                .layer(CompressionLayer::new())
                .service_fn(move |req| {
                    let response = handler.handle(&req, &metrics);

                    future::ok::<_, Infallible>(response)
                })
        };

        let (trigger, tripwire) = Tripwire::new();

        let tls = self.config.tls.clone();
        let address = self.config.address;

        let tls = MaybeTlsSettings::from_config(tls.as_ref(), true)?;
        let listener = tls.bind(&address).await?;
        // On shutdown, the server drops its accept stream at once and then drains open
        // connections. The stream drops `closed` with the listener.
        let (closed, listener_closed) = oneshot::channel();
        let incoming = NotifyOnClose {
            incoming: listener.accept_stream(),
            _closed: closed,
        };

        vector_lib::cpu_time::spawn_timed(async move {
            info!(message = "Building HTTP server.", address = %address);

            if let Err(error) = serve(
                incoming,
                tripwire.then(crate::shutdown::tripwire_handler),
                make_service,
            )
            .instrument(span)
            .await
            {
                error!("Server error: {error}.");
            }
        });

        self.server = Some((trigger, listener_closed));
        Ok(())
    }

    fn convert_distribution(&self, metric: Metric) -> Metric {
        let (series, data, metadata) = metric.into_parts();
        let (time, kind, value) = data.into_parts();

        let new_value = if self.config.distributions_as_summaries {
            // We use a sketch when in summary mode because they're actually able to be
            // merged and provide correct output, unlike the aggregated summaries that
            // we handle from _sources_ like Prometheus.  The collector code itself
            // will render sketches as aggregated summaries, so we have continuity there.
            value
                .distribution_to_sketch()
                .expect("value should be distribution already")
        } else {
            value
                .distribution_to_agg_histogram(&self.config.buckets)
                .expect("value should be distribution already")
        };

        Metric::from_parts(
            series,
            MetricData::from_parts(time, kind, new_value),
            metadata,
        )
    }

    fn record_metric(
        &self,
        metrics: &mut IndexMap<MetricRef, (Metric, MetricMetadata)>,
        mut metric: Metric,
        now: Instant,
    ) -> Option<usize> {
        let finalizers = metric.take_finalizers();
        #[cfg(test)]
        if let Some(hook) = &self.on_record_histogram
            && matches!(
                metric.value(),
                MetricValue::Distribution { .. } | MetricValue::AggregatedHistogram { .. }
            )
        {
            hook();
        }

        if !metric_identifiers_have_no_line_breaks(
            &metric,
            self.config.default_namespace.as_deref(),
        ) {
            emit(PrometheusInvalidMetricError {});
            finalizers.update_status(EventStatus::Rejected);
            return None;
        }

        let flush_period = self.config.flush_period_secs;

        // Fast path: merge an incremental distribution directly into an existing aggregated
        // histogram without allocating intermediate bucket vectors or cloning the series key.
        if metric.kind() == MetricKind::Incremental
            && !self.config.distributions_as_summaries
            && let MetricValue::Distribution { samples, .. } = metric.value()
        {
            let lookup = MetricLookup {
                series: metric.series(),
                value: agg_histogram_discriminant(),
                bounds: MetricBounds::Slice(&self.config.buckets),
            };
            if let Some((index, _, (existing, metadata))) = metrics.get_full_mut(&lookup)
                && let MetricValue::AggregatedHistogram {
                    buckets,
                    count,
                    sum,
                } = existing.value_mut()
            {
                let mut delta_sum = 0.0;
                let mut delta_count = 0;
                for sample in samples {
                    let rate = u64::from(sample.rate);
                    if let Some(bucket) = buckets.iter_mut().find(|b| b.upper_limit >= sample.value)
                    {
                        bucket.count += rate;
                    }
                    delta_sum += sample.value * f64::from(sample.rate);
                    delta_count += rate;
                }
                *sum = match *sum {
                    Some(s1) => Some(s1 + delta_sum),
                    None if *count == 0 => Some(delta_sum),
                    None => None,
                };
                *count += delta_count;
                existing.data_mut().time = MetricTime {
                    timestamp: (!self.config.suppress_timestamp)
                        .then(|| metric.timestamp())
                        .flatten(),
                    interval_ms: None,
                };
                if let (Some(existing_tags), Some(incoming_tags)) =
                    (existing.tags_mut(), metric.tags_mut())
                {
                    std::mem::swap(existing_tags, incoming_tags);
                }
                metadata.refresh_at(now);
                finalizers.update_status(EventStatus::Delivered);
                return Some(index);
            }
        }

        let mut metric = if matches!(metric.value(), MetricValue::Distribution { .. }) {
            self.convert_distribution(metric)
        } else {
            metric
        };

        if self.config.suppress_timestamp {
            metric = metric.with_timestamp(None);
        }

        let lookup = MetricLookup::from_metric(&metric);
        let index = if let Some((index, _, (existing, metadata))) = metrics.get_full_mut(&lookup) {
            if metric.kind() == MetricKind::Incremental && existing.value_mut().add(metric.value())
            {
                existing.data_mut().time = MetricTime {
                    timestamp: metric.timestamp(),
                    interval_ms: None,
                };
                if let (Some(existing_tags), Some(incoming_tags)) =
                    (existing.tags_mut(), metric.tags_mut())
                {
                    std::mem::swap(existing_tags, incoming_tags);
                }
            } else {
                *existing = if metric.kind() == MetricKind::Incremental {
                    metric.into_absolute()
                } else {
                    metric
                };
            }
            metadata.refresh_at(now);
            index
        } else {
            let normalized = if metric.kind() == MetricKind::Incremental {
                metric.into_absolute()
            } else {
                metric
            };
            metrics
                .insert_full(
                    MetricRef::from_metric(&normalized),
                    (normalized, MetricMetadata::new_at(now, flush_period)),
                )
                .0
        };
        finalizers.update_status(EventStatus::Delivered);
        Some(index)
    }
}

async fn next_batch(
    input: &mut BoxStream<'_, EventArray>,
    batch: &mut Vec<EventArray>,
    eof: &mut bool,
) -> bool {
    batch.clear();
    let mut batch_events = 0;
    future::poll_fn(|cx| {
        while batch_events < MAX_BATCH_EVENTS {
            match input.poll_next_unpin(cx) {
                Poll::Ready(Some(array)) => {
                    if array.is_empty() {
                        continue;
                    }
                    batch_events += array.len();
                    batch.push(array);
                }
                Poll::Ready(None) => {
                    *eof = true;
                    return Poll::Ready(!batch.is_empty());
                }
                Poll::Pending => {
                    return if batch.is_empty() {
                        Poll::Pending
                    } else {
                        Poll::Ready(true)
                    };
                }
            }
        }
        Poll::Ready(true)
    })
    .await
}

#[async_trait]
impl StreamSink<EventArray, SinkError> for PrometheusExporter {
    async fn run(
        mut self: Box<Self>,
        mut input: BoxStream<'_, EventArray>,
    ) -> Result<(), SinkError> {
        self.start_server_if_needed().await.map_err(|error| {
            error!("Failed to start Prometheus exporter: {error}.");
            SinkError::new(error)
        })?;

        let mut last_flush = self.now();
        let flush_period = self.config.flush_period_secs;
        let mut batch = Vec::new();
        let mut eof = false;

        let mut chunk = Vec::with_capacity(MAX_BATCH_EVENTS);
        let mut chunk_cutoff: Option<Instant> = None;
        let flush_chunk = |chunk: &mut Vec<Metric>,
                           chunk_cutoff: &mut Option<Instant>,
                           last_flush: &mut Instant| {
            if chunk.is_empty() {
                *chunk_cutoff = None;
                return;
            }
            let sweep_cutoff = if flush_period.is_zero() {
                *chunk_cutoff = None;
                None
            } else {
                let cutoff = chunk_cutoff.take().unwrap_or_else(|| self.now());
                #[cfg(test)]
                if let Some(notify) = &self.cutoff_captured {
                    notify.notify_one();
                }
                Some(cutoff)
            };
            let mut metrics = self.metrics.write().expect(LOCK_FAILED);

            // If we've exceeded our flush interval, go through all of the metrics we're
            // currently tracking and remove any which have exceeded the flush interval in
            // terms of not having been updated within that long of a time.
            //
            // A zero flush period means expiration is disabled, so we skip sweeping entirely.
            if let Some(sweep_cutoff) = sweep_cutoff
                && sweep_cutoff.saturating_duration_since(*last_flush) > flush_period
            {
                *last_flush = sweep_cutoff;
                metrics.retain(|_metric_ref, (_, metadata)| !metadata.has_expired(sweep_cutoff));
            }

            let mut now = self.now();
            if flush_period.is_zero() {
                for metric in chunk.drain(..) {
                    self.record_metric(&mut metrics, metric, now);
                }
                return;
            }
            // A scrape holding the lock must not expire metrics that were already waiting for it.
            let lock_wait = sweep_cutoff.map_or(Duration::ZERO, |cutoff| {
                now.saturating_duration_since(cutoff)
            });
            let mut touched = Vec::with_capacity(chunk.len());
            let mut after_heavy = false;
            for metric in chunk.drain(..) {
                // Recording a histogram can be slow enough to make another sweep due, so recheck
                // before the next metric is merged into a series that has expired meanwhile.
                if after_heavy {
                    let mid = self.now();
                    let cutoff = mid.checked_sub(lock_wait).unwrap_or(mid);
                    if cutoff.saturating_duration_since(*last_flush) > flush_period {
                        // Refresh what this chunk already recorded so that it survives the sweep,
                        // and forget those indices because `retain` shifts them.
                        for index in touched.drain(..) {
                            if let Some((_, (_, metadata))) = metrics.get_index_mut(index) {
                                metadata.refresh_at(mid);
                            }
                        }
                        *last_flush = cutoff;
                        metrics.retain(|_metric_ref, (_, metadata)| !metadata.has_expired(cutoff));
                        now = mid;
                    }
                }
                after_heavy = matches!(
                    metric.value(),
                    MetricValue::Distribution { .. } | MetricValue::AggregatedHistogram { .. }
                );
                touched.extend(self.record_metric(&mut metrics, metric, now));
            }
            // Recording can be slow (histogram conversion, sample merging), so restart TTLs from
            // when the chunk finished rather than from when it started.
            let done = self.now();
            if done > now {
                for &index in &touched {
                    if let Some((_, (_, metadata))) = metrics.get_index_mut(index) {
                        metadata.refresh_at(done);
                    }
                }
            }
        };

        let stage_metric = |mut metric: Metric,
                            chunk: &mut Vec<Metric>,
                            chunk_cutoff: &mut Option<Instant>,
                            last_flush: &mut Instant| {
            if self.config.distributions_as_summaries
                && matches!(metric.value(), MetricValue::Distribution { .. })
                && metric_identifiers_have_no_line_breaks(
                    &metric,
                    self.config.default_namespace.as_deref(),
                )
            {
                if !flush_period.is_zero() {
                    flush_chunk(chunk, chunk_cutoff, last_flush);
                    *chunk_cutoff = Some(self.now());
                }
                #[cfg(test)]
                if let Some(hook) = &self.before_convert_distribution {
                    hook();
                }
                metric = self.convert_distribution(metric);
            }
            chunk.push(metric);
            // A converted summary carries its own pre-conversion cutoff; flush it alone so later
            // metrics in the batch are swept against a fresh cutoff.
            if chunk_cutoff.is_some() || chunk.len() >= MAX_BATCH_EVENTS {
                flush_chunk(chunk, chunk_cutoff, last_flush);
            }
        };

        while !eof && next_batch(&mut input, &mut batch, &mut eof).await {
            for array in batch.drain(..) {
                match array {
                    EventArray::Metrics(metric_array) => {
                        for metric in metric_array {
                            stage_metric(metric, &mut chunk, &mut chunk_cutoff, &mut last_flush);
                        }
                    }
                    other => {
                        for event in other.into_events() {
                            stage_metric(
                                event.into_metric(),
                                &mut chunk,
                                &mut chunk_cutoff,
                                &mut last_flush,
                            );
                        }
                    }
                }
            }
            flush_chunk(&mut chunk, &mut chunk_cutoff, &mut last_flush);
        }

        // Wait for the server to close its listener before the sink finishes, because a reload
        // that binds the same address starts only after the old sink finishes. Open connections
        // continue to drain in the server task, so a stalled client cannot block the sink.
        if let Some((trigger, listener_closed)) = self.server.take() {
            drop(trigger);
            // The sender never sends. The receive completes when the sender is dropped.
            _ = listener_closed.await;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use futures::stream;
    use http::{
        HeaderValue, Request, StatusCode,
        header::{ACCEPT_ENCODING, CONTENT_ENCODING},
    };
    use http_body_util::BodyExt as _;
    use indoc::indoc;
    use similar_asserts::assert_eq;
    use tokio::{sync::oneshot::error::TryRecvError, time};
    use vector_common::decompression::CappedDecoder;
    use vector_lib::{
        event::{MetricTags, StatisticKind},
        finalization::{BatchNotifier, BatchStatus},
        metric_tags, samples,
        sensitive_string::SensitiveString,
    };

    use super::*;
    use crate::{
        config::ProxyConfig,
        event::{
            Event,
            metric::{Metric, MetricValue},
        },
        http::HttpClient,
        sinks::prometheus::{distribution_to_agg_histogram, distribution_to_ddsketch},
        test_util::{
            addr::next_addr,
            components::{SINK_TAGS, run_and_assert_sink_compliance},
            random_string, trace_init, wait_for_tcp,
        },
        tls::MaybeTlsSettings,
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<PrometheusExporterConfig>();
    }

    #[test]
    fn validate_accepts_zero_flush_period() {
        // A zero flush period disables metric expiration and is valid.
        let config = PrometheusExporterConfig {
            flush_period_secs: std::time::Duration::from_secs(0),
            ..Default::default()
        };
        config
            .validate()
            .expect("zero flush period should validate");

        // The default config validates cleanly.
        PrometheusExporterConfig::default()
            .validate()
            .expect("default config should validate");
    }

    #[tokio::test]
    async fn finished_sink_releases_address() {
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();

        sink.run(stream::empty::<Event>().map(Into::into))
            .await
            .unwrap();

        // A reload binds the address again as soon as the old sink finishes.
        std::net::TcpListener::bind(address).expect("finished sink still holds its address");
    }

    #[tokio::test]
    async fn stalled_scrape_does_not_block_sink_finish() {
        use tokio::{io::AsyncWriteExt, net::TcpStream, sync::mpsc};
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<Event>();
        let sink_handle = tokio::spawn(sink.run(UnboundedReceiverStream::new(rx).map(Into::into)));
        wait_for_tcp(address).await;

        // A client that never completes its request keeps its connection busy, so a graceful
        // drain of the server waits for it.
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET /metrics HTTP/1.1\r\n")
            .await
            .unwrap();
        time::sleep(std::time::Duration::from_millis(100)).await;

        drop(tx);
        time::timeout(std::time::Duration::from_secs(5), sink_handle)
            .await
            .expect("stalled scrape blocked the sink")
            .unwrap()
            .unwrap();
        std::net::TcpListener::bind(address).expect("finished sink still holds its address");
        drop(client);
    }

    #[tokio::test]
    async fn prometheus_notls() {
        export_and_fetch_simple(None).await;
    }

    #[tokio::test]
    async fn prometheus_tls() {
        let mut tls_config = TlsEnableableConfig::test_config();
        tls_config.options.verify_hostname = Some(false);
        export_and_fetch_simple(Some(tls_config)).await;
    }

    #[tokio::test]
    async fn prometheus_noauth() {
        let (name1, gauge_event) = create_metric_gauge(None, 123.4);
        let (name2, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let response_result = export_and_fetch_with_auth(None, None, events, false).await;

        assert!(response_result.is_ok());

        let body = response_result.expect("Cannot extract body from the response");

        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 123.4
            "#},
            name = name1
        )));
        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 3
            "#},
            name = name2
        )));
    }

    #[tokio::test]
    async fn prometheus_successful_basic_auth() {
        let (name1, gauge_event) = create_metric_gauge(None, 123.4);
        let (name2, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let auth_config = Auth::Basic {
            user: "user".to_string(),
            password: SensitiveString::from("password".to_string()),
        };

        let response_result =
            export_and_fetch_with_auth(Some(auth_config.clone()), Some(auth_config), events, false)
                .await;

        assert!(response_result.is_ok());

        let body = response_result.expect("Cannot extract body from the response");

        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 123.4
            "#},
            name = name1
        )));
        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 3
            "#},
            name = name2
        )));
    }

    #[tokio::test]
    async fn prometheus_successful_token_auth() {
        let (name1, gauge_event) = create_metric_gauge(None, 123.4);
        let (name2, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let auth_config = Auth::Bearer {
            token: SensitiveString::from("token".to_string()),
        };

        let response_result =
            export_and_fetch_with_auth(Some(auth_config.clone()), Some(auth_config), events, false)
                .await;

        assert!(response_result.is_ok());

        let body = response_result.expect("Cannot extract body from the response");

        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 123.4
            "#},
            name = name1
        )));
        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 3
            "#},
            name = name2
        )));
    }

    #[tokio::test]
    async fn prometheus_missing_auth() {
        let (_, gauge_event) = create_metric_gauge(None, 123.4);
        let (_, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let server_auth_config = Auth::Bearer {
            token: SensitiveString::from("token".to_string()),
        };

        let response_result =
            export_and_fetch_with_auth(Some(server_auth_config), None, events, false).await;

        assert!(response_result.is_err());
        assert_eq!(response_result.unwrap_err(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn prometheus_wrong_auth() {
        let (_, gauge_event) = create_metric_gauge(None, 123.4);
        let (_, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let server_auth_config = Auth::Bearer {
            token: SensitiveString::from("token".to_string()),
        };

        let client_auth_config = Auth::Basic {
            user: "user".to_string(),
            password: SensitiveString::from("password".to_string()),
        };

        let response_result = export_and_fetch_with_auth(
            Some(server_auth_config),
            Some(client_auth_config),
            events,
            false,
        )
        .await;

        assert!(response_result.is_err());
        assert_eq!(response_result.unwrap_err(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn encoding_gzip() {
        let (name1, gauge_event) = create_metric_gauge(None, 123.4);
        let events = vec![gauge_event];

        let body_raw = export_and_fetch_raw(None, events, false, Some(String::from("gzip"))).await;
        let expected = format!(
            indoc! {r#"
                # HELP {name} {name}
                # TYPE {name} gauge
                {name}{{some_tag="some_value"}} 123.4
            "#},
            name = name1,
        );

        let body_decoded =
            String::from_utf8(CappedDecoder::gzip(&body_raw[..]).decompress().unwrap()).unwrap();

        assert!(body_raw.len() < expected.len());
        assert_eq!(body_decoded, expected);
    }

    #[tokio::test]
    async fn updates_timestamps() {
        let timestamp1 = Utc::now();
        let (name, initial_event) = create_metric_gauge(None, 123.4);
        let initial_event =
            Event::from(initial_event.into_metric().with_timestamp(Some(timestamp1)));
        let (_, updated_event) = create_metric_gauge(Some(name.clone()), 12.0);
        let timestamp2 = timestamp1 + Duration::seconds(1);
        let updated_event =
            Event::from(updated_event.into_metric().with_timestamp(Some(timestamp2)));
        let events = vec![initial_event, updated_event];

        let body = export_and_fetch(None, events, false).await;
        let timestamp = timestamp2.timestamp_millis();
        assert_eq!(
            body,
            format!(
                indoc! {r#"
                    # HELP {name} {name}
                    # TYPE {name} gauge
                    {name}{{some_tag="some_value"}} 135.4 {timestamp}
                "#},
                name = name,
                timestamp = timestamp
            )
        );
    }

    #[tokio::test]
    async fn suppress_timestamp() {
        let timestamp = Utc::now();
        let (name, event) = create_metric_gauge(None, 123.4);
        let event = Event::from(event.into_metric().with_timestamp(Some(timestamp)));
        let events = vec![event];

        let body = export_and_fetch(None, events, true).await;
        assert_eq!(
            body,
            format!(
                indoc! {r#"
                    # HELP {name} {name}
                    # TYPE {name} gauge
                    {name}{{some_tag="some_value"}} 123.4
                "#},
                name = name,
            )
        );
    }

    /// According to the [spec](https://github.com/OpenObservability/OpenMetrics/blob/main/specification/OpenMetrics.md?plain=1#L115)
    /// > Label names MUST be unique within a LabelSet.
    /// Prometheus itself will reject the metric with an error. Largely to remain backward compatible with older versions of Vector,
    /// we only publish the last tag in the list.
    #[tokio::test]
    async fn prometheus_duplicate_labels() {
        let (name, event) = create_metric_with_tags(
            None,
            MetricValue::Gauge { value: 123.4 },
            Some(metric_tags!("code" => "200", "code" => "success")),
        );
        let events = vec![event];

        let response_result = export_and_fetch_with_auth(None, None, events, false).await;

        assert!(response_result.is_ok());

        let body = response_result.expect("Cannot extract body from the response");

        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{code="success"}} 123.4
            "# },
            name = name
        )));
    }

    async fn export_and_fetch_raw(
        tls_config: Option<TlsEnableableConfig>,
        mut events: Vec<Event>,
        suppress_timestamp: bool,
        encoding: Option<String>,
    ) -> bytes::Bytes {
        trace_init();

        let client_settings = MaybeTlsSettings::from_config(tls_config.as_ref(), false).unwrap();
        let proto = client_settings.http_protocol_name();

        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: tls_config,
            suppress_timestamp,
            ..Default::default()
        };

        // Set up acknowledgement notification
        let mut receiver = BatchNotifier::apply_to(&mut events[..]);
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));

        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (_, delayed_event) = create_metric_gauge(Some("delayed".to_string()), 123.4);
        let sink_handle = tokio::spawn(run_and_assert_sink_compliance(
            sink,
            stream::iter(events).chain(stream::once(async move {
                // Wait a bit to have time to scrape metrics
                time::sleep(time::Duration::from_millis(500)).await;
                delayed_event
            })),
            &SINK_TAGS,
        ));

        time::sleep(time::Duration::from_millis(100)).await;

        // Events are marked as delivered as soon as they are aggregated.
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let mut request = Request::get(format!("{proto}://{address}/metrics"))
            .body(vector_http::empty_body())
            .expect("Error creating request.");

        if let Some(encoding) = &encoding {
            request.headers_mut().insert(
                ACCEPT_ENCODING,
                HeaderValue::from_str(encoding.as_str()).unwrap(),
            );
        }

        let proxy = ProxyConfig::default();
        let result = HttpClient::new(client_settings, &proxy)
            .unwrap()
            .send(request)
            .await
            .expect("Could not fetch query");

        assert!(result.status().is_success());

        if encoding.is_some() {
            assert!(result.headers().contains_key(CONTENT_ENCODING));
        }

        let bytes = result
            .into_body()
            .collect()
            .await
            .expect("Reading body failed")
            .to_bytes();

        sink_handle.await.unwrap();

        bytes
    }

    async fn export_and_fetch(
        tls_config: Option<TlsEnableableConfig>,
        events: Vec<Event>,
        suppress_timestamp: bool,
    ) -> String {
        let bytes = export_and_fetch_raw(tls_config, events, suppress_timestamp, None);
        String::from_utf8(bytes.await.to_vec()).unwrap()
    }

    async fn export_and_fetch_with_auth(
        server_auth_config: Option<Auth>,
        client_auth_config: Option<Auth>,
        mut events: Vec<Event>,
        suppress_timestamp: bool,
    ) -> Result<String, StatusCode> {
        trace_init();

        let client_settings = MaybeTlsSettings::from_config(None, false).unwrap();
        let proto = client_settings.http_protocol_name();

        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            auth: server_auth_config,
            tls: None,
            suppress_timestamp,
            ..Default::default()
        };

        // Set up acknowledgement notification
        let mut receiver = BatchNotifier::apply_to(&mut events[..]);
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));

        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (_, delayed_event) = create_metric_gauge(Some("delayed".to_string()), 123.4);
        let sink_handle = tokio::spawn(run_and_assert_sink_compliance(
            sink,
            stream::iter(events).chain(stream::once(async move {
                // Wait a bit to have time to scrape metrics
                time::sleep(time::Duration::from_millis(500)).await;
                delayed_event
            })),
            &SINK_TAGS,
        ));

        time::sleep(time::Duration::from_millis(100)).await;

        // Events are marked as delivered as soon as they are aggregated.
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));

        let mut request = Request::get(format!("{proto}://{address}/metrics"))
            .body(vector_http::empty_body())
            .expect("Error creating request.");

        if let Some(client_auth_config) = client_auth_config {
            client_auth_config.apply(&mut request);
        }

        let proxy = ProxyConfig::default();
        let result = HttpClient::new(client_settings, &proxy)
            .unwrap()
            .send(request)
            .await
            .expect("Could not fetch query");

        if !result.status().is_success() {
            return Err(result.status());
        }

        let bytes = result
            .into_body()
            .collect()
            .await
            .expect("Reading body failed")
            .to_bytes();
        let result = String::from_utf8(bytes.to_vec()).unwrap();

        sink_handle.await.unwrap();

        Ok(result)
    }

    async fn export_and_fetch_simple(tls_config: Option<TlsEnableableConfig>) {
        let (name1, gauge_event) = create_metric_gauge(None, 123.4);
        let (name2, set_event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        let events = vec![gauge_event, set_event];

        let body = export_and_fetch(tls_config, events, false).await;

        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 123.4
            "#},
            name = name1
        )));
        assert!(body.contains(&format!(
            indoc! {r#"
               # HELP {name} {name}
               # TYPE {name} gauge
               {name}{{some_tag="some_value"}} 3
            "#},
            name = name2
        )));
    }

    pub(super) fn create_metric_gauge(name: Option<String>, value: f64) -> (String, Event) {
        create_metric(name, MetricValue::Gauge { value })
    }

    pub(super) fn create_metric_set(
        name: Option<String>,
        values: Vec<&'static str>,
    ) -> (String, Event) {
        create_metric(
            name,
            MetricValue::Set {
                values: values.into_iter().map(Into::into).collect(),
            },
        )
    }

    fn create_metric(name: Option<String>, value: MetricValue) -> (String, Event) {
        create_metric_with_tags(name, value, Some(metric_tags!("some_tag" => "some_value")))
    }

    fn create_metric_with_tags(
        name: Option<String>,
        value: MetricValue,
        tags: Option<MetricTags>,
    ) -> (String, Event) {
        let name = name.unwrap_or_else(|| format!("vector_set_{}", random_string(16)));
        let event = Metric::new(name.clone(), MetricKind::Incremental, value)
            .with_tags(tags)
            .into();
        (name, event)
    }

    #[tokio::test]
    async fn rejects_invalid_identifiers_before_caching() {
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            ..Default::default()
        };

        let mut invalid_tags = MetricTags::default();
        invalid_tags.replace("invalid\nlabel".to_owned(), "value".to_owned());
        let invalid_metrics = [
            Metric::new(
                "invalid\nname",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            ),
            Metric::new(
                "valid_name",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            )
            .with_namespace(Some("invalid\rnamespace")),
            Metric::new(
                "valid_name",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 1.0 },
            )
            .with_tags(Some(invalid_tags)),
        ];
        let mut events = invalid_metrics
            .into_iter()
            .map(Event::Metric)
            .collect::<Vec<_>>();
        let mut receiver = BatchNotifier::apply_to(&mut events[..]);

        let valid = Metric::new(
            "valid_name",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 2.0 },
        );
        events.push(Event::Metric(valid.clone()));

        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);
        let sink = VectorSink::Stream(Box::new(sink));
        sink.run(stream::iter(events).map(Into::into))
            .await
            .unwrap();

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));

        let metrics = metrics_handle.read().unwrap();
        assert_eq!(metrics.len(), 1);
        assert!(metrics.contains_key(&MetricRef::from_metric(&valid)));
    }

    #[tokio::test]
    async fn sink_absolute() {
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            ..Default::default()
        };

        let sink = PrometheusExporter::new(config);

        let m1 = Metric::new(
            "absolute",
            MetricKind::Absolute,
            MetricValue::Counter { value: 32. },
        )
        .with_tags(Some(metric_tags!("tag1" => "value1")));

        let m2 = m1.clone().with_tags(Some(metric_tags!("tag1" => "value2")));

        let events = vec![
            Event::Metric(m1.clone().with_value(MetricValue::Counter { value: 32. })),
            Event::Metric(m2.clone().with_value(MetricValue::Counter { value: 33. })),
            Event::Metric(m1.clone().with_value(MetricValue::Counter { value: 40. })),
        ];

        let metrics_handle = Arc::clone(&sink.metrics);

        let sink = VectorSink::Stream(Box::new(sink));
        let input_events = stream::iter(events).map(Into::into);
        sink.run(input_events).await.unwrap();

        let metrics_after = metrics_handle.read().unwrap();

        let expected_m1 = metrics_after
            .get(&MetricRef::from_metric(&m1))
            .expect("m1 should exist");
        let expected_m1_value = MetricValue::Counter { value: 40. };
        assert_eq!(expected_m1.0.value(), &expected_m1_value);

        let expected_m2 = metrics_after
            .get(&MetricRef::from_metric(&m2))
            .expect("m2 should exist");
        let expected_m2_value = MetricValue::Counter { value: 33. };
        assert_eq!(expected_m2.0.value(), &expected_m2_value);
    }

    #[tokio::test]
    async fn sink_distributions_as_histograms() {
        // When we get summary distributions, unless we've been configured to actually emit
        // summaries for distributions, we just forcefully turn them into histograms.  This is
        // simpler and uses less memory, as aggregated histograms are better supported by Prometheus
        // since they can actually be aggregated anywhere in the pipeline -- so long as the buckets
        // are the same -- without loss of accuracy.

        // This expects that the default for the sink is to render distributions as aggregated histograms.
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            ..Default::default()
        };
        let buckets = config.buckets.clone();

        let sink = PrometheusExporter::new(config);

        // Define a series of incremental distribution updates.
        let base_summary_metric = Metric::new(
            "distrib_summary",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Summary,
                samples: samples!(1.0 => 1, 3.0 => 2),
            },
        );

        let base_histogram_metric = Metric::new(
            "distrib_histo",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Histogram,
                samples: samples!(7.0 => 1, 9.0 => 2),
            },
        );

        let metrics = [
            base_summary_metric.clone(),
            base_summary_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Summary,
                    samples: samples!(1.0 => 2, 2.9 => 1),
                }),
            base_summary_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Summary,
                    samples: samples!(1.0 => 4, 3.2 => 1),
                }),
            base_histogram_metric.clone(),
            base_histogram_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(7.0 => 2, 9.9 => 1),
                }),
            base_histogram_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(7.0 => 4, 10.2 => 1),
                }),
        ];

        // Figure out what the merged distributions should add up to.
        let mut merged_summary = base_summary_metric.clone();
        assert!(merged_summary.update(&metrics[1]));
        assert!(merged_summary.update(&metrics[2]));
        let expected_summary = distribution_to_agg_histogram(merged_summary, &buckets)
            .expect("input summary metric should have been distribution")
            .into_absolute();

        let mut merged_histogram = base_histogram_metric.clone();
        assert!(merged_histogram.update(&metrics[4]));
        assert!(merged_histogram.update(&metrics[5]));
        let expected_histogram = distribution_to_agg_histogram(merged_histogram, &buckets)
            .expect("input histogram metric should have been distribution")
            .into_absolute();

        // TODO: make a new metric based on merged_distrib_histogram, with expected_histogram_value,
        // so that the discriminant matches and our lookup in the indexmap can actually find it

        // Now run the events through the sink and see what ends up in the internal metric map.
        let metrics_handle = Arc::clone(&sink.metrics);

        let events = metrics
            .iter()
            .cloned()
            .map(Event::Metric)
            .collect::<Vec<_>>();

        let sink = VectorSink::Stream(Box::new(sink));
        let input_events = stream::iter(events).map(Into::into);
        sink.run(input_events).await.unwrap();

        let metrics_after = metrics_handle.read().unwrap();

        // Both metrics should be present, and both should be aggregated histograms.
        assert_eq!(metrics_after.len(), 2);

        let actual_summary = metrics_after
            .get(&MetricRef::from_metric(&expected_summary))
            .expect("summary metric should exist");
        assert_eq!(actual_summary.0.value(), expected_summary.value());

        let actual_histogram = metrics_after
            .get(&MetricRef::from_metric(&expected_histogram))
            .expect("histogram metric should exist");
        assert_eq!(actual_histogram.0.value(), expected_histogram.value());
    }

    #[tokio::test]
    async fn sink_distributions_as_summaries() {
        // When we get summary distributions, unless we've been configured to actually emit
        // summaries for distributions, we just forcefully turn them into histograms.  This is
        // simpler and uses less memory, as aggregated histograms are better supported by Prometheus
        // since they can actually be aggregated anywhere in the pipeline -- so long as the buckets
        // are the same -- without loss of accuracy.

        // This assumes that when we turn on `distributions_as_summaries`, we'll get aggregated
        // summaries from distributions.  This is technically true, but the way this test works is
        // that we check the internal metric data, which, when in this mode, will actually be a
        // sketch (so that we can merge without loss of accuracy).
        //
        // The render code is actually what will end up rendering those sketches as aggregated
        // summaries in the scrape output.
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            distributions_as_summaries: true,
            ..Default::default()
        };

        let sink = PrometheusExporter::new(config);

        // Define a series of incremental distribution updates.
        let base_summary_metric = Metric::new(
            "distrib_summary",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Summary,
                samples: samples!(1.0 => 1, 3.0 => 2),
            },
        );

        let base_histogram_metric = Metric::new(
            "distrib_histo",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Histogram,
                samples: samples!(7.0 => 1, 9.0 => 2),
            },
        );

        let metrics = [
            base_summary_metric.clone(),
            base_summary_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Summary,
                    samples: samples!(1.0 => 2, 2.9 => 1),
                }),
            base_summary_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Summary,
                    samples: samples!(1.0 => 4, 3.2 => 1),
                }),
            base_histogram_metric.clone(),
            base_histogram_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(7.0 => 2, 9.9 => 1),
                }),
            base_histogram_metric
                .clone()
                .with_value(MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(7.0 => 4, 10.2 => 1),
                }),
        ];

        // Figure out what the merged distributions should add up to.
        let mut merged_summary = base_summary_metric.clone();
        assert!(merged_summary.update(&metrics[1]));
        assert!(merged_summary.update(&metrics[2]));
        let expected_summary = distribution_to_ddsketch(merged_summary)
            .expect("input summary metric should have been distribution")
            .into_absolute();

        let mut merged_histogram = base_histogram_metric.clone();
        assert!(merged_histogram.update(&metrics[4]));
        assert!(merged_histogram.update(&metrics[5]));
        let expected_histogram = distribution_to_ddsketch(merged_histogram)
            .expect("input histogram metric should have been distribution")
            .into_absolute();

        // Now run the events through the sink and see what ends up in the internal metric map.
        let metrics_handle = Arc::clone(&sink.metrics);

        let events = metrics
            .iter()
            .cloned()
            .map(Event::Metric)
            .collect::<Vec<_>>();

        let sink = VectorSink::Stream(Box::new(sink));
        let input_events = stream::iter(events).map(Into::into);
        sink.run(input_events).await.unwrap();

        let metrics_after = metrics_handle.read().unwrap();

        // Both metrics should be present, and both should be aggregated histograms.
        assert_eq!(metrics_after.len(), 2);

        let actual_summary = metrics_after
            .get(&MetricRef::from_metric(&expected_summary))
            .expect("summary metric should exist");
        assert_eq!(actual_summary.0.value(), expected_summary.value());

        let actual_histogram = metrics_after
            .get(&MetricRef::from_metric(&expected_histogram))
            .expect("histogram metric should exist");
        assert_eq!(actual_histogram.0.value(), expected_histogram.value());
    }

    #[tokio::test]
    async fn sink_gauge_incremental_absolute_mix() {
        // Because Prometheus does not, itself, have the concept of an Incremental metric, the
        // Exporter must apply a normalization function that converts all metrics to Absolute ones
        // before handling them.

        // This test ensures that this normalization works correctly when applied to a mix of both
        // Incremental and Absolute inputs.
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            ..Default::default()
        };

        let sink = PrometheusExporter::new(config);

        let base_absolute_gauge_metric = Metric::new(
            "gauge",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 100.0 },
        );

        let base_incremental_gauge_metric = Metric::new(
            "gauge",
            MetricKind::Incremental,
            MetricValue::Gauge { value: -10.0 },
        );

        let metrics = [
            base_absolute_gauge_metric.clone(),
            base_absolute_gauge_metric
                .clone()
                .with_value(MetricValue::Gauge { value: 333.0 }),
            base_incremental_gauge_metric.clone(),
            base_incremental_gauge_metric
                .clone()
                .with_value(MetricValue::Gauge { value: 4.0 }),
        ];

        // Now run the events through the sink and see what ends up in the internal metric map.
        let metrics_handle = Arc::clone(&sink.metrics);

        let events = metrics
            .iter()
            .cloned()
            .map(Event::Metric)
            .collect::<Vec<_>>();

        let sink = VectorSink::Stream(Box::new(sink));
        let input_events = stream::iter(events).map(Into::into);
        sink.run(input_events).await.unwrap();

        let metrics_after = metrics_handle.read().unwrap();

        // The gauge metric should be present.
        assert_eq!(metrics_after.len(), 1);

        let expected_gauge = Metric::new(
            "gauge",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 327.0 },
        );

        let actual_gauge = metrics_after
            .get(&MetricRef::from_metric(&expected_gauge))
            .expect("gauge metric should exist");
        assert_eq!(actual_gauge.0.value(), expected_gauge.value());
    }

    #[test]
    fn metric_metadata_never_expires_when_disabled() {
        let metadata = MetricMetadata::new_at(Instant::now(), std::time::Duration::ZERO);

        // Even long after "now", a metric with expiration disabled should never be considered
        // expired.
        let far_future = Instant::now() + std::time::Duration::from_hours(8760);
        assert!(!metadata.has_expired(far_future));
    }

    #[test]
    fn metric_metadata_expires_when_enabled() {
        let metadata = MetricMetadata::new_at(Instant::now(), std::time::Duration::from_secs(1));

        let past_expiration = Instant::now() + std::time::Duration::from_secs(2);
        assert!(metadata.has_expired(past_expiration));
    }

    #[tokio::test]
    async fn build_succeeds_with_flush_period_disabled() {
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            flush_period_secs: std::time::Duration::ZERO,
            ..Default::default()
        };

        assert!(
            SinkConfig::build(&config, SinkContext::default())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn batched_event_arrays_counters_and_distributions_match_expected() {
        let (_guard, address) = next_addr();
        let buckets = vec![
            5.0, 10.0, 15.0, 20.0, 30.0, 40.0, 50.0, 75.0, 100.0, 200.0, 300.0, 400.0, 500.0,
            600.0, 700.0, 800.0, 900.0, 1000.0, 1100.0, 1200.0, 1300.0, 1400.0, 1500.0, 1600.0,
            1700.0, 1800.0, 1900.0, 2000.0, 3000.0, 4000.0, 5000.0,
        ];
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            buckets: buckets.clone(),
            ..Default::default()
        };
        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);

        let ts1 = Utc::now();
        let ts2 = ts1 + Duration::seconds(2);
        let tags = Some(metric_tags!("service" => "order-api", "code" => "200"));

        let batch1 = vec![
            Metric::new(
                "req_total",
                MetricKind::Incremental,
                MetricValue::Counter { value: 2.0 },
            )
            .with_tags(tags.clone())
            .with_timestamp(Some(ts1)),
            Metric::new(
                "req_latency",
                MetricKind::Incremental,
                MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(12.0 => 2, 250.0 => 1),
                },
            )
            .with_tags(tags.clone())
            .with_timestamp(Some(ts1)),
        ];
        let batch2 = vec![
            Metric::new(
                "req_total",
                MetricKind::Incremental,
                MetricValue::Counter { value: 5.0 },
            )
            .with_tags(tags.clone())
            .with_timestamp(Some(ts2)),
            Metric::new(
                "req_latency",
                MetricKind::Incremental,
                MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(12.0 => 3, 6000.0 => 1),
                },
            )
            .with_tags(tags.clone())
            .with_timestamp(Some(ts2)),
        ];

        let mut array1 = EventArray::Metrics(batch1);
        let mut array2 = EventArray::Metrics(batch2);
        let mut rx1 = BatchNotifier::apply_to(std::slice::from_mut(&mut array1));
        let mut rx2 = BatchNotifier::apply_to(std::slice::from_mut(&mut array2));

        let input = vec![EventArray::Metrics(Vec::new()), array1, array2];

        VectorSink::Stream(Box::new(sink))
            .run(stream::iter(input))
            .await
            .unwrap();

        assert_eq!(rx1.try_recv(), Ok(BatchStatus::Delivered));
        assert_eq!(rx2.try_recv(), Ok(BatchStatus::Delivered));

        let expected_counter = Metric::new(
            "req_total",
            MetricKind::Absolute,
            MetricValue::Counter { value: 7.0 },
        )
        .with_tags(tags.clone());
        let merged_dist = Metric::new(
            "req_latency",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Histogram,
                samples: samples!(12.0 => 5, 250.0 => 1, 6000.0 => 1),
            },
        )
        .with_tags(tags);
        let expected_hist = distribution_to_agg_histogram(merged_dist, &buckets)
            .unwrap()
            .into_absolute();

        let metrics_after = metrics_handle.read().unwrap();
        assert_eq!(metrics_after.len(), 2);

        let actual_counter = metrics_after
            .get(&MetricRef::from_metric(&expected_counter))
            .expect("counter should exist");
        assert_eq!(actual_counter.0.value(), expected_counter.value());
        assert_eq!(actual_counter.0.timestamp(), Some(ts2));

        let actual_hist = metrics_after
            .get(&MetricRef::from_metric(&expected_hist))
            .expect("histogram should exist");
        assert_eq!(actual_hist.0.value(), expected_hist.value());
        assert_eq!(actual_hist.0.timestamp(), Some(ts2));
    }

    #[tokio::test]
    async fn distribution_in_place_merge_preserves_missing_sum_semantics() {
        let (_guard, address) = next_addr();
        let buckets = vec![10.0, 50.0];
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            buckets,
            ..Default::default()
        };
        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);

        let make_hist = |name: &str, c0: u64, c1: u64, count: u64, sum: Option<f64>| {
            Metric::new(
                name,
                MetricKind::Absolute,
                MetricValue::AggregatedHistogram {
                    buckets: vec![
                        Bucket {
                            upper_limit: 10.0,
                            count: c0,
                        },
                        Bucket {
                            upper_limit: 50.0,
                            count: c1,
                        },
                    ],
                    count,
                    sum,
                },
            )
        };
        let dist_update = |name: &str| {
            Metric::new(
                name,
                MetricKind::Incremental,
                MetricValue::Distribution {
                    statistic: StatisticKind::Histogram,
                    samples: samples!(5.0 => 2, 25.0 => 1),
                },
            )
        };

        let empty_no_sum = make_hist("empty_no_sum", 0, 0, 0, None);
        let nonempty_no_sum = make_hist("nonempty_no_sum", 1, 0, 1, None);
        let array = EventArray::Metrics(vec![
            empty_no_sum.clone(),
            dist_update("empty_no_sum"),
            nonempty_no_sum.clone(),
            dist_update("nonempty_no_sum"),
        ]);

        VectorSink::Stream(Box::new(sink))
            .run(stream::iter(vec![array]))
            .await
            .unwrap();

        let metrics_after = metrics_handle.read().unwrap();
        let actual_empty = metrics_after
            .get(&MetricRef::from_metric(&empty_no_sum))
            .expect("empty_no_sum should exist");
        assert_eq!(
            actual_empty.0.value(),
            make_hist("empty_no_sum", 2, 1, 3, Some(35.0)).value()
        );

        let actual_nonempty = metrics_after
            .get(&MetricRef::from_metric(&nonempty_no_sum))
            .expect("nonempty_no_sum should exist");
        assert_eq!(
            actual_nonempty.0.value(),
            make_hist("nonempty_no_sum", 3, 1, 4, None).value()
        );
    }

    #[tokio::test]
    async fn batched_mixed_valid_and_invalid_metrics_acknowledges_each() {
        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            ..Default::default()
        };
        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);

        let (valid_notifier, mut valid_rx) = BatchNotifier::new_with_receiver();
        let (invalid_notifier, mut invalid_rx) = BatchNotifier::new_with_receiver();
        let combined = vec![
            Metric::new(
                "bad\nname",
                MetricKind::Incremental,
                MetricValue::Counter { value: 1.0 },
            )
            .with_batch_notifier(&invalid_notifier),
            Metric::new(
                "valid_counter",
                MetricKind::Incremental,
                MetricValue::Counter { value: 3.0 },
            )
            .with_batch_notifier(&valid_notifier),
        ];
        drop(valid_notifier);
        drop(invalid_notifier);

        VectorSink::Stream(Box::new(sink))
            .run(stream::iter(vec![EventArray::Metrics(combined)]))
            .await
            .unwrap();

        assert_eq!(valid_rx.try_recv(), Ok(BatchStatus::Delivered));
        assert_eq!(invalid_rx.try_recv(), Ok(BatchStatus::Rejected));
        assert_eq!(metrics_handle.read().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn flush_expiration_removes_stale_metrics_across_batches() {
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            flush_period_secs: std::time::Duration::from_millis(50),
            ..Default::default()
        };
        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);

        let (tx, rx) = mpsc::unbounded_channel::<EventArray>();
        let sink_handle =
            tokio::spawn(VectorSink::Stream(Box::new(sink)).run(UnboundedReceiverStream::new(rx)));

        let stale = Metric::new(
            "stale_metric",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        let fresh = Metric::new(
            "fresh_metric",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        );
        let mut init_array = EventArray::Metrics(vec![stale.clone(), fresh.clone()]);
        let init_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut init_array));
        tx.send(init_array).unwrap();
        assert_eq!(init_rx.await, BatchStatus::Delivered);

        time::sleep(std::time::Duration::from_millis(80)).await;

        let mut refresh_array = EventArray::Metrics(vec![fresh.clone()]);
        let refresh_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut refresh_array));
        tx.send(refresh_array).unwrap();
        assert_eq!(refresh_rx.await, BatchStatus::Delivered);

        {
            let metrics_after = metrics_handle.read().unwrap();
            assert!(!metrics_after.contains_key(&MetricRef::from_metric(&stale)));
            let fresh_entry = metrics_after
                .get(&MetricRef::from_metric(&fresh))
                .expect("fresh metric should be recreated after expiration");
            assert_eq!(fresh_entry.0.value(), &MetricValue::Counter { value: 1.0 });
        }

        drop(tx);
        sink_handle.await.unwrap().unwrap();
    }

    async fn send_while_scrape_holds_lock(
        metrics_handle: &Arc<RwLock<IndexMap<MetricRef, (Metric, MetricMetadata)>>>,
        counter_ref: &MetricRef,
        tx: &tokio::sync::mpsc::UnboundedSender<EventArray>,
        cutoff_captured: &tokio::sync::Notify,
        clock: &std::sync::Mutex<Instant>,
        chunk: Vec<Metric>,
    ) -> Instant {
        let (locked_tx, locked_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let scrape_metrics = Arc::clone(metrics_handle);
        let scrape_counter_ref = counter_ref.clone();
        let scrape_thread = std::thread::spawn(move || {
            let guard = scrape_metrics.read().unwrap();
            let expires_at = guard
                .get(&scrape_counter_ref)
                .expect("counter should exist")
                .1
                .expires_at;
            locked_tx.send(expires_at).unwrap();
            release_rx.recv().unwrap();
        });
        let expires_at = locked_rx.await.unwrap();

        let mut inc_array = EventArray::Metrics(chunk);
        let mut inc_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut inc_array));
        tx.send(inc_array).unwrap();
        // Wait until the exporter has actually sampled `sweep_cutoff` before blocking on the lock.
        cutoff_captured.notified().await;
        assert_eq!(inc_rx.try_recv(), Err(TryRecvError::Empty));

        // Advance the injected clock past the deadline while the scrape still holds the lock.
        let release_time = {
            let mut now = clock.lock().unwrap();
            *now = (*now).max(expires_at + std::time::Duration::from_millis(50));
            *now
        };
        assert_eq!(inc_rx.try_recv(), Err(TryRecvError::Empty));
        release_tx.send(()).unwrap();
        scrape_thread.join().unwrap();

        assert_eq!(inc_rx.await, BatchStatus::Delivered);
        release_time
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_expiration_uses_pre_lock_cutoff_under_scrape_contention() {
        use tokio::sync::{Notify, mpsc};
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let flush_period = std::time::Duration::from_millis(500);
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            flush_period_secs: flush_period,
            ..Default::default()
        };
        let cutoff_captured = Arc::new(Notify::new());
        let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
        let mut sink = PrometheusExporter::new(config);
        sink.cutoff_captured = Some(Arc::clone(&cutoff_captured));
        let sink_clock = Arc::clone(&clock);
        sink.clock = Some(Arc::new(move || *sink_clock.lock().unwrap()));
        let metrics_handle = Arc::clone(&sink.metrics);

        let (tx, rx) = mpsc::unbounded_channel::<EventArray>();
        let sink_handle =
            tokio::spawn(VectorSink::Stream(Box::new(sink)).run(UnboundedReceiverStream::new(rx)));

        let stale = Metric::new(
            "stale_metric",
            MetricKind::Absolute,
            MetricValue::Gauge { value: 1.0 },
        );
        let counter_ref = MetricRef::from_metric(&Metric::new(
            "contended_counter",
            MetricKind::Absolute,
            MetricValue::Counter { value: 0.0 },
        ));
        let make_increment = |value: f64| {
            Metric::new(
                "contended_counter",
                MetricKind::Incremental,
                MetricValue::Counter { value },
            )
        };

        // Record initial counter = 7 alongside a metric that will later become stale.
        let mut init_array = EventArray::Metrics(vec![stale.clone(), make_increment(7.0)]);
        let init_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut init_array));
        tx.send(init_array).unwrap();
        cutoff_captured.notified().await;
        assert_eq!(init_rx.await, BatchStatus::Delivered);

        // Phase 1: An increment arrives before `flush_period` elapses, then waits behind an active
        // scrape until past the series' expiration deadline. Because the pre-lock cutoff is within
        // `flush_period`, the sweep is skipped, the counter increments 7 -> 8 (not reset to 1),
        // and its deadline refreshes from post-lock time rather than losing the scrape wait.
        let release1 = send_while_scrape_holds_lock(
            &metrics_handle,
            &counter_ref,
            &tx,
            &cutoff_captured,
            &clock,
            vec![make_increment(1.0)],
        )
        .await;
        {
            let metrics_after = metrics_handle.read().unwrap();
            let (metric, metadata) = metrics_after
                .get(&counter_ref)
                .expect("counter should survive scrape contention");
            assert_eq!(metric.value(), &MetricValue::Counter { value: 8.0 });
            assert!(metadata.expires_at >= release1 + flush_period);
            assert!(metrics_after.contains_key(&MetricRef::from_metric(&stale)));
        }

        // Phase 2: Now `last_flush` is older than `flush_period` and `stale_metric` is already
        // expired, while `contended_counter` has a fresh deadline from Phase 1. A second increment
        // arrives before `contended_counter` expires and waits behind another scrape until past
        // its deadline. The sweep runs with the pre-lock cutoff, removing `stale_metric` while
        // preserving `contended_counter` (8 -> 10) and refreshing its deadline from post-lock time.
        let release2 = send_while_scrape_holds_lock(
            &metrics_handle,
            &counter_ref,
            &tx,
            &cutoff_captured,
            &clock,
            vec![make_increment(2.0)],
        )
        .await;
        {
            let metrics_after = metrics_handle.read().unwrap();
            assert!(!metrics_after.contains_key(&MetricRef::from_metric(&stale)));
            let (metric, metadata) = metrics_after
                .get(&counter_ref)
                .expect("counter should survive sweep using pre-lock cutoff");
            assert_eq!(metric.value(), &MetricValue::Counter { value: 10.0 });
            assert!(metadata.expires_at >= release2 + flush_period);
        }

        // Phase 3: A histogram ahead of the counter triggers a mid-chunk recheck. The scrape wait
        // must not count towards it, so the counter still survives (10 -> 13).
        let histogram = Metric::new(
            "histogram",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Histogram,
                samples: samples!(1.0 => 1),
            },
        );
        send_while_scrape_holds_lock(
            &metrics_handle,
            &counter_ref,
            &tx,
            &cutoff_captured,
            &clock,
            vec![histogram, make_increment(3.0)],
        )
        .await;
        let value = metrics_handle.read().unwrap()[&counter_ref]
            .0
            .value()
            .clone();
        assert_eq!(value, MetricValue::Counter { value: 13.0 });

        drop(tx);
        sink_handle.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn summary_distribution_preserves_pre_conversion_cutoff_across_expiration() {
        use std::sync::Mutex;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let flush_period = std::time::Duration::from_millis(250);
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            distributions_as_summaries: true,
            flush_period_secs: flush_period,
            ..Default::default()
        };
        let clock = Arc::new(Mutex::new(Instant::now()));
        let advance_to: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let mut sink = PrometheusExporter::new(config);
        let sink_clock = Arc::clone(&clock);
        sink.clock = Some(Arc::new(move || *sink_clock.lock().unwrap()));
        let hook_clock = Arc::clone(&clock);
        let hook_advance = Arc::clone(&advance_to);
        sink.before_convert_distribution = Some(Arc::new(move || {
            if let Some(target) = hook_advance.lock().unwrap().take() {
                *hook_clock.lock().unwrap() = target;
            }
        }));
        let metrics_handle = Arc::clone(&sink.metrics);

        let (tx, rx) = mpsc::unbounded_channel::<EventArray>();
        let sink_handle =
            tokio::spawn(VectorSink::Stream(Box::new(sink)).run(UnboundedReceiverStream::new(rx)));

        let make_summary_dist = |val: f64, rate: u32| {
            Metric::new(
                "slow_summary",
                MetricKind::Incremental,
                MetricValue::Distribution {
                    statistic: StatisticKind::Summary,
                    samples: samples!(val => rate),
                },
            )
        };

        // 1. Seed the accumulated summary sketch (2 samples, sum = 20.0).
        let mut init_array = EventArray::Metrics(vec![make_summary_dist(10.0, 2)]);
        let init_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut init_array));
        tx.send(init_array).unwrap();
        assert_eq!(init_rx.await, BatchStatus::Delivered);
        // Delivery is reported mid-chunk; wait for the chunk to release the lock.
        drop(metrics_handle.read().unwrap());

        let expires_at = {
            let metrics = metrics_handle.read().unwrap();
            assert_eq!(metrics.len(), 1);
            metrics.values().next().unwrap().1.expires_at
        };

        // 2. Simulate summary conversion crossing the series' expiration deadline on an empty
        // chunk. Because the cutoff was captured before conversion, the existing sketch must not
        // be swept away; the new samples (3 samples, sum = 60.0) merge into it (count=5, sum=80.0),
        // and the deadline refreshes from post-lock time.
        let post_expiry = expires_at + std::time::Duration::from_millis(50);
        *advance_to.lock().unwrap() = Some(post_expiry);

        let mut update_array = EventArray::Metrics(vec![make_summary_dist(20.0, 3)]);
        let update_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut update_array));
        tx.send(update_array).unwrap();
        assert_eq!(update_rx.await, BatchStatus::Delivered);

        {
            let metrics = metrics_handle.read().unwrap();
            let (metric, metadata) = metrics.values().next().expect("summary should survive");
            match metric.value() {
                MetricValue::Sketch {
                    sketch: crate::event::metric::MetricSketch::AgentDDSketch(sketch),
                } => {
                    assert_eq!(sketch.count(), 5);
                    assert_eq!(sketch.sum(), Some(80.0));
                }
                other => panic!("expected Sketch, got {other:?}"),
            }
            assert!(metadata.expires_at >= post_expiry + flush_period);
        }

        drop(tx);
        sink_handle.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn summary_cutoff_does_not_shield_later_metrics_from_sweep() {
        use std::sync::Mutex;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let flush_period = std::time::Duration::from_millis(500);
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            distributions_as_summaries: true,
            flush_period_secs: flush_period,
            ..Default::default()
        };
        let clock = Arc::new(Mutex::new(Instant::now()));
        let advance_by: Arc<Mutex<Option<std::time::Duration>>> = Arc::new(Mutex::new(None));
        let mut sink = PrometheusExporter::new(config);
        let sink_clock = Arc::clone(&clock);
        sink.clock = Some(Arc::new(move || *sink_clock.lock().unwrap()));
        let hook_clock = Arc::clone(&clock);
        let hook_advance = Arc::clone(&advance_by);
        sink.before_convert_distribution = Some(Arc::new(move || {
            if let Some(step) = hook_advance.lock().unwrap().take() {
                *hook_clock.lock().unwrap() += step;
            }
        }));
        let metrics_handle = Arc::clone(&sink.metrics);

        let (tx, rx) = mpsc::unbounded_channel::<EventArray>();
        let sink_handle =
            tokio::spawn(VectorSink::Stream(Box::new(sink)).run(UnboundedReceiverStream::new(rx)));

        let counter = |value: f64| {
            Metric::new(
                "idle_counter",
                MetricKind::Incremental,
                MetricValue::Counter { value },
            )
        };
        let summary = Metric::new(
            "slow_summary",
            MetricKind::Incremental,
            MetricValue::Distribution {
                statistic: StatisticKind::Summary,
                samples: samples!(1.0 => 1),
            },
        );

        let mut init_array = EventArray::Metrics(vec![counter(5.0)]);
        let init_rx = BatchNotifier::apply_to(std::slice::from_mut(&mut init_array));
        tx.send(init_array).unwrap();
        assert_eq!(init_rx.await, BatchStatus::Delivered);
        // Delivery is reported mid-chunk; wait for the chunk to release the lock.
        drop(metrics_handle.read().unwrap());

        // The counter idles for most of its window. Converting the summary then crosses its
        // deadline and the sweep interval, so the counter's next increment must start from zero.
        *clock.lock().unwrap() += std::time::Duration::from_millis(400);
        *advance_by.lock().unwrap() = Some(std::time::Duration::from_millis(200));
        let mut array = EventArray::Metrics(vec![summary, counter(1.0)]);
        let rx_done = BatchNotifier::apply_to(std::slice::from_mut(&mut array));
        tx.send(array).unwrap();
        assert_eq!(rx_done.await, BatchStatus::Delivered);

        {
            let metrics = metrics_handle.read().unwrap();
            let counter_ref = MetricRef::from_metric(&Metric::new(
                "idle_counter",
                MetricKind::Absolute,
                MetricValue::Counter { value: 0.0 },
            ));
            let (metric, _) = metrics
                .get(&counter_ref)
                .expect("counter should be re-created");
            assert_eq!(metric.value(), &MetricValue::Counter { value: 1.0 });
        }

        drop(tx);
        sink_handle.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_histogram_resweeps_before_later_metrics_in_chunk() {
        let distribution = || MetricValue::Distribution {
            statistic: StatisticKind::Histogram,
            samples: samples!(1.0 => 1),
        };
        let aggregated = MetricValue::AggregatedHistogram {
            buckets: buckets!(1.0 => 1),
            count: 1,
            sum: Some(1.0),
        };

        // First conversion, in-place merge into an existing histogram, and pre-aggregated input.
        assert_resweep_after_slow_histogram(distribution(), false).await;
        assert_resweep_after_slow_histogram(distribution(), true).await;
        assert_resweep_after_slow_histogram(aggregated, false).await;
    }

    async fn assert_resweep_after_slow_histogram(value: MetricValue, seed_histogram: bool) {
        use std::sync::Mutex;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::UnboundedReceiverStream;

        let (_guard, address) = next_addr();
        let millis = std::time::Duration::from_millis;
        let flush_period = millis(500);
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            flush_period_secs: flush_period,
            ..Default::default()
        };
        let start = Instant::now();
        let clock = Arc::new(Mutex::new(start));
        let slow_steps = Arc::new(Mutex::new(Vec::new()));
        let mut sink = PrometheusExporter::new(config);
        let sink_clock = Arc::clone(&clock);
        sink.clock = Some(Arc::new(move || *sink_clock.lock().unwrap()));
        let hook_clock = Arc::clone(&clock);
        let hook_steps = Arc::clone(&slow_steps);
        sink.on_record_histogram = Some(Arc::new(move || {
            if let Some(step) = hook_steps.lock().unwrap().pop() {
                *hook_clock.lock().unwrap() += step;
            }
        }));
        let metrics_handle = Arc::clone(&sink.metrics);

        let (tx, rx) = mpsc::unbounded_channel::<EventArray>();
        let sink_handle =
            tokio::spawn(VectorSink::Stream(Box::new(sink)).run(UnboundedReceiverStream::new(rx)));
        let send_chunk = async |metrics: Vec<Metric>| {
            let mut array = EventArray::Metrics(metrics);
            let done = BatchNotifier::apply_to(std::slice::from_mut(&mut array));
            tx.send(array).unwrap();
            assert_eq!(done.await, BatchStatus::Delivered);
            // Delivery is reported mid-chunk; wait for the chunk to release the lock.
            drop(metrics_handle.read().unwrap());
        };

        let counter = |name: &str, value: f64| {
            Metric::new(
                name.to_owned(),
                MetricKind::Incremental,
                MetricValue::Counter { value },
            )
        };
        let histogram = || Metric::new("slow_histogram", MetricKind::Incremental, value.clone());

        let mut seed = vec![counter("idle", 5.0)];
        if seed_histogram {
            seed.push(histogram());
        }
        send_chunk(seed).await;
        *clock.lock().unwrap() = start + millis(300);
        send_chunk(vec![counter("early", 5.0), counter("bystander", 5.0)]).await;

        // The first histogram moves the clock from 400ms to 600ms, past both the sweep interval
        // and the deadline of `idle`. The second one moves it on to 650ms.
        *clock.lock().unwrap() = start + millis(400);
        *slow_steps.lock().unwrap() = vec![millis(50), millis(200)];
        send_chunk(vec![
            counter("early", 1.0),
            histogram(),
            counter("idle", 1.0),
            histogram(),
        ])
        .await;
        assert_eq!(*clock.lock().unwrap(), start + millis(650));

        {
            let metrics = metrics_handle.read().unwrap();
            let entry = |name: &str| {
                let (metric, metadata) = metrics
                    .get(&MetricRef::from_metric(&counter(name, 0.0)))
                    .expect("counter should exist");
                (metric.value().clone(), metadata.expires_at - start)
            };
            // Recorded before the slow histogram: survives with a TTL from after it.
            assert_eq!(
                entry("early"),
                (MetricValue::Counter { value: 6.0 }, millis(1100))
            );
            // Expired during the slow histogram: swept, so its next increment starts from zero.
            assert_eq!(
                entry("idle"),
                (MetricValue::Counter { value: 1.0 }, millis(1150))
            );
            // Not in the chunk: indices shifted by the sweep must not refresh it.
            assert_eq!(
                entry("bystander"),
                (MetricValue::Counter { value: 5.0 }, millis(800))
            );
        }

        drop(tx);
        sink_handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn summary_distributions_batch_in_single_lock_when_expiration_disabled() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_guard, address) = next_addr();
        let config = PrometheusExporterConfig {
            address,
            tls: None,
            distributions_as_summaries: true,
            flush_period_secs: std::time::Duration::ZERO,
            ..Default::default()
        };
        let sink = PrometheusExporter::new(config);
        let metrics_handle = Arc::clone(&sink.metrics);

        let batch: Vec<Metric> = (0..MAX_BATCH_EVENTS)
            .map(|idx| {
                Metric::new(
                    format!("summary_batch_{idx}"),
                    MetricKind::Incremental,
                    MetricValue::Distribution {
                        statistic: StatisticKind::Summary,
                        samples: samples!(1.0 => 1, 2.0 => 2, 3.0 => 1),
                    },
                )
            })
            .collect();
        let mut array = EventArray::Metrics(batch);
        let mut rx = BatchNotifier::apply_to(std::slice::from_mut(&mut array));

        let done = Arc::new(AtomicBool::new(false));
        let partial_seen = Arc::new(AtomicBool::new(false));
        let reader_metrics = Arc::clone(&metrics_handle);
        let reader_done = Arc::clone(&done);
        let reader_partial = Arc::clone(&partial_seen);
        let reader = std::thread::spawn(move || {
            while !reader_done.load(Ordering::Acquire) {
                let len = reader_metrics.read().unwrap().len();
                if len > 0 && len < MAX_BATCH_EVENTS {
                    reader_partial.store(true, Ordering::Release);
                    break;
                }
                std::thread::yield_now();
            }
        });

        VectorSink::Stream(Box::new(sink))
            .run(stream::iter(vec![array]))
            .await
            .unwrap();

        done.store(true, Ordering::Release);
        reader.join().unwrap();

        assert_eq!(rx.try_recv(), Ok(BatchStatus::Delivered));
        assert!(
            !partial_seen.load(Ordering::Acquire),
            "all {MAX_BATCH_EVENTS} summary distributions should commit in one write lock when expiration is disabled"
        );
        let metrics_after = metrics_handle.read().unwrap();
        assert_eq!(metrics_after.len(), MAX_BATCH_EVENTS);
        assert!(
            metrics_after
                .values()
                .all(|(metric, _)| matches!(metric.value(), MetricValue::Sketch { .. }))
        );
    }
}

#[cfg(all(test, feature = "prometheus-integration-tests"))]
mod integration_tests {
    #![allow(clippy::print_stdout)] // tests
    #![allow(clippy::print_stderr)] // tests
    #![allow(clippy::dbg_macro)] // tests

    use chrono::Utc;
    use futures::{future::ready, stream};
    use http_body_util::BodyExt as _;
    use serde_json::Value;
    use tokio::{sync::mpsc, time};
    use tokio_stream::wrappers::UnboundedReceiverStream;

    use super::*;
    use crate::{
        config::ProxyConfig,
        http::HttpClient,
        test_util::{
            components::{SINK_TAGS, run_and_assert_sink_compliance},
            trace_init,
        },
    };

    fn sink_exporter_address() -> String {
        std::env::var("SINK_EXPORTER_ADDRESS").unwrap_or_else(|_| "127.0.0.1:9101".into())
    }

    fn prometheus_address() -> String {
        std::env::var("PROMETHEUS_ADDRESS").unwrap_or_else(|_| "localhost:9090".into())
    }

    async fn fetch_exporter_body() -> String {
        let url = format!("http://{}/metrics", sink_exporter_address());
        let request = http::Request::get(url)
            .body(vector_http::empty_body())
            .expect("Error creating request.");
        let proxy = ProxyConfig::default();
        let result = HttpClient::new(MaybeTlsSettings::Raw(()), &proxy)
            .unwrap()
            .send(request)
            .await
            .expect("Could not send request");
        let result = result
            .into_body()
            .collect()
            .await
            .expect("Error fetching body")
            .to_bytes();
        String::from_utf8_lossy(&result).to_string()
    }

    async fn prometheus_query(query: &str) -> Value {
        let url = format!("http://{}/api/v1/query?query={query}", prometheus_address());
        let request = http::Request::post(url)
            .body(vector_http::empty_body())
            .expect("Error creating request.");
        let proxy = ProxyConfig::default();
        let result = HttpClient::new(MaybeTlsSettings::Raw(()), &proxy)
            .unwrap()
            .send(request)
            .await
            .expect("Could not fetch query");
        let result = result
            .into_body()
            .collect()
            .await
            .expect("Error fetching body")
            .to_bytes();
        let result = String::from_utf8_lossy(&result);
        serde_json::from_str(result.as_ref()).expect("Invalid JSON from prometheus")
    }

    #[tokio::test]
    async fn prometheus_metrics() {
        trace_init();

        prometheus_scrapes_metrics().await;
        time::sleep(time::Duration::from_millis(500)).await;
        reset_on_flush_period().await;
        expire_on_flush_period().await;
        never_expire_when_flush_period_disabled().await;
    }

    async fn prometheus_scrapes_metrics() {
        let start = Utc::now().timestamp();

        let config = PrometheusExporterConfig {
            address: sink_exporter_address().parse().unwrap(),
            flush_period_secs: Duration::from_secs(2),
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (name, event) = tests::create_metric_gauge(None, 123.4);
        let (_, delayed_event) = tests::create_metric_gauge(Some("delayed".to_string()), 123.4);

        run_and_assert_sink_compliance(
            sink,
            stream::once(ready(event)).chain(stream::once(async move {
                // Wait a bit for the prometheus server to scrape the metrics
                time::sleep(time::Duration::from_secs(2)).await;
                delayed_event
            })),
            &SINK_TAGS,
        )
        .await;

        // Now try to download them from prometheus
        let result = prometheus_query(&name).await;

        let data = &result["data"]["result"][0];
        assert_eq!(data["metric"]["__name__"], Value::String(name));
        assert_eq!(
            data["metric"]["instance"],
            Value::String(sink_exporter_address())
        );
        assert_eq!(
            data["metric"]["some_tag"],
            Value::String("some_value".into())
        );
        #[expect(clippy::cast_precision_loss, reason = "Unix seconds fit f64.")]
        let start_timestamp = start as f64;
        assert!(data["value"][0].as_f64().unwrap() >= start_timestamp);
        assert_eq!(data["value"][1], Value::String("123.4".into()));
    }

    async fn reset_on_flush_period() {
        let config = PrometheusExporterConfig {
            address: sink_exporter_address().parse().unwrap(),
            flush_period_secs: Duration::from_secs(3),
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let input_events = UnboundedReceiverStream::new(rx);

        let input_events = input_events.map(Into::into);
        let sink_handle = tokio::spawn(async move { sink.run(input_events).await.unwrap() });

        // Create two sets with different names but the same size.
        let (name1, event) = tests::create_metric_set(None, vec!["0", "1", "2"]);
        tx.send(event).expect("Failed to send.");
        let (name2, event) = tests::create_metric_set(None, vec!["3", "4", "5"]);
        tx.send(event).expect("Failed to send.");

        // Wait for the Prometheus server to scrape them, and then query it to ensure both metrics
        // have their correct set size value.
        time::sleep(time::Duration::from_secs(2)).await;

        // Now query Prometheus to make sure we see them there.
        let result = prometheus_query(&name1).await;
        assert_eq!(
            result["data"]["result"][0]["value"][1],
            Value::String("3".into())
        );
        let result = prometheus_query(&name2).await;
        assert_eq!(
            result["data"]["result"][0]["value"][1],
            Value::String("3".into())
        );

        // Wait a few more seconds to ensure that the two original sets have logically expired.
        // We'll update `name2` but not `name1`, which should lead to both being expired, but
        // `name2` being recreated with two values only, while `name1` is entirely gone.
        time::sleep(time::Duration::from_secs(3)).await;

        let (name2, event) = tests::create_metric_set(Some(name2), vec!["8", "9"]);
        tx.send(event).expect("Failed to send.");

        // Again, wait for the Prometheus server to scrape the metrics, and then query it again.
        time::sleep(time::Duration::from_secs(2)).await;
        let result = prometheus_query(&name1).await;
        assert_eq!(result["data"]["result"][0]["value"][1], Value::Null);
        let result = prometheus_query(&name2).await;
        assert_eq!(
            result["data"]["result"][0]["value"][1],
            Value::String("2".into())
        );

        drop(tx);
        sink_handle.await.unwrap();
    }

    async fn expire_on_flush_period() {
        let config = PrometheusExporterConfig {
            address: sink_exporter_address().parse().unwrap(),
            flush_period_secs: Duration::from_secs(3),
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let input_events = UnboundedReceiverStream::new(rx);

        let input_events = input_events.map(Into::into);
        let sink_handle = tokio::spawn(async move { sink.run(input_events).await.unwrap() });

        // metrics that will not be updated for a full flush period and therefore should expire
        let (name1, event) = tests::create_metric_set(None, vec!["42"]);
        tx.send(event).expect("Failed to send.");
        let (name2, event) = tests::create_metric_gauge(None, 100.0);
        tx.send(event).expect("Failed to send.");

        // Wait a bit for the sink to process the events
        time::sleep(time::Duration::from_secs(1)).await;

        // Exporter should present both metrics at first
        let body = fetch_exporter_body().await;
        assert!(body.contains(&name1));
        assert!(body.contains(&name2));

        // Wait long enough to put us past flush_period_secs for the metric that wasn't updated
        for _ in 0..7 {
            // Update the first metric, ensuring it doesn't expire
            let (_, event) = tests::create_metric_set(Some(name1.clone()), vec!["43"]);
            tx.send(event).expect("Failed to send.");

            // Wait a bit for time to pass
            time::sleep(time::Duration::from_secs(1)).await;
        }

        // Exporter should present only the one that got updated
        let body = fetch_exporter_body().await;
        assert!(body.contains(&name1));
        assert!(!body.contains(&name2));

        drop(tx);
        sink_handle.await.unwrap();
    }

    async fn never_expire_when_flush_period_disabled() {
        let config = PrometheusExporterConfig {
            address: sink_exporter_address().parse().unwrap(),
            // A flush period of zero disables metric expiration entirely.
            flush_period_secs: Duration::from_secs(0),
            ..Default::default()
        };
        let (sink, _) = SinkConfig::build(&config, SinkContext::default())
            .await
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let input_events = UnboundedReceiverStream::new(rx);

        let input_events = input_events.map(Into::into);
        let sink_handle = tokio::spawn(async move { sink.run(input_events).await.unwrap() });

        // This metric is never updated again after this point. With expiration disabled it
        // should still be present long after it would normally have expired.
        let (name, event) = tests::create_metric_set(None, vec!["42"]);
        tx.send(event).expect("Failed to send.");

        // Wait a bit for the sink to process the event.
        time::sleep(time::Duration::from_secs(1)).await;

        let body = fetch_exporter_body().await;
        assert!(body.contains(&name));

        // Wait well past what would be the default/any reasonable flush period, sending other
        // metrics along the way to trigger sweeps that would otherwise remove `name`.
        for _ in 0..5 {
            let (_, event) = tests::create_metric_gauge(None, 1.0);
            tx.send(event).expect("Failed to send.");

            time::sleep(time::Duration::from_secs(1)).await;
        }

        let body = fetch_exporter_body().await;
        assert!(body.contains(&name));

        drop(tx);
        sink_handle.await.unwrap();
    }
}
