//! Internal event drop tracking backed by a fixed-size circular buffer per component.

use std::{
    cell::RefCell,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use tracing::Subscriber;
use tracing_core::{Field, span};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

pub use vector_lib::config::{
    DEFAULT_DROP_RESOLUTION_SECS as DEFAULT_RESOLUTION_SECS,
    DEFAULT_DROP_RETENTION_SECS as DEFAULT_RETENTION_SECS,
};

/// Number of drop hook calls buffered per active span frame before flushing to the shared buffer.
const BATCH_FLUSH_THRESHOLD: u64 = 64;

/// Compact `Copy` handle for an interned component ID string.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ComponentSymbol(u32);

const UNKNOWN_COMPONENT_SYMBOL: ComponentSymbol = ComponentSymbol(0);

struct ComponentInterner {
    to_symbol: DashMap<Arc<str>, ComponentSymbol>,
    to_name: RwLock<Vec<Arc<str>>>,
}

impl ComponentInterner {
    fn new() -> Self {
        let unknown: Arc<str> = Arc::from("unknown");
        let to_symbol = DashMap::new();
        to_symbol.insert(Arc::clone(&unknown), UNKNOWN_COMPONENT_SYMBOL);
        Self {
            to_symbol,
            to_name: RwLock::new(vec![unknown]),
        }
    }

    fn intern(&self, name: &str) -> ComponentSymbol {
        if let Some(entry) = self.to_symbol.get(name) {
            return *entry;
        }
        let mut names = self.to_name.write();
        if let Some(entry) = self.to_symbol.get(name) {
            return *entry;
        }
        let symbol = ComponentSymbol(
            u32::try_from(names.len()).expect("component interner exceeded u32::MAX entries"),
        );
        let arc: Arc<str> = Arc::from(name);
        names.push(Arc::clone(&arc));
        self.to_symbol.insert(arc, symbol);
        symbol
    }

    fn lookup(&self, name: &str) -> Option<ComponentSymbol> {
        self.to_symbol.get(name).map(|entry| *entry)
    }

    fn resolve(&self, symbol: ComponentSymbol) -> Option<Arc<str>> {
        self.to_name.read().get(symbol.0 as usize).cloned()
    }
}

static COMPONENT_INTERNER: LazyLock<ComponentInterner> = LazyLock::new(ComponentInterner::new);

struct SpanDropFrame {
    span_id: span::Id,
    component_id: ComponentSymbol,
    generation: u64,
    intentional: u64,
    unintentional: u64,
    pending_calls: u64,
}

impl SpanDropFrame {
    const fn new(span_id: span::Id, component_id: ComponentSymbol) -> Self {
        Self {
            span_id,
            component_id,
            generation: 0,
            intentional: 0,
            unintentional: 0,
            pending_calls: 0,
        }
    }
}

struct ThreadLocalBufferCache {
    generation: u64,
    component_id: ComponentSymbol,
    buffer: Arc<ComponentDropBuffer>,
}

thread_local! {
    static COMPONENT_ID_STACK: RefCell<Vec<SpanDropFrame>> = const { RefCell::new(Vec::new()) };
    static BUFFER_CACHE: RefCell<Option<ThreadLocalBufferCache>> = const { RefCell::new(None) };
}

static DROP_TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);

static TRACKER_GENERATION: AtomicU64 = AtomicU64::new(1);

static GLOBAL_TRACKER_GENERATION: AtomicU64 = AtomicU64::new(0);

static INIT_LOCK: Mutex<()> = Mutex::new(());

static GLOBAL_DROP_TRACKER: LazyLock<ArcSwap<DropTracker>> = LazyLock::new(|| {
    let tracker = DropTracker::new(DEFAULT_RESOLUTION_SECS, DEFAULT_RETENTION_SECS);
    GLOBAL_TRACKER_GENERATION.store(tracker.generation, Ordering::Release);
    ArcSwap::from_pointee(tracker)
});
fn next_generation() -> u64 {
    TRACKER_GENERATION.fetch_add(1, Ordering::Relaxed)
}

fn normalize_dimensions(resolution_secs: u64, retention_secs: u64) -> (u64, u64, usize) {
    let resolution_secs = resolution_secs.max(1);
    let num_buckets = (retention_secs / resolution_secs).max(1);
    let effective_retention_secs = num_buckets.saturating_mul(resolution_secs);
    #[allow(clippy::cast_possible_truncation)]
    let num_buckets_usize = num_buckets as usize;
    (resolution_secs, effective_retention_secs, num_buckets_usize)
}

