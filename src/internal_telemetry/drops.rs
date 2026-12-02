//! Internal event drop tracking backed by a fixed-size circular buffer per component.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use tracing::Subscriber;
use tracing_core::{Field, span};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

pub use vector_lib::config::{
    DEFAULT_DROP_RESOLUTION_SECS as DEFAULT_RESOLUTION_SECS,
    DEFAULT_DROP_RETENTION_SECS as DEFAULT_RETENTION_SECS,
};

thread_local! {
    static COMPONENT_ID_STACK: RefCell<Vec<Arc<str>>> = const { RefCell::new(Vec::new()) };
}

static UNKNOWN_COMPONENT_ID: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from("unknown"));

static DROP_TRACKING_ENABLED: AtomicBool = AtomicBool::new(true);

static GLOBAL_DROP_TRACKER: LazyLock<Mutex<DropTracker>> = LazyLock::new(|| {
    Mutex::new(DropTracker::new(
        DEFAULT_RESOLUTION_SECS,
        DEFAULT_RETENTION_SECS,
    ))
});

#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Returns the `component_id` of the innermost entered component span on the current thread,
/// or `"unknown"` if no component span is active.
fn current_component_id() -> Arc<str> {
    COMPONENT_ID_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .cloned()
            .unwrap_or_else(|| Arc::clone(&UNKNOWN_COMPONENT_ID))
    })
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn record_drop_from_hook(count: u64, intentional: bool) {
    if !DROP_TRACKING_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let component_id = current_component_id();
    let now = now_epoch_secs();
    if let Ok(mut tracker) = GLOBAL_DROP_TRACKER.lock() {
        tracker.record_at(now, component_id, intentional, count);
    }
}

/// Initializes or reconfigures the global drop tracker and registers the drop hook when enabled.
pub fn init(enabled: bool, resolution_secs: u64, retention_secs: u64) {
    if !enabled {
        DROP_TRACKING_ENABLED.store(false, Ordering::Release);
        if let Ok(mut tracker) = GLOBAL_DROP_TRACKER.lock() {
            tracker.reconfigure(resolution_secs, retention_secs);
            tracker.clear();
        }
        return;
    }

    // Register the hook before enabling tracking so no drops can be observed as
    // enabled without a hook in place.
    vector_common::internal_event::set_drop_hook(record_drop_from_hook);

    match GLOBAL_DROP_TRACKER.lock() {
        Ok(mut tracker) => {
            tracker.reconfigure(resolution_secs, retention_secs);
            // Publish `enabled` only once the tracker dimensions are up to date, so
            // concurrent readers never observe `enabled == true` with stale dimensions.
            DROP_TRACKING_ENABLED.store(true, Ordering::Release);
        }
        Err(_) => {
            // The tracker lock is poisoned; still enable tracking so behavior is not
            // silently stuck off. Readers fall back to an empty snapshot on lock errors.
            DROP_TRACKING_ENABLED.store(true, Ordering::Release);
        }
    }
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
    let now = now_epoch_secs();
    match GLOBAL_DROP_TRACKER.lock() {
        Ok(tracker) => tracker.snapshot_at(now, component_id_filter),
        Err(_) => DropSnapshot {
            resolution_secs: DEFAULT_RESOLUTION_SECS,
            retention_secs: DEFAULT_RETENTION_SECS,
            components: Vec::new(),
        },
    }
}

/// Tracing layer that tracks the active `component_id` span field in a thread-local stack.
#[derive(Default)]
pub(crate) struct ComponentContextLayer;

struct ComponentIdExt(Arc<str>);

#[derive(Default)]
struct ComponentIdVisitor(Option<Arc<str>>);

