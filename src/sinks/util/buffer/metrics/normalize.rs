use std::{
    marker::PhantomData,
    time::{Duration, Instant},
};

use indexmap::IndexMap;
use lru::LruCache;
use serde_with::serde_as;
use snafu::Snafu;
use vector_config_macros::configurable_component;
use vector_lib::{
    ByteSizeOf,
    event::{
        EventMetadata, Metric, MetricKind,
        metric::{MetricData, MetricSeries},
    },
};

#[derive(Debug, Snafu, PartialEq, Eq)]
pub enum NormalizerError {
    #[snafu(display("`max_bytes` must be greater than zero"))]
    InvalidMaxBytes,
    #[snafu(display("`max_events` must be greater than zero"))]
    InvalidMaxEvents,
    #[snafu(display("`time_to_live` must be greater than zero"))]
    InvalidTimeToLive,
}

/// Defines behavior for creating the `MetricNormalizer`
#[serde_as]
#[configurable_component]
#[derive(Clone, Copy, Debug, Default)]
pub struct NormalizerConfig<D: NormalizerSettings + Clone> {
    /// The maximum size in bytes of the events in the metrics normalizer cache, excluding cache overhead.
    #[serde(default = "default_max_bytes::<D>")]
    #[configurable(metadata(docs::type_unit = "bytes"))]
    pub max_bytes: Option<usize>,

    /// The maximum number of events of the metrics normalizer cache
    #[serde(default = "default_max_events::<D>")]
    #[configurable(metadata(docs::type_unit = "events"))]
    pub max_events: Option<usize>,

    /// The maximum age of a metric not being updated before it is evicted from the metrics normalizer cache.
    #[serde(default = "default_time_to_live::<D>")]
    #[configurable(metadata(docs::type_unit = "seconds"))]
    #[configurable(metadata(docs::human_name = "Time To Live"))]
    pub time_to_live: Option<u64>,

    #[serde(skip)]
    pub _d: PhantomData<D>,
}

const fn default_max_bytes<D: NormalizerSettings>() -> Option<usize> {
    D::MAX_BYTES
}

const fn default_max_events<D: NormalizerSettings>() -> Option<usize> {
    D::MAX_EVENTS
}

const fn default_time_to_live<D: NormalizerSettings>() -> Option<u64> {
    D::TIME_TO_LIVE
}

impl<D: NormalizerSettings + Clone> NormalizerConfig<D> {
    /// Applies defaults and validates the cache limits.
    ///
    /// # Errors
    ///
    /// Returns an error if any configured limit is zero.
    pub fn validate(&self) -> Result<NormalizerConfig<D>, NormalizerError> {
        let config = NormalizerConfig::<D> {
            max_bytes: self.max_bytes.or(D::MAX_BYTES),
            max_events: self.max_events.or(D::MAX_EVENTS),
            time_to_live: self.time_to_live.or(D::TIME_TO_LIVE),
            _d: PhantomData,
        };
        match (config.max_bytes, config.max_events, config.time_to_live) {
            (Some(0), _, _) => Err(NormalizerError::InvalidMaxBytes),
            (_, Some(0), _) => Err(NormalizerError::InvalidMaxEvents),
            (_, _, Some(0)) => Err(NormalizerError::InvalidTimeToLive),
            _ => Ok(config),
        }
    }

    #[must_use]
    pub const fn into_settings(self) -> MetricSetSettings {
        MetricSetSettings {
            max_bytes: self.max_bytes,
            max_series: self.max_events,
            time_to_live: self.time_to_live,
        }
    }
}