#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Returns the `component_id` of the innermost entered component span on the current thread,
/// or `"unknown"` if no component span is active.
#[cfg(test)]
fn current_component_id() -> Arc<str> {
    let symbol = COMPONENT_ID_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .map_or(UNKNOWN_COMPONENT_SYMBOL, |frame| frame.component_id)
    });
    COMPONENT_INTERNER
        .resolve(symbol)
        .unwrap_or_else(|| Arc::from("unknown"))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn flush_to_tracker(
    tracker: &DropTracker,
    component_id: ComponentSymbol,
    intentional: u64,
    unintentional: u64,
) {
    let now = now_epoch_secs();
    let resolution_secs = tracker.resolution_secs;
    let bucket_start = (now / resolution_secs) * resolution_secs;

    let hit = BUFFER_CACHE.with(|cache| {
        let cache = cache.borrow();
        if let Some(entry) = cache.as_ref()
            && entry.generation == tracker.generation
            && entry.component_id == component_id
        {
            entry
                .buffer
                .record_counts(bucket_start, resolution_secs, intentional, unintentional);
            return true;
        }
        false
    });

    if !hit {
        let buffer = tracker.get_or_create_buffer(component_id);
        buffer.record_counts(bucket_start, resolution_secs, intentional, unintentional);
        BUFFER_CACHE.with(|cache| {
            *cache.borrow_mut() = Some(ThreadLocalBufferCache {
                generation: tracker.generation,
                component_id,
                buffer,
            });
        });
    }
}

fn flush_frame_counts(
    component_id: ComponentSymbol,
    generation: u64,
    intentional: u64,
    unintentional: u64,
) {
    if !DROP_TRACKING_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let tracker = GLOBAL_DROP_TRACKER.load();
    if tracker.generation != generation {
        return;
    }
    flush_to_tracker(&tracker, component_id, intentional, unintentional);
}

fn flush_current_thread_frames() {
    COMPONENT_ID_STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        for frame in stack.iter_mut() {
            if frame.pending_calls > 0 {
                let generation = frame.generation;
                let intentional = std::mem::take(&mut frame.intentional);
                let unintentional = std::mem::take(&mut frame.unintentional);
                frame.pending_calls = 0;
                flush_frame_counts(frame.component_id, generation, intentional, unintentional);
            }
        }
    });
}

fn record_drop_from_hook(count: u64, intentional: bool) {
    if count == 0 || !DROP_TRACKING_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    let recorded_in_frame = COMPONENT_ID_STACK.with(|stack| {
        let mut stack = stack.borrow_mut();
        let Some(frame) = stack.last_mut() else {
            return false;
        };

        if frame.pending_calls == 0 {
            frame.generation = GLOBAL_TRACKER_GENERATION.load(Ordering::Relaxed);
        }
        if intentional {
            frame.intentional = frame.intentional.saturating_add(count);
        } else {
            frame.unintentional = frame.unintentional.saturating_add(count);
        }
        frame.pending_calls += 1;

        if frame.pending_calls >= BATCH_FLUSH_THRESHOLD {
            let generation = frame.generation;
            let pending_intentional = std::mem::take(&mut frame.intentional);
            let pending_unintentional = std::mem::take(&mut frame.unintentional);
            frame.pending_calls = 0;
            flush_frame_counts(
                frame.component_id,
                generation,
                pending_intentional,
                pending_unintentional,
            );
        }
        true
    });

    if !recorded_in_frame {
        let tracker = GLOBAL_DROP_TRACKER.load();
        if intentional {
            flush_to_tracker(&tracker, UNKNOWN_COMPONENT_SYMBOL, count, 0);
        } else {
            flush_to_tracker(&tracker, UNKNOWN_COMPONENT_SYMBOL, 0, count);
        }
    }
}

fn replace_global_tracker(resolution_secs: u64, retention_secs: u64) {
    let replacement = Arc::new(DropTracker::new(resolution_secs, retention_secs));
    let generation = replacement.generation;
    GLOBAL_DROP_TRACKER.store(replacement);
    GLOBAL_TRACKER_GENERATION.store(generation, Ordering::Release);
}