impl tracing::field::Visit for ComponentIdVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "component_id" {
            self.0 = Some(Arc::from(value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "component_id" {
            let formatted = format!("{value:?}");
            let trimmed = formatted.trim_matches('"');
            self.0 = Some(Arc::from(trimmed));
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
        if let Some(span) = ctx.span(id)
            && let Some(ext) = span.extensions().get::<ComponentIdExt>()
        {
            COMPONENT_ID_STACK.with(|stack| stack.borrow_mut().push(Arc::clone(&ext.0)));
        }
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && span.extensions().get::<ComponentIdExt>().is_some()
        {
            COMPONENT_ID_STACK.with(|stack| {
                stack.borrow_mut().pop();
            });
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
    const fn reset(&mut self, start_secs: u64) {
        self.start_secs = start_secs;
        self.intentional = 0;
        self.unintentional = 0;
    }

    const fn is_empty(&self) -> bool {
        self.intentional == 0 && self.unintentional == 0
    }
}

/// Fixed-size circular buffer of drop buckets for a single component.
#[derive(Debug)]
struct ComponentDropBuffer {
    buckets: Box<[DropBucket]>,
    current_idx: usize,
    initialized: bool,
}

impl ComponentDropBuffer {
    fn new(num_buckets: usize) -> Self {
        Self {
            buckets: vec![DropBucket::default(); num_buckets].into_boxed_slice(),
            current_idx: 0,
            initialized: false,
        }
    }

    fn advance_to(&mut self, bucket_start: u64, bucket_duration_secs: u64) {
        if !self.initialized {
            self.buckets[0].reset(bucket_start);
            self.current_idx = 0;
            self.initialized = true;
            return;
        }

        let current_start = self.buckets[self.current_idx].start_secs;
        if bucket_start <= current_start {
            return;
        }

        let steps = (bucket_start - current_start) / bucket_duration_secs;
        let len = self.buckets.len();
        if steps >= len as u64 {
            for bucket in &mut self.buckets {
                bucket.reset(0);
            }
            self.current_idx = 0;
            self.buckets[0].reset(bucket_start);
        } else {
            #[allow(clippy::cast_possible_truncation)]
            let steps_usize = steps as usize;
            for step in 1..=steps_usize {
                self.current_idx = (self.current_idx + 1) % len;
                let slot_start = current_start + (step as u64) * bucket_duration_secs;
                self.buckets[self.current_idx].reset(slot_start);
            }
        }
    }

    fn record_at(
        &mut self,
        bucket_start: u64,
        bucket_duration_secs: u64,
        intentional: bool,
        count: u64,
    ) {
        self.advance_to(bucket_start, bucket_duration_secs);

        let bucket = &mut self.buckets[self.current_idx];
        if bucket.start_secs != bucket_start {
            return;
        }

        if intentional {
            bucket.intentional = bucket.intentional.saturating_add(count);
        } else {
            bucket.unintentional = bucket.unintentional.saturating_add(count);
        }
    }

    fn snapshot_at(
        &self,
        min_bucket_start: u64,
        current_bucket_start: u64,
        bucket_duration_secs: u64,
    ) -> Vec<DropBucketSnapshot> {
        let mut buckets: Vec<DropBucketSnapshot> = self
            .buckets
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
    resolution_secs: u64,
    retention_secs: u64,
    num_buckets: usize,
    components: HashMap<Arc<str>, ComponentDropBuffer>,
}

impl DropTracker {
    /// Creates a new `DropTracker` with the given bucket resolution and rolling retention.
    ///
    /// Durations are clamped so `resolution_secs >= 1` and
    /// `retention_secs >= resolution_secs`.
    #[must_use]
    pub fn new(resolution_secs: u64, retention_secs: u64) -> Self {
        let resolution_secs = resolution_secs.max(1);
        let num_buckets = (retention_secs / resolution_secs).max(1);
        let effective_retention_secs = num_buckets.saturating_mul(resolution_secs);
        #[allow(clippy::cast_possible_truncation)]
        let num_buckets_usize = num_buckets as usize;

        Self {
            resolution_secs,
            retention_secs: effective_retention_secs,
            num_buckets: num_buckets_usize,
            components: HashMap::new(),
        }
    }

    /// Reconfigures the tracker if either duration changed, resetting all component buffers.
    pub fn reconfigure(&mut self, resolution_secs: u64, retention_secs: u64) {
        let resolution_secs = resolution_secs.max(1);
        let num_buckets = (retention_secs / resolution_secs).max(1);
        let effective_retention_secs = num_buckets.saturating_mul(resolution_secs);

        if self.resolution_secs != resolution_secs
            || self.retention_secs != effective_retention_secs
        {
            *self = Self::new(resolution_secs, effective_retention_secs);
        }
    }

    /// Clears all tracked component buffers.
    pub fn clear(&mut self) {
        self.components.clear();
    }

    /// Records `count` dropped events for `component_id` at `now_secs` (Unix epoch seconds).
    pub fn record_at(
        &mut self,
        now_secs: u64,
        component_id: Arc<str>,
        intentional: bool,
        count: u64,
    ) {
        if count == 0 {
            return;
        }

        let bucket_start = (now_secs / self.resolution_secs) * self.resolution_secs;
        let num_buckets = self.num_buckets;
        let buffer = self
            .components
            .entry(component_id)
            .or_insert_with(|| ComponentDropBuffer::new(num_buckets));
        buffer.record_at(bucket_start, self.resolution_secs, intentional, count);
    }

    /// Returns a chronological snapshot of active buckets within the rolling window at `now_secs`.
    #[must_use]
    pub fn snapshot_at(&self, now_secs: u64, component_id_filter: Option<&str>) -> DropSnapshot {
        let current_bucket_start = (now_secs / self.resolution_secs) * self.resolution_secs;
        let window_span = (self.num_buckets as u64 - 1).saturating_mul(self.resolution_secs);
        let min_bucket_start = current_bucket_start.saturating_sub(window_span);

        let mut components: Vec<ComponentDropSnapshot> = self
            .components
            .iter()
            .filter(|(id, _)| component_id_filter.is_none_or(|filter| id.as_ref() == filter))
            .filter_map(|(id, buffer)| {
                let buckets = buffer.snapshot_at(
                    min_bucket_start,
                    current_bucket_start,
                    self.resolution_secs,
                );
                if buckets.is_empty() {
                    None
                } else {
                    Some(ComponentDropSnapshot {
                        component_id: id.to_string(),
                        buckets,
                    })
                }
            })
            .collect();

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
        let mut tracker = DropTracker::new(60, 900);
        tracker.record_at(125, Arc::from("my_sink"), false, 3);
        tracker.record_at(179, Arc::from("my_sink"), false, 7);
        tracker.record_at(150, Arc::from("my_sink"), true, 2);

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
        let mut tracker = DropTracker::new(60, 180);
        tracker.record_at(60, Arc::from("a"), false, 1);
        tracker.record_at(120, Arc::from("a"), true, 2);
        tracker.record_at(180, Arc::from("a"), false, 3);
        // Wraps around, clears slot 0 (which held start=60), and records into start=240
        tracker.record_at(240, Arc::from("a"), true, 4);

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
        let mut tracker = DropTracker::new(60, 900);
        tracker.record_at(60, Arc::from("a"), false, 5);

        assert_eq!(tracker.snapshot_at(900, None).components.len(), 1);
        assert_eq!(tracker.snapshot_at(960, None).components.len(), 0);
    }

    #[test]
    fn snapshot_filters_by_component_id() {
        let mut tracker = DropTracker::new(60, 900);
        tracker.record_at(120, Arc::from("comp_a"), false, 5);
        tracker.record_at(120, Arc::from("comp_b"), true, 3);

        let snap = tracker.snapshot_at(120, Some("comp_b"));
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.components[0].component_id, "comp_b");
        assert_eq!(snap.components[0].buckets[0].intentional, 3);
    }

    #[test]
    fn component_context_layer_tracks_nested_spans() {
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
        assert_eq!(snap_reloaded.components, Vec::new());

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
        assert_eq!(snapshot(Some("toggle_component")).components, Vec::new());

        // Drops emitted while disabled are ignored.
        emit_unintentional_drop("toggle_component", 9);
        assert_eq!(snapshot(Some("toggle_component")).components, Vec::new());

        init(true, 15, 120);

        let snap = snapshot(Some("toggle_component"));
        assert_eq!(snap.resolution_secs, 15);
        assert_eq!(snap.retention_secs, 120);
        assert_eq!(snap.components, Vec::new());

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
}