pub trait NormalizerSettings {
    const MAX_EVENTS: Option<usize>;
    const MAX_BYTES: Option<usize>;
    const TIME_TO_LIVE: Option<u64>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultNormalizerSettings;

impl NormalizerSettings for DefaultNormalizerSettings {
    const MAX_EVENTS: Option<usize> = None;
    const MAX_BYTES: Option<usize> = None;
    const TIME_TO_LIVE: Option<u64> = None;
}

/// Normalizes metrics according to a set of rules.
///
/// Depending on the system in which they are being sent to, metrics may have to be modified in order to fit the data
/// model or constraints placed on that system.  Typically, this boils down to whether or not the system can accept
/// absolute metrics or incremental metrics: the latest value of a metric, or the delta between the last time the
/// metric was observed and now, respective. Other rules may need to be applied, such as dropping metrics of a specific
/// type that the system does not support.
///
/// The trait provides a simple interface to apply this logic uniformly, given a reference to a simple state container
/// that allows tracking the necessary information of a given metric over time. As well, given the optional return, it
/// composes nicely with iterators (i.e. using `filter_map`) in order to filter metrics within existing
/// iterator/stream-based approaches.
pub trait MetricNormalize {
    /// Normalizes the metric against the given state.
    ///
    /// If the metric was normalized successfully, `Some(metric)` will be returned. Otherwise, `None` is returned.
    ///
    /// In some cases, a metric may be successfully added/tracked within the given state, but due to the normalization
    /// logic, it cannot yet be emitted. An example of this is normalizing all metrics to be incremental.
    ///
    /// In this example, if an incoming metric is already incremental, it can be passed through unchanged.  If the
    /// incoming metric is absolute, however, we need to see it at least twice in order to calculate the incremental
    /// delta necessary to emit an incremental version. This means that the first time an absolute metric is seen,
    /// `normalize` would return `None`, and the subsequent calls would return `Some(metric)`.
    ///
    /// However, a metric may simply not be supported by a normalization implementation, and so `None` may or may not be
    /// a common return value. This behavior is, thus, implementation defined.
    fn normalize(&mut self, state: &mut MetricSet, metric: Metric) -> Option<Metric>;
}

/// A self-contained metric normalizer.
///
/// The normalization state is stored internally, and it can only be created from a normalizer implementation that is
/// either `Default` or is constructed ahead of time, so it is primarily useful for constructing a usable normalizer
/// via implicit conversion methods or when no special parameters are required for configuring the underlying normalizer.
pub struct MetricNormalizer<N> {
    state: MetricSet,
    normalizer: N,
}

impl<N> MetricNormalizer<N> {
    /// Creates a new normalizer with the given configuration.
    ///
    /// # Panics
    ///
    /// Panics if any configured cache limit is zero.
    pub fn with_config<D: NormalizerSettings + Clone>(
        normalizer: N,
        config: &NormalizerConfig<D>,
    ) -> Self {
        let settings = config
            .validate()
            .unwrap_or_else(|e| panic!("Invalid cache settings: {e:?}"))
            .into_settings();
        Self {
            state: MetricSet::new(settings),
            normalizer,
        }
    }

    /// Creates a new normalizer with a time-to-live policy.
    pub fn with_ttl(normalizer: N, ttl: Duration) -> Self {
        Self {
            state: MetricSet::with_policies(None, Some(TtlPolicy::new(ttl))),
            normalizer,
        }
    }

    /// Gets a mutable reference to the current metric state for this normalizer.
    pub const fn get_state_mut(&mut self) -> &mut MetricSet {
        &mut self.state
    }
}

impl<N: MetricNormalize> MetricNormalizer<N> {
    /// Normalizes the metric against the internal normalization state.
    ///
    /// For more information about normalization, see the documentation for [`MetricNormalize::normalize`].
    pub fn normalize(&mut self, metric: Metric) -> Option<Metric> {
        self.normalizer.normalize(&mut self.state, metric)
    }
}

impl<N: Default> Default for MetricNormalizer<N> {
    fn default() -> Self {
        Self {
            state: MetricSet::default(),
            normalizer: N::default(),
        }
    }
}

impl<N> From<N> for MetricNormalizer<N> {
    fn from(normalizer: N) -> Self {
        Self {
            state: MetricSet::default(),
            normalizer,
        }
    }
}

/// Represents a stored metric entry with its data, metadata, and timestamp.
#[derive(Clone, Debug)]
pub struct MetricEntry {
    /// The metric data containing the value and kind
    pub data: MetricData,
    /// Event metadata associated with this metric
    pub metadata: EventMetadata,
    /// Optional timestamp for TTL tracking
    pub timestamp: Option<Instant>,
}

impl ByteSizeOf for MetricEntry {
    fn allocated_bytes(&self) -> usize {
        self.data.allocated_bytes() + self.metadata.allocated_bytes()
    }
}

impl MetricEntry {
    /// Creates a new `MetricEntry` with the given data, metadata, and timestamp.
    #[must_use]
    pub const fn new(
        data: MetricData,
        metadata: EventMetadata,
        timestamp: Option<Instant>,
    ) -> Self {
        Self {
            data,
            metadata,
            timestamp,
        }
    }

    /// Creates a new `MetricEntry` from a Metric.
    #[must_use]
    pub fn from_metric(metric: Metric, timestamp: Option<Instant>) -> (MetricSeries, Self) {
        let (series, data, metadata) = metric.into_parts();
        let entry = Self::new(data, metadata, timestamp);
        (series, entry)
    }

    /// Converts this entry back to a Metric with the given series.
    #[must_use]
    pub fn into_metric(self, series: MetricSeries) -> Metric {
        Metric::from_parts(series, self.data, self.metadata)
    }

    /// Updates this entry's timestamp.
    pub const fn update_timestamp(&mut self, timestamp: Option<Instant>) {
        self.timestamp = timestamp;
    }

    /// Checks if this entry has expired based on the given TTL and reference time.
    ///
    /// Using a provided reference time ensures consistency across multiple expiration checks.
    #[must_use]
    pub fn is_expired(&self, ttl: Duration, reference_time: Instant) -> bool {
        match self.timestamp {
            Some(ts) => reference_time.duration_since(ts) >= ttl,
            None => false,
        }
    }
}

/// Configuration for capacity-based eviction (memory and/or entry count limits).
#[derive(Clone, Debug)]
pub struct CapacityPolicy {
    /// Maximum memory usage in bytes
    pub max_bytes: Option<usize>,
    /// Maximum number of distinct metric series
    pub max_series: Option<usize>,
    /// Current memory usage tracking
    current_memory: usize,
}

impl CapacityPolicy {
    /// Creates a new capacity policy with both memory and entry limits.
    #[must_use]
    pub const fn new(max_bytes: Option<usize>, max_series: Option<usize>) -> Self {
        Self {
            max_bytes,
            max_series,
            current_memory: 0,
        }
    }