/// Initializes or reconfigures the global drop tracker and registers the drop hook when enabled.
pub fn init(enabled: bool, resolution_secs: u64, retention_secs: u64) {
    let _init_guard = INIT_LOCK.lock();

    if !enabled {
        DROP_TRACKING_ENABLED.store(false, Ordering::Release);
        replace_global_tracker(resolution_secs, retention_secs);
        return;
    }

    // Register the hook before enabling tracking so no drops can be observed as
    // enabled without a hook in place.
    vector_common::internal_event::set_drop_hook(record_drop_from_hook);

    let (resolution_secs, effective_retention_secs, _) =
        normalize_dimensions(resolution_secs, retention_secs);
    let current = GLOBAL_DROP_TRACKER.load();
    if current.resolution_secs != resolution_secs
        || current.retention_secs != effective_retention_secs
    {
        replace_global_tracker(resolution_secs, effective_retention_secs);
    }

    // Publish `enabled` only once the tracker dimensions are up to date, so
    // concurrent readers never observe `enabled == true` with stale dimensions.
    DROP_TRACKING_ENABLED.store(true, Ordering::Release);
}

/// Captures a snapshot of all active buckets within the current rolling window.
#[must_use]
pub fn snapshot(component_id_filter: Option<&str>) -> DropSnapshot {
    if !DROP_TRACKING_ENABLED.load(Ordering::Acquire) {
        return DropSnapshot {
            resolution_secs: DEFAULT_RESOLUTION_SECS,
            retention_secs: DEFAULT_RETENTION_SECS,
            components: Vec::new(),
        };
    }
    flush_current_thread_frames();
    let now = now_epoch_secs();
    GLOBAL_DROP_TRACKER
        .load()
        .snapshot_at(now, component_id_filter)
}

/// Tracing layer that tracks the active `component_id` span field in a thread-local stack.
#[derive(Default)]
pub(crate) struct ComponentContextLayer;

struct ComponentIdExt(ComponentSymbol);

#[derive(Default)]
struct ComponentIdVisitor(Option<ComponentSymbol>);

impl tracing::field::Visit for ComponentIdVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "component_id" {
            self.0 = Some(COMPONENT_INTERNER.intern(value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "component_id" {
            let formatted = format!("{value:?}");
            let trimmed = formatted.trim_matches('"');
            self.0 = Some(COMPONENT_INTERNER.intern(trimmed));
        }
    }
}

impl<S> Layer<S> for ComponentContextLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut visitor = ComponentIdVisitor::default();
        attrs.values().record(&mut visitor);
        if let Some(component_id) = visitor.0
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(ComponentIdExt(component_id));
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        if !DROP_TRACKING_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        if let Some(span) = ctx.span(id)
            && let Some(ext) = span.extensions().get::<ComponentIdExt>()
        {
            let component_id = ext.0;
            COMPONENT_ID_STACK.with(|stack| {
                stack
                    .borrow_mut()
                    .push(SpanDropFrame::new(id.clone(), component_id));
            });
        }
    }

    fn on_exit(&self, id: &span::Id, _ctx: Context<'_, S>) {
        let popped = COMPONENT_ID_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.last().is_some_and(|frame| frame.span_id == *id) {
                stack.pop()
            } else {
                None
            }
        });
        if let Some(frame) = popped
            && frame.pending_calls > 0
        {
            flush_frame_counts(
                frame.component_id,
                frame.generation,
                frame.intentional,
                frame.unintentional,
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DropBucket {
    start_secs: u64,
    intentional: u64,
    unintentional: u64,
}

impl DropBucket {
    const fn is_empty(&self) -> bool {
        self.intentional == 0 && self.unintentional == 0
    }
}

/// Fixed-size circular buffer of drop buckets for a single component.
#[derive(Debug)]
#[repr(align(64))]
struct ComponentDropBuffer {
    buckets: Mutex<Box<[DropBucket]>>,
}

impl ComponentDropBuffer {
    fn new(num_buckets: usize) -> Self {
        Self {
            buckets: Mutex::new(vec![DropBucket::default(); num_buckets].into_boxed_slice()),
        }
    }

    fn record_counts(
        &self,
        bucket_start: u64,
        bucket_duration_secs: u64,
        intentional: u64,
        unintentional: u64,
    ) {
        let mut buckets = self.buckets.lock();
        let len = buckets.len() as u64;
        #[allow(clippy::cast_possible_truncation)]
        let idx = ((bucket_start / bucket_duration_secs) % len) as usize;
        let bucket = &mut buckets[idx];

        if bucket.start_secs > bucket_start {
            return;
        }
        if bucket.start_secs < bucket_start {
            bucket.start_secs = bucket_start;
            bucket.intentional = 0;
            bucket.unintentional = 0;
        }
        bucket.intentional = bucket.intentional.saturating_add(intentional);
        bucket.unintentional = bucket.unintentional.saturating_add(unintentional);
    }

    fn snapshot_at(
        &self,
        min_bucket_start: u64,
        current_bucket_start: u64,
        bucket_duration_secs: u64,
    ) -> Vec<DropBucketSnapshot> {
        let buckets_guard = self.buckets.lock();
        let mut buckets: Vec<DropBucketSnapshot> = buckets_guard
            .iter()
            .filter(|bucket| {
                !bucket.is_empty()
                    && bucket.start_secs >= min_bucket_start
                    && bucket.start_secs <= current_bucket_start
            })
            .map(|bucket| DropBucketSnapshot {
                start_secs: bucket.start_secs,
                duration_secs: bucket_duration_secs,
                intentional: bucket.intentional,
                unintentional: bucket.unintentional,
            })
            .collect();

        buckets.sort_unstable_by_key(|b| b.start_secs);
        buckets
    }
}

/// Snapshot of a single time bucket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DropBucketSnapshot {
    pub start_secs: u64,
    pub duration_secs: u64,
    pub intentional: u64,
    pub unintentional: u64,
}

/// Snapshot of drop buckets for a single component.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComponentDropSnapshot {
    pub component_id: String,
    pub buckets: Vec<DropBucketSnapshot>,
}