    /// Gets the current memory usage.
    #[must_use]
    pub const fn current_memory(&self) -> usize {
        self.current_memory
    }

    /// Updates memory tracking when an entry is removed.
    const fn remove_memory(&mut self, bytes: usize) {
        self.current_memory = self.current_memory.saturating_sub(bytes);
    }

    /// Frees the memory for an item if `max_bytes` is set.
    /// Only calculates and tracks memory when `max_bytes` is specified.
    pub fn free_item(&mut self, series: &MetricSeries, entry: &MetricEntry) {
        if self.max_bytes.is_some() {
            let freed_memory = self.item_size(series, entry);
            self.remove_memory(freed_memory);
        }
    }

    /// Updates memory tracking.
    const fn replace_memory(&mut self, old_bytes: usize, new_bytes: usize) {
        self.current_memory = self
            .current_memory
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
    }

    /// Checks if the current state exceeds memory limits.
    const fn exceeds_memory_limit(&self) -> bool {
        if let Some(max_bytes) = self.max_bytes {
            self.current_memory > max_bytes
        } else {
            false
        }
    }

    /// Checks if the given entry count exceeds entry limits.
    const fn exceeds_entry_limit(&self, entry_count: usize) -> bool {
        if let Some(max_series) = self.max_series {
            entry_count > max_series
        } else {
            false
        }
    }

    /// Returns true if any limits are currently exceeded.
    const fn needs_eviction(&self, entry_count: usize) -> bool {
        self.exceeds_memory_limit() || self.exceeds_entry_limit(entry_count)
    }

    /// Gets the total memory size of entry/series, excluding LRU cache overhead.
    #[must_use]
    pub fn item_size(&self, series: &MetricSeries, entry: &MetricEntry) -> usize {
        entry.allocated_bytes() + series.allocated_bytes()
    }
}

#[derive(Clone, Debug)]
pub struct TtlPolicy {
    /// Time-to-live for entries
    pub ttl: Duration,
    /// How often to run cleanup
    pub cleanup_interval: Duration,
    /// Last time cleanup was performed
    pub(crate) last_cleanup: Instant,
}

/// Configuration for automatic cleanup of expired entries.
impl TtlPolicy {
    /// Creates a new TTL policy with the given duration.
    /// Cleanup interval defaults to TTL/10 with a 10-second minimum.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            cleanup_interval: ttl.div_f32(10.0).max(Duration::from_secs(10)),
            last_cleanup: Instant::now(),
        }
    }

    /// Checks if it's time to run cleanup.
    ///
    /// Returns `Some(current_time)` if cleanup should be performed, None otherwise.
    #[must_use]
    pub fn should_cleanup(&self) -> Option<Instant> {
        let now = Instant::now();
        if now.duration_since(self.last_cleanup) >= self.cleanup_interval {
            Some(now)
        } else {
            None
        }
    }

    /// Marks cleanup as having been performed with the provided timestamp.
    pub const fn mark_cleanup_done(&mut self, now: Instant) {
        self.last_cleanup = now;
    }
}

/// Capacity and expiration settings for a `MetricSet`.
///
/// `max_bytes` and `max_series` are eviction limits, not batch sizes: setting either one switches
/// the set to LRU storage, which costs more on every lookup.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricSetSettings {
    /// Maximum size in bytes of the stored series, excluding cache overhead.
    pub max_bytes: Option<usize>,
    /// Maximum number of distinct metric series.
    pub max_series: Option<usize>,
    /// Seconds after the last update before a series expires.
    pub time_to_live: Option<u64>,
}

/// Inner storage for `MetricSet`.
///
/// Uses `IndexMap` when no capacity eviction policy is configured — avoiding the
/// per-access LRU bookkeeping (pointer chasing in a doubly-linked list) that
/// `LruCache::get_mut` performs unconditionally.  `LruCache` is used only when a
/// capacity policy is set, so that LRU eviction order is maintained correctly.
#[derive(Clone, Debug)]
enum MetricSetInner {
    /// Unbounded storage with no eviction.  Hash-map lookup only, no LRU overhead.
    Unbounded(IndexMap<MetricSeries, MetricEntry>),
    /// Bounded storage with LRU eviction semantics.
    Bounded(LruCache<MetricSeries, MetricEntry>),
}

impl MetricSetInner {
    fn len(&self) -> usize {
        match self {
            Self::Unbounded(m) => m.len(),
            Self::Bounded(m) => m.len(),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Unbounded(m) => m.is_empty(),
            Self::Bounded(m) => m.is_empty(),
        }
    }

    /// Returns a mutable reference to the entry.
    ///
    /// For `Unbounded` this is a plain hash-map lookup.
    /// For `Bounded` this also promotes the entry to the MRU end of the LRU list.
    fn get_mut(&mut self, key: &MetricSeries) -> Option<&mut MetricEntry> {
        match self {
            Self::Unbounded(m) => m.get_mut(key),
            Self::Bounded(m) => m.get_mut(key),
        }
    }

    /// Inserts or replaces an entry, returning the previous value if any.
    fn put(&mut self, key: MetricSeries, value: MetricEntry) -> Option<MetricEntry> {
        match self {
            Self::Unbounded(m) => m.insert(key, value),
            Self::Bounded(m) => m.put(key, value),
        }
    }

    /// Removes an entry by key, returning it if present.
    fn pop(&mut self, key: &MetricSeries) -> Option<MetricEntry> {
        match self {
            // swap_remove is O(1) vs shift_remove's O(n); insertion order is not required here.
            Self::Unbounded(m) => m.swap_remove(key),
            Self::Bounded(m) => m.pop(key),
        }
    }

    fn iter(&self) -> MetricSetIter<'_> {
        match self {
            Self::Unbounded(m) => MetricSetIter::Unbounded(m.iter()),
            Self::Bounded(m) => MetricSetIter::Bounded(m.iter()),
        }
    }
}

enum MetricSetIter<'a> {
    Unbounded(indexmap::map::Iter<'a, MetricSeries, MetricEntry>),
    Bounded(lru::Iter<'a, MetricSeries, MetricEntry>),
}

impl<'a> Iterator for MetricSetIter<'a> {
    type Item = (&'a MetricSeries, &'a MetricEntry);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Unbounded(it) => it.next(),
            Self::Bounded(it) => it.next(),
        }
    }
}

/// Dual-limit cache for metric normalization with optional capacity and TTL policies.
///
/// Uses `IndexMap` internally when no capacity eviction policy is configured, avoiding
/// the per-access LRU pointer-manipulation overhead of `LruCache`. Switches to
/// `LruCache` only when a `max_bytes` or `max_series` capacity policy is set, so that
/// LRU eviction ordering is preserved for those cases.
#[derive(Clone, Debug)]
pub struct MetricSet {
    inner: MetricSetInner,
    /// Optional capacity policy for memory and/or entry count limits
    capacity_policy: Option<CapacityPolicy>,
    /// Optional TTL policy for time-based expiration
    ttl_policy: Option<TtlPolicy>,
}

impl MetricSet {
    /// Creates a new `MetricSet` with the given settings.
    #[must_use]
    pub fn new(settings: MetricSetSettings) -> Self {
        // Create capacity policy if any capacity limit is set
        let capacity_policy = match (settings.max_bytes, settings.max_series) {
            (None, None) => None,
            (max_bytes, max_series) => Some(CapacityPolicy::new(max_bytes, max_series)),
        };

        // Create TTL policy if time-to-live is set
        let ttl_policy = settings
            .time_to_live
            .map(|ttl| TtlPolicy::new(Duration::from_secs(ttl)));

        Self::with_policies(capacity_policy, ttl_policy)
    }

    /// Creates a new `MetricSet` with the given policies.
    #[must_use]
    pub fn with_policies(
        capacity_policy: Option<CapacityPolicy>,
        ttl_policy: Option<TtlPolicy>,
    ) -> Self {
        // Use LruCache only when a capacity policy requires LRU eviction ordering.
        // Without a capacity policy, IndexMap avoids the per-access LRU overhead.
        let inner = if capacity_policy.is_some() {
            MetricSetInner::Bounded(LruCache::unbounded())
        } else {
            MetricSetInner::Unbounded(IndexMap::default())
        };
        Self {
            inner,
            capacity_policy,
            ttl_policy,
        }
    }

    /// Gets the current capacity policy.
    #[must_use]
    pub const fn capacity_policy(&self) -> Option<&CapacityPolicy> {
        self.capacity_policy.as_ref()
    }

    /// Gets the current TTL policy.
    #[must_use]
    pub const fn ttl_policy(&self) -> Option<&TtlPolicy> {
        self.ttl_policy.as_ref()
    }

    /// Gets a mutable reference to the TTL policy configuration.
    pub const fn ttl_policy_mut(&mut self) -> Option<&mut TtlPolicy> {
        self.ttl_policy.as_mut()
    }