/// Snapshot of the circular drop-tracking buffers across components.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DropSnapshot {
    pub resolution_secs: u64,
    pub retention_secs: u64,
    pub components: Vec<ComponentDropSnapshot>,
}

/// Per-component fixed-size circular buffers aggregating intentional and unintentional drops.
#[derive(Debug)]
pub struct DropTracker {
    generation: u64,
    resolution_secs: u64,
    retention_secs: u64,
    num_buckets: usize,
    components: DashMap<ComponentSymbol, Arc<ComponentDropBuffer>>,
}

impl DropTracker {
    /// Creates a new `DropTracker` with the given bucket resolution and rolling retention.
    ///
    /// Durations are clamped so `resolution_secs >= 1` and
    /// `retention_secs >= resolution_secs`.
    #[must_use]
    pub fn new(resolution_secs: u64, retention_secs: u64) -> Self {
        let (resolution_secs, effective_retention_secs, num_buckets_usize) =
            normalize_dimensions(resolution_secs, retention_secs);

        Self {
            generation: next_generation(),
            resolution_secs,
            retention_secs: effective_retention_secs,
            num_buckets: num_buckets_usize,
            components: DashMap::new(),
        }
    }

    /// Reconfigures the tracker if either duration changed, resetting all component buffers.
    pub fn reconfigure(&mut self, resolution_secs: u64, retention_secs: u64) {
        let (resolution_secs, effective_retention_secs, _) =
            normalize_dimensions(resolution_secs, retention_secs);

        if self.resolution_secs != resolution_secs
            || self.retention_secs != effective_retention_secs
        {
            *self = Self::new(resolution_secs, effective_retention_secs);
        }
    }

    /// Clears all tracked component buffers.
    pub fn clear(&mut self) {
        self.components.clear();
        self.generation = next_generation();
    }

    fn get_or_create_buffer(&self, component_id: ComponentSymbol) -> Arc<ComponentDropBuffer> {
        if let Some(entry) = self.components.get(&component_id) {
            return Arc::clone(entry.value());
        }
        Arc::clone(
            self.components
                .entry(component_id)
                .or_insert_with(|| Arc::new(ComponentDropBuffer::new(self.num_buckets)))
                .value(),
        )
    }

    /// Records `count` dropped events for `component_id` at `now_secs` (Unix epoch seconds).
    pub fn record_at(&self, now_secs: u64, component_id: &Arc<str>, intentional: bool, count: u64) {
        if count == 0 {
            return;
        }

        let symbol = COMPONENT_INTERNER.intern(component_id);
        let bucket_start = (now_secs / self.resolution_secs) * self.resolution_secs;
        let buffer = self.get_or_create_buffer(symbol);
        if intentional {
            buffer.record_counts(bucket_start, self.resolution_secs, count, 0);
        } else {
            buffer.record_counts(bucket_start, self.resolution_secs, 0, count);
        }
    }