    /// Gets the current number of entries in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true if the cache contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Gets the current memory usage in bytes.
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.capacity_policy
            .as_ref()
            .map_or(0, |cp| cp.current_memory() as u64)
    }

    /// Returns `Some(Instant::now())` if TTL tracking is enabled, else `None`.
    ///
    /// The clock is only read when a `ttl_policy` is actually configured, so call sites that
    /// never enable `expire_metrics_secs` (the default, and the common case for the many other
    /// sinks that share this normalizer) pay no extra cost per metric. The returned value
    /// doubles as both the "now" used for per-access staleness checks (`get_fresh_mut`) and the
    /// timestamp stored on cache entries, since both are only meaningful when TTL is enabled.
    fn now_if_ttl_enabled(&self) -> Option<Instant> {
        self.ttl_policy.as_ref().map(|_| Instant::now())
    }

    /// Returns a mutable reference to the entry for `series`, treating an entry that has
    /// already exceeded the configured TTL as absent.
    ///
    /// `maybe_cleanup` only sweeps the whole cache periodically (at most once per
    /// `TtlPolicy::cleanup_interval`, which is clamped to at least 10 seconds), so an
    /// individual entry can remain in the map for a while after it has technically expired.
    /// Without this check, a series that reappears after `expire_metrics_secs` has elapsed —
    /// but before the next sweep — would be normalized against its stale baseline, producing a
    /// bogus delta instead of being treated as a new series. This evicts such an entry
    /// immediately so callers always see `None` for it, exactly as if it had never been seen.
    ///
    /// `now` must come from `now_if_ttl_enabled`; passing `None` (as happens whenever TTL isn't
    /// configured) skips the staleness check entirely, since there is nothing to expire against.
    fn get_fresh_mut(
        &mut self,
        series: &MetricSeries,
        now: Option<Instant>,
    ) -> Option<&mut MetricEntry> {
        if let Some(now) = now
            && let Some(ttl) = self.ttl_policy.as_ref().map(|policy| policy.ttl)
        {
            let is_expired = self
                .inner
                .get_mut(series)
                .is_some_and(|entry| entry.is_expired(ttl, now));
            if is_expired {
                self.remove(series);
                return None;
            }
        }
        self.inner.get_mut(series)
    }

    /// Enforce memory and entry limits by evicting LRU entries.
    fn enforce_capacity_policy(&mut self) {
        let Some(ref mut capacity_policy) = self.capacity_policy else {
            return; // No capacity limits configured
        };

        // A capacity policy is only set when inner is Bounded; this should always be true.
        let MetricSetInner::Bounded(ref mut lru) = self.inner else {
            debug_assert!(false, "capacity policy set but inner is not Bounded");
            return;
        };

        // Keep evicting until we're within limits
        while capacity_policy.needs_eviction(lru.len()) {
            if let Some((series, entry)) = lru.pop_lru() {
                capacity_policy.free_item(&series, &entry);
            } else {
                break; // No more entries to evict
            }
        }
    }

    /// Perform TTL cleanup if configured and needed.
    ///
    /// This is normally driven internally by `make_absolute`, `make_incremental`, and
    /// `insert_update`. It's `pub(crate)` so that a `MetricNormalize` implementation whose
    /// `normalize` doesn't go through any of those for some metric kinds (for example, one that
    /// passes certain values straight through without touching `state`) can still drive the
    /// periodic TTL sweep for every metric it sees — see `DatadogMetricsNormalizer`'s `Sketch`
    /// arm, which otherwise would never trigger cleanup during sketch-only traffic. Cheap to call
    /// redundantly: it no-ops unless `TtlPolicy::cleanup_interval` has actually elapsed, and reads
    /// the clock only when a TTL policy is configured at all.
    pub(crate) fn maybe_cleanup(&mut self) {
        // Check if cleanup is needed and get the current timestamp in one operation
        let Some(now) = self.ttl_policy().and_then(TtlPolicy::should_cleanup) else {
            return;
        };

        // Perform the cleanup using the same timestamp
        self.cleanup_expired(now);

        // Mark cleanup as done with the same timestamp
        if let Some(config) = self.ttl_policy_mut() {
            config.mark_cleanup_done(now);
        }
    }

    /// Remove expired entries based on TTL using the provided timestamp.
    fn cleanup_expired(&mut self, now: Instant) {
        // Get the TTL from the policy
        let Some(ttl) = self.ttl_policy().map(|policy| policy.ttl) else {
            return; // No TTL policy, nothing to do
        };

        // Collect expired keys using the provided timestamp
        let expired_keys: Vec<MetricSeries> = self
            .inner
            .iter()
            .filter(|(_, e)| e.is_expired(ttl, now))
            .map(|(s, _)| s.clone())
            .collect();

        // Remove expired entries and update memory tracking (if max_bytes is set)
        for series in expired_keys {
            if let Some(entry) = self.inner.pop(&series)
                && let Some(ref mut capacity_policy) = self.capacity_policy
            {
                capacity_policy.free_item(&series, &entry);
            }
        }
    }

    /// Internal insert that updates memory tracking and enforces limits.
    fn insert_with_tracking(&mut self, series: MetricSeries, entry: MetricEntry) {
        let Some(ref mut capacity_policy) = self.capacity_policy else {
            self.inner.put(series, entry);
            return; // No capacity limits configured, return immediately
        };

        // Handle differently based on whether we need to track memory
        if capacity_policy.max_bytes.is_some() {
            // When tracking memory, we need to calculate sizes before and after
            let entry_size = capacity_policy.item_size(&series, &entry);

            if let Some(existing_entry) = self.inner.put(series.clone(), entry) {
                // If we had an existing entry, calculate its size and adjust memory tracking
                let existing_size = capacity_policy.item_size(&series, &existing_entry);
                capacity_policy.replace_memory(existing_size, entry_size);
            } else {
                // No existing entry, just add the new entry's size
                capacity_policy.replace_memory(0, entry_size);
            }
        } else {
            // When not tracking memory (only entry count limits), just put directly
            self.inner.put(series, entry);
        }

        // Enforce limits after insertion
        self.enforce_capacity_policy();
    }

    /// Consumes this `MetricSet` and returns a vector of Metric.
    #[must_use]
    pub fn into_metrics(mut self) -> Vec<Metric> {
        // Clean up expired entries first (using current time)
        self.cleanup_expired(Instant::now());
        match self.inner {
            MetricSetInner::Unbounded(m) => m
                .into_iter()
                .map(|(series, entry)| entry.into_metric(series))
                .collect(),
            MetricSetInner::Bounded(mut m) => {
                let mut metrics = Vec::with_capacity(m.len());
                while let Some((series, entry)) = m.pop_lru() {
                    metrics.push(entry.into_metric(series));
                }
                metrics
            }
        }
    }

    /// Either pass the metric through as-is if absolute, or convert it
    /// to absolute if incremental.
    pub fn make_absolute(&mut self, metric: Metric) -> Option<Metric> {
        self.maybe_cleanup();
        match metric.kind() {
            MetricKind::Absolute => Some(metric),
            MetricKind::Incremental => Some(self.incremental_to_absolute(metric)),
        }
    }

    /// Either convert the metric to incremental if absolute, or
    /// aggregate it with any previous value if already incremental.
    pub fn make_incremental(&mut self, metric: Metric) -> Option<Metric> {
        self.maybe_cleanup();
        match metric.kind() {
            MetricKind::Absolute => self.absolute_to_incremental(metric),
            MetricKind::Incremental => {
                if !self.is_empty() {
                    self.absorb_increment(&metric);
                }
                Some(metric)
            }
        }
    }

    /// Adds an increment to the stored absolute baseline of its series, if any.
    ///
    /// Within a series, an absolute value is the full total, so increments of that series are
    /// part of it. Without this, a series that switches from absolute to incremental and back,
    /// for example across config reloads, would re-emit every increment passed through in
    /// between when the next absolute value is subtracted from the stale baseline.
    fn absorb_increment(&mut self, metric: &Metric) {
        let now = self.now_if_ttl_enabled();
        // An entry that has already exceeded its TTL is treated as absent here (and evicted),
        // rather than reused as a stale baseline — see `get_fresh_mut`.
        let Some(reference) = self.get_fresh_mut(metric.series(), now) else {
            return;
        };
        let mut new_reference = reference.clone();
        if new_reference.data.value.add(metric.value()) {
            new_reference.timestamp = now;
            self.insert_with_tracking(metric.series().clone(), new_reference);
        } else {
            // Incompatible values, such as histograms with different buckets: the baseline can no
            // longer be trusted.
            self.remove(metric.series());
        }
    }

    /// Convert the incremental metric into an absolute one, using the
    /// state buffer to keep track of the value throughout the entire
    /// application uptime.
    fn incremental_to_absolute(&mut self, mut metric: Metric) -> Metric {
        let now = self.now_if_ttl_enabled();
        // We always call insert() to track memory usage. An entry that has already exceeded
        // its TTL is treated as absent here (and evicted), rather than reused as a stale
        // baseline — see `get_fresh_mut`.
        if let Some(existing) = self.get_fresh_mut(metric.series(), now) {
            let mut new_value = existing.data.value().clone();
            if new_value.add(metric.value()) {
                // Update the stored value
                metric = metric.with_value(new_value);
            }
        }
        // Strip finalizers from the clone before caching. The normalization cache must not
        // hold Arc<EventFinalizer> references, as that prevents the disk buffer from
        // acknowledging events — leading to a deadlock once the buffer fills.
        let mut cache_metric = metric.clone();
        cache_metric.metadata_mut().take_finalizers();
        self.insert(cache_metric, now);
        metric.into_absolute()
    }

    /// Convert the absolute metric into an incremental by calculating
    /// the increment from the last saved absolute state.
    fn absolute_to_incremental(&mut self, mut metric: Metric) -> Option<Metric> {
        // NOTE: Crucially, like I did, you may wonder: why do we not always return a metric? Could
        // this lead to issues where a metric isn't seen again and we, in effect, never emit it?
        //
        // You're not wrong, and that does happen based on the logic below.  However, the main
        // problem this logic solves is avoiding massive counter updates when Vector restarts.
        //
        // If we emitted a metric for a newly-seen absolute metric in this method, we would
        // naturally have to emit an incremental version where the value was the absolute value,
        // with subsequent updates being only delta updates.  If we restarted Vector, however, we
        // would be back to not having yet seen the metric before, so the first emission of the
        // metric after converting it here would be... its absolute value.  Even if the value only
        // changed by 1 between Vector stopping and restarting, we could be incrementing the counter
        // by some outrageous amount.
        //
        // Thus, we only emit a metric when we've calculated an actual delta for it, which means
        // that, yes, we're risking never seeing a metric if it's not re-emitted, and we're
        // introducing a small amount of lag before a metric is emitted by having to wait to see it
        // again, but this is a behavior we have to observe for sinks that can only handle
        // incremental updates.
        let now = self.now_if_ttl_enabled();
        // We always call insert() to track memory usage. An entry that has already exceeded
        // its TTL is treated as absent here (and evicted), rather than reused as a stale
        // baseline — see `get_fresh_mut`.
        if let Some(reference) = self.get_fresh_mut(metric.series(), now) {
            let new_value = metric.value().clone();
            // Create a copy of the reference so we can insert and
            // replace the existing entry, tracking memory usage
            let mut new_reference = reference.clone();
            // From the stored reference value, emit an increment
            if metric.subtract(&reference.data) {
                new_reference.data.value = new_value;
                new_reference.timestamp = now;
                self.insert_with_tracking(metric.series().clone(), new_reference);
                return Some(metric.into_incremental());
            }
            // Metric changed type — fall through to store as new baseline
        }
        // No reference, or metric changed type: cache as baseline and emit nothing.
        // Strip finalizers before caching (see incremental_to_absolute).
        metric.metadata_mut().take_finalizers();
        self.insert(metric, now);
        None
    }

    fn insert(&mut self, metric: Metric, timestamp: Option<Instant>) {
        let (series, entry) = MetricEntry::from_metric(metric, timestamp);
        self.insert_with_tracking(series, entry);
    }

    pub fn insert_update(&mut self, metric: Metric) {
        self.maybe_cleanup();
        let now = self.now_if_ttl_enabled();
        let update = match metric.kind() {
            MetricKind::Absolute => Some(metric),
            MetricKind::Incremental => {
                // Incremental metrics update existing entries, if present. An entry that has
                // already exceeded its TTL is treated as absent (and evicted) rather than
                // merged into as a stale baseline — see `get_fresh_mut`.
                match self.get_fresh_mut(metric.series(), now) {
                    Some(existing) => {
                        // Create a copy of the reference so we can insert and
                        // replace the existing entry, tracking memory usage
                        let mut new_existing = existing.clone();
                        let (series, data, metadata) = metric.into_parts();
                        if new_existing.data.update(&data) {
                            new_existing.metadata.merge(metadata);
                            new_existing.update_timestamp(now);
                            self.insert_with_tracking(series, new_existing);
                            None
                        } else {
                            warn!(message = "Metric changed type, dropping old value.", %series);
                            Some(Metric::from_parts(series, data, metadata))
                        }
                    }
                    None => Some(metric),
                }
            }
        };
        if let Some(metric) = update {
            self.insert(metric, now);
        }
    }

    /// Removes a series from the cache.
    ///
    /// If the series existed and was removed, returns true.  Otherwise, false.
    pub fn remove(&mut self, series: &MetricSeries) -> bool {
        if let Some(entry) = self.inner.pop(series) {
            if let Some(ref mut capacity_policy) = self.capacity_policy {
                capacity_policy.free_item(series, &entry);
            }
            return true;
        }
        false
    }
}

impl Default for MetricSet {
    fn default() -> Self {
        Self::new(MetricSetSettings::default())
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::event::metric::{MetricKind, MetricValue};

    use super::*;

    fn counter(name: &str, value: f64, kind: MetricKind) -> Metric {
        Metric::new(name, kind, MetricValue::Counter { value })
    }

    // Verifies that the default (no capacity policy) path uses IndexMap and that
    // make_absolute / into_metrics behave correctly across multiple updates.
    #[test]
    fn unbounded_incremental_to_absolute_accumulates() {
        let mut set = MetricSet::default();
        assert!(matches!(set.inner, MetricSetInner::Unbounded(_)));

        // First incremental: stored as reference, emitted as absolute 1.0
        let out = set.make_absolute(counter("hits", 1.0, MetricKind::Incremental));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 1.0 });

        // Second incremental: accumulated with previous, emitted as absolute 3.0
        let out = set.make_absolute(counter("hits", 2.0, MetricKind::Incremental));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 3.0 });

        // into_metrics drains the set and returns all tracked series
        let metrics = set.into_metrics();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].name(), "hits");
    }

    #[test]
    fn unbounded_absolute_passes_through() {
        let mut set = MetricSet::default();

        let out = set.make_absolute(counter("rps", 42.0, MetricKind::Absolute));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 42.0 });

        // Absolute metrics are not stored in the set
        assert!(set.is_empty());
    }

    fn histogram(upper_limit: f64, count: u64, kind: MetricKind) -> Metric {
        Metric::new(
            "latency",
            kind,
            MetricValue::AggregatedHistogram {
                buckets: vec![vector_lib::event::metric::Bucket { upper_limit, count }],
                count,
                sum: Some(0.0),
            },
        )
    }

    #[test]
    fn increments_are_absorbed_into_absolute_baseline() {
        let mut set = MetricSet::default();

        assert!(
            set.make_incremental(counter("hits", 10.0, MetricKind::Absolute))
                .is_none()
        );
        let out = set.make_incremental(counter("hits", 3.0, MetricKind::Incremental));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 3.0 });
        let out = set.make_incremental(counter("hits", 2.0, MetricKind::Incremental));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 2.0 });

        // The 15.0 total already includes the 5.0 passed through as increments.
        let out = set.make_incremental(counter("hits", 15.0, MetricKind::Absolute));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 0.0 });
        let out = set.make_incremental(counter("hits", 18.0, MetricKind::Absolute));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 3.0 });
    }

    #[test]
    fn incompatible_increment_drops_absolute_baseline() {
        let mut set = MetricSet::default();

        assert!(
            set.make_incremental(histogram(1.0, 4, MetricKind::Absolute))
                .is_none()
        );
        assert!(
            set.make_incremental(histogram(2.0, 1, MetricKind::Incremental))
                .is_some()
        );
        assert!(set.is_empty());
    }

    // Verifies that capacity policy switches to the LruCache (Bounded) path.
    #[test]
    fn bounded_path_selected_when_capacity_policy_set() {
        let set = MetricSet::new(MetricSetSettings {
            max_series: Some(10),
            ..Default::default()
        });
        assert!(matches!(set.inner, MetricSetInner::Bounded(_)));
    }

    // Regression test for a per-access TTL check: `TtlPolicy::cleanup_interval` is clamped to
    // at least 10 seconds, so a short TTL can expire an entry long before the periodic sweep
    // (`maybe_cleanup`) removes it from the cache. If `absolute_to_incremental` reused that
    // stale, unswept entry as the reference value, a counter that reset after an idle period
    // (e.g. a process restart) would be emitted as a huge bogus delta against the old value,
    // instead of being treated as a fresh series.
    #[test]
    fn expired_entry_is_not_reused_as_stale_baseline_before_sweep() {
        let ttl = Duration::from_secs(60);
        let mut set = MetricSet::with_policies(None, Some(TtlPolicy::new(ttl)));

        // First absolute sample seeds the baseline at 100; nothing is emitted yet.
        let seed = counter("hits", 100.0, MetricKind::Absolute);
        let series = seed.series().clone();
        let out = set.make_incremental(seed);
        assert_eq!(out, None);

        // Backdate the entry past its TTL. `cleanup_interval` (>= 10s) has not elapsed, so the
        // stale entry is still physically present in the cache at this point.
        let stale = Instant::now()
            .checked_sub(ttl + Duration::from_secs(1))
            .expect("system uptime should exceed 61s");
        set.inner.get_mut(&series).unwrap().timestamp = Some(stale);

        // A fresh absolute sample arrives for the same series, with a *larger* value than the
        // stale baseline. This is deliberately an increase, not a decrease: `MetricValue::subtract`
        // already refuses to produce a delta when the new value is smaller than the reference
        // (counters are monotonic), so a decreasing value would fall through to "cache as new
        // baseline, emit nothing" regardless of whether the stale entry was reused or evicted,
        // and the test would pass either way. With an increase, reusing the stale baseline of
        // 100.0 would wrongly succeed and emit a delta of 105.0 - 100.0 = 5.0; it must instead be
        // treated as a new baseline and emit nothing.
        let out = set.make_incremental(counter("hits", 105.0, MetricKind::Absolute));
        assert_eq!(out, None);

        // The cache now holds the new baseline (105.0), not the stale one (100.0).
        let metrics = set.into_metrics();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].value(), &MetricValue::Counter { value: 105.0 });
    }

    // Same scenario as above, but for the `incremental_to_absolute` direction: an incremental
    // sample arriving after its reference has gone stale (but before the periodic sweep) must
    // not be accumulated onto the old value.
    #[test]
    fn expired_entry_is_not_added_to_in_incremental_to_absolute() {
        let ttl = Duration::from_secs(60);
        let mut set = MetricSet::with_policies(None, Some(TtlPolicy::new(ttl)));

        // First incremental sample becomes the baseline, emitted as absolute 10.0.
        let seed = counter("hits", 10.0, MetricKind::Incremental);
        let series = seed.series().clone();
        let out = set.make_absolute(seed);
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 10.0 });

        let stale = Instant::now()
            .checked_sub(ttl + Duration::from_secs(1))
            .expect("system uptime should exceed 61s");
        set.inner.get_mut(&series).unwrap().timestamp = Some(stale);

        // Reusing the stale baseline (10.0) here would wrongly emit 10.0 + 2.0 = 12.0. It must
        // instead be treated as a fresh series and emitted as-is.
        let out = set.make_absolute(counter("hits", 2.0, MetricKind::Incremental));
        assert_eq!(out.unwrap().value(), &MetricValue::Counter { value: 2.0 });
    }
}