    /// Returns a chronological snapshot of active buckets within the rolling window at `now_secs`.
    #[must_use]
    pub fn snapshot_at(&self, now_secs: u64, component_id_filter: Option<&str>) -> DropSnapshot {
        let current_bucket_start = (now_secs / self.resolution_secs) * self.resolution_secs;
        let window_span = (self.num_buckets as u64 - 1).saturating_mul(self.resolution_secs);
        let min_bucket_start = current_bucket_start.saturating_sub(window_span);

        let mut components: Vec<ComponentDropSnapshot> = if let Some(filter) = component_id_filter {
            COMPONENT_INTERNER
                .lookup(filter)
                .and_then(|symbol| self.components.get(&symbol))
                .and_then(|entry| {
                    let buckets = entry.value().snapshot_at(
                        min_bucket_start,
                        current_bucket_start,
                        self.resolution_secs,
                    );
                    if buckets.is_empty() {
                        None
                    } else {
                        Some(ComponentDropSnapshot {
                            component_id: filter.to_string(),
                            buckets,
                        })
                    }
                })
                .into_iter()
                .collect()
        } else {
            self.components
                .iter()
                .filter_map(|entry| {
                    let buckets = entry.value().snapshot_at(
                        min_bucket_start,
                        current_bucket_start,
                        self.resolution_secs,
                    );
                    if buckets.is_empty() {
                        None
                    } else {
                        let component_id = COMPONENT_INTERNER
                            .resolve(*entry.key())
                            .map_or_else(|| "unknown".to_string(), |name| name.to_string());
                        Some(ComponentDropSnapshot {
                            component_id,
                            buckets,
                        })
                    }
                })
                .collect()
        };
        components.sort_unstable_by(|a, b| a.component_id.cmp(&b.component_id));

        DropSnapshot {
            resolution_secs: self.resolution_secs,
            retention_secs: self.retention_secs,
            components,
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[test]
    fn default_component_buffer_stays_under_500_bytes() {
        let num_buckets = (DEFAULT_RETENTION_SECS / DEFAULT_RESOLUTION_SECS) as usize;
        let bucket_bytes = num_buckets * std::mem::size_of::<DropBucket>();
        let total_bytes = std::mem::size_of::<ComponentDropBuffer>() + bucket_bytes;
        assert!(
            total_bytes < 500,
            "per-component buffer is {total_bytes} bytes"
        );
    }

    #[test]
    fn aggregates_within_same_bucket_per_component() {
        let tracker = DropTracker::new(60, 900);
        let sink: Arc<str> = Arc::from("my_sink");
        tracker.record_at(125, &sink, false, 3);
        tracker.record_at(179, &sink, false, 7);
        tracker.record_at(150, &sink, true, 2);

        let snap = tracker.snapshot_at(179, None);
        assert_eq!(snap.resolution_secs, 60);
        assert_eq!(snap.retention_secs, 900);
        assert_eq!(
            snap.components,
            vec![ComponentDropSnapshot {
                component_id: "my_sink".to_string(),
                buckets: vec![DropBucketSnapshot {
                    start_secs: 120,
                    duration_secs: 60,
                    intentional: 2,
                    unintentional: 10,
                }],
            }]
        );
    }

    #[test]
    fn circular_buffer_advances_and_clears_old_buckets() {
        // 3 buckets of 60s = 180s window
        let tracker = DropTracker::new(60, 180);
        let comp: Arc<str> = Arc::from("a");
        tracker.record_at(60, &comp, false, 1);
        tracker.record_at(120, &comp, true, 2);
        tracker.record_at(180, &comp, false, 3);
        // Wraps around, clears slot 1 (which held start=60), and records into start=240
        tracker.record_at(240, &comp, true, 4);

        let snap = tracker.snapshot_at(240, None);
        assert_eq!(
            snap.components,
            vec![ComponentDropSnapshot {
                component_id: "a".to_string(),
                buckets: vec![
                    DropBucketSnapshot {
                        start_secs: 120,
                        duration_secs: 60,
                        intentional: 2,
                        unintentional: 0,
                    },
                    DropBucketSnapshot {
                        start_secs: 180,
                        duration_secs: 60,
                        intentional: 0,
                        unintentional: 3,
                    },
                    DropBucketSnapshot {
                        start_secs: 240,
                        duration_secs: 60,
                        intentional: 4,
                        unintentional: 0,
                    },
                ],
            }]
        );
    }

    #[test]
    fn snapshot_expires_stale_buckets_without_new_writes() {
        let tracker = DropTracker::new(60, 900);
        tracker.record_at(60, &Arc::from("a"), false, 5);

        assert_eq!(tracker.snapshot_at(900, None).components.len(), 1);
        assert_eq!(tracker.snapshot_at(960, None).components.len(), 0);
    }

    #[test]
    fn snapshot_filters_by_component_id() {
        let tracker = DropTracker::new(60, 900);
        tracker.record_at(120, &Arc::from("comp_a"), false, 5);
        tracker.record_at(120, &Arc::from("comp_b"), true, 3);

        let snap = tracker.snapshot_at(120, Some("comp_b"));
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.components[0].component_id, "comp_b");
        assert_eq!(snap.components[0].buckets[0].intentional, 3);
    }

    #[test]
    fn component_context_layer_tracks_nested_spans() {
        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(current_component_id().as_ref(), "unknown");

            let outer = tracing::info_span!("outer", component_id = "source_1");
            let _outer_guard = outer.enter();
            assert_eq!(current_component_id().as_ref(), "source_1");

            let inner_no_id = tracing::info_span!("inner");
            let _inner_guard = inner_no_id.enter();
            assert_eq!(current_component_id().as_ref(), "source_1");

            let inner_with_id = tracing::info_span!("nested", component_id = "transform_1");
            {
                let _nested_guard = inner_with_id.enter();
                assert_eq!(current_component_id().as_ref(), "transform_1");
            }
            assert_eq!(current_component_id().as_ref(), "source_1");
        });
        assert_eq!(current_component_id().as_ref(), "unknown");
    }

    #[test]
    fn hook_records_intentional_and_unintentional_drops_per_component() {
        use vector_common::internal_event::{
            ComponentEventsDropped, INTENTIONAL, UNINTENTIONAL, emit,
        };

        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let id_int = "e2e_drop_intentional";
            let span_int = tracing::info_span!("transform", component_id = %id_int);
            {
                let _guard = span_int.enter();
                emit(ComponentEventsDropped::<INTENTIONAL> {
                    count: 5,
                    reason: "filtered",
                });
            }

            let id_unint = "e2e_drop_unintentional";
            let span_unint = tracing::info_span!("transform", component_id = %id_unint);
            {
                let _guard = span_unint.enter();
                emit(ComponentEventsDropped::<UNINTENTIONAL> {
                    count: 3,
                    reason: "parse failed",
                });
            }
        });

        let snap_int = snapshot(Some("e2e_drop_intentional"));
        assert_eq!(snap_int.components.len(), 1);
        assert_eq!(snap_int.components[0].buckets[0].intentional, 5);
        assert_eq!(snap_int.components[0].buckets[0].unintentional, 0);

        let snap_unint = snapshot(Some("e2e_drop_unintentional"));
        assert_eq!(snap_unint.components.len(), 1);
        assert_eq!(snap_unint.components[0].buckets[0].intentional, 0);
        assert_eq!(snap_unint.components[0].buckets[0].unintentional, 3);
    }

    /// Emits a single unintentional drop event attributed to `component_id` under a
    /// `ComponentContextLayer` so the drop hook can resolve the component.
    fn emit_unintentional_drop(component_id: &str, count: usize) {
        use vector_common::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};

        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("transform", component_id = %component_id);
            let _guard = span.enter();
            emit(ComponentEventsDropped::<UNINTENTIONAL> {
                count,
                reason: "test",
            });
        });
    }

    #[test]
    fn init_reconfigures_resolution_and_retention_on_reload() {
        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);

        emit_unintentional_drop("reload_reconfig", 4);

        let snap = snapshot(Some("reload_reconfig"));
        assert_eq!(snap.resolution_secs, 60);
        assert_eq!(snap.retention_secs, 900);
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.components[0].buckets.len(), 1);
        assert_eq!(snap.components[0].buckets[0].duration_secs, 60);
        assert_eq!(snap.components[0].buckets[0].unintentional, 4);

        // Reloading with new dimensions resets previously recorded buckets.
        init(true, 30, 300);

        let snap_reloaded = snapshot(Some("reload_reconfig"));
        assert_eq!(snap_reloaded.resolution_secs, 30);
        assert_eq!(snap_reloaded.retention_secs, 300);
        assert_eq!(snap_reloaded.components.len(), 0);

        emit_unintentional_drop("reload_reconfig", 7);

        let snap_new = snapshot(Some("reload_reconfig"));
        assert_eq!(snap_new.components.len(), 1);
        assert_eq!(snap_new.components[0].buckets.len(), 1);
        assert_eq!(snap_new.components[0].buckets[0].duration_secs, 30);
        assert_eq!(snap_new.components[0].buckets[0].unintentional, 7);
    }

    #[test]
    fn init_disable_and_reenable_clears_and_resumes_tracking() {
        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);

        emit_unintentional_drop("toggle_component", 5);
        assert_eq!(snapshot(Some("toggle_component")).components.len(), 1);

        init(false, 60, 900);
        assert_eq!(snapshot(Some("toggle_component")).components.len(), 0);

        // Drops emitted while disabled are ignored.
        emit_unintentional_drop("toggle_component", 9);
        assert_eq!(snapshot(Some("toggle_component")).components.len(), 0);

        init(true, 15, 120);

        let snap = snapshot(Some("toggle_component"));
        assert_eq!(snap.resolution_secs, 15);
        assert_eq!(snap.retention_secs, 120);
        assert_eq!(snap.components.len(), 0);

        emit_unintentional_drop("toggle_component", 3);

        let snap_new = snapshot(Some("toggle_component"));
        assert_eq!(snap_new.components.len(), 1);
        assert_eq!(snap_new.components[0].buckets.len(), 1);
        assert_eq!(snap_new.components[0].buckets[0].duration_secs, 15);
        assert_eq!(snap_new.components[0].buckets[0].unintentional, 3);
    }

    #[test]
    fn init_same_settings_preserves_recorded_drops() {
        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);

        emit_unintentional_drop("preserve_component", 6);
        assert_eq!(snapshot(Some("preserve_component")).components.len(), 1);

        // Reinitializing with identical settings must not discard existing data.
        init(true, 60, 900);

        let snap = snapshot(Some("preserve_component"));
        assert_eq!(snap.resolution_secs, 60);
        assert_eq!(snap.retention_secs, 900);
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.components[0].buckets[0].unintentional, 6);
    }

    #[test]
    fn out_of_order_writes_preserve_in_window_and_ignore_stale_slot() {
        let tracker = DropTracker::new(60, 180);
        let comp: Arc<str> = Arc::from("skew_comp");
        tracker.record_at(120, &comp, true, 2);
        // Minor skew into an earlier in-window bucket is preserved.
        tracker.record_at(60, &comp, false, 3);
        // Roll over slot 1 (60 -> 240).
        tracker.record_at(240, &comp, true, 4);
        // Stale write for 60 must not clobber the rolled-over 240 bucket.
        tracker.record_at(60, &comp, false, 99);

        let snap = tracker.snapshot_at(240, Some("skew_comp"));
        assert_eq!(snap.components.len(), 1);
        assert_eq!(
            snap.components[0].buckets,
            vec![
                DropBucketSnapshot {
                    start_secs: 120,
                    duration_secs: 60,
                    intentional: 2,
                    unintentional: 0,
                },
                DropBucketSnapshot {
                    start_secs: 240,
                    duration_secs: 60,
                    intentional: 4,
                    unintentional: 0,
                },
            ]
        );
    }

    #[test]
    fn concurrent_drops_across_threads_preserve_all_counts() {
        let tracker = Arc::new(DropTracker::new(60, 900));
        let threads = 8u64;
        let per_thread = 1_000u64;

        std::thread::scope(|scope| {
            for tid in 0..threads {
                let tracker = Arc::clone(&tracker);
                scope.spawn(move || {
                    let shared: Arc<str> = Arc::from("shared_filter");
                    let own: Arc<str> = Arc::from(format!("worker_{tid}"));
                    for i in 0..per_thread {
                        // Exercise both same-bucket concurrency and bucket rollover.
                        let ts = 600 + (i / 250) * 60;
                        tracker.record_at(ts, &shared, i % 2 == 0, 1);
                        tracker.record_at(ts, &own, false, 1);
                    }
                });
            }

            let reader_tracker = Arc::clone(&tracker);
            scope.spawn(move || {
                for _ in 0..100 {
                    let snap = reader_tracker.snapshot_at(780, None);
                    assert_eq!(snap.resolution_secs, 60);
                }
            });
        });

        let snap = tracker.snapshot_at(780, Some("shared_filter"));
        assert_eq!(snap.components.len(), 1);
        let total_int: u64 = snap.components[0]
            .buckets
            .iter()
            .map(|b| b.intentional)
            .sum();
        let total_unint: u64 = snap.components[0]
            .buckets
            .iter()
            .map(|b| b.unintentional)
            .sum();
        assert_eq!(total_int, threads * (per_thread / 2));
        assert_eq!(total_unint, threads * (per_thread / 2));
    }

    #[test]
    fn snapshot_flushes_pending_drops_while_span_is_still_entered() {
        use vector_common::internal_event::{ComponentEventsDropped, INTENTIONAL, emit};

        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("transform", component_id = "in_span_snapshot");
            {
                let _enter = span.enter();
                emit(ComponentEventsDropped::<INTENTIONAL> {
                    count: 5,
                    reason: "filtered",
                });

                let mid = snapshot(Some("in_span_snapshot"));
                assert_eq!(mid.components.len(), 1);
                assert_eq!(mid.components[0].buckets[0].intentional, 5);
            }

            // Exiting the span after a mid-span snapshot must not double-count.
            let after = snapshot(Some("in_span_snapshot"));
            assert_eq!(after.components.len(), 1);
            assert_eq!(after.components[0].buckets[0].intentional, 5);
        });
    }

    #[test]
    fn batched_drops_above_threshold_flush_accurately() {
        use vector_common::internal_event::{ComponentEventsDropped, INTENTIONAL, emit};

        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);
        let total = BATCH_FLUSH_THRESHOLD + 17;
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("transform", component_id = "batched_filter");
            let _enter = span.enter();
            for _ in 0..total {
                emit(ComponentEventsDropped::<INTENTIONAL> {
                    count: 1,
                    reason: "filtered",
                });
            }
        });

        let snap = snapshot(Some("batched_filter"));
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.components[0].buckets[0].intentional, total);
    }

    #[test]
    fn init_reconfigure_discards_stale_in_flight_span_drops() {
        use vector_common::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};

        let _guard = TEST_LOCK.blocking_lock();
        init(true, 60, 900);
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("transform", component_id = "stale_in_flight");
            {
                let _enter = span.enter();
                emit(ComponentEventsDropped::<UNINTENTIONAL> {
                    count: 3,
                    reason: "before_reload",
                });
                // Reconfigure while drops are still buffered in the span frame.
                init(true, 30, 300);
            }
        });

        let snap = snapshot(Some("stale_in_flight"));
        assert_eq!(snap.resolution_secs, 30);
        assert_eq!(snap.retention_secs, 300);
        assert_eq!(snap.components.len(), 0);
    }

    #[test]
    fn disabled_tracking_skips_span_stack_and_toggling_keeps_stack_balanced() {
        let _guard = TEST_LOCK.blocking_lock();
        init(false, 60, 900);
        let subscriber = tracing_subscriber::registry().with(ComponentContextLayer);
        tracing::subscriber::with_default(subscriber, || {
            let span_disabled = tracing::info_span!("disabled", component_id = "disabled_comp");
            {
                let _enter = span_disabled.enter();
                // Tracking is disabled, so on_enter must not push onto the stack.
                assert_eq!(current_component_id().as_ref(), "unknown");
                init(true, 60, 900);
            }
            assert_eq!(current_component_id().as_ref(), "unknown");

            let outer = tracing::info_span!("outer", component_id = "outer_comp");
            {
                let _outer = outer.enter();
                assert_eq!(current_component_id().as_ref(), "outer_comp");

                init(false, 60, 900);
                let inner = tracing::info_span!("inner", component_id = "inner_comp");
                {
                    let _inner = inner.enter();
                    // Inner span was entered while disabled, so outer stays active.
                    assert_eq!(current_component_id().as_ref(), "outer_comp");
                    init(true, 60, 900);
                }
                // Exiting the unpushed inner span must not pop the outer frame.
                assert_eq!(current_component_id().as_ref(), "outer_comp");
            }
            assert_eq!(current_component_id().as_ref(), "unknown");
        });
    }
}
