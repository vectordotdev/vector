//! Allocation tracking exposed via internal telemetry.

mod allocator;
use std::{
    cell::Cell,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use arr_macro::arr;
use rand_distr::num_traits::ToPrimitive;
use vector_common::{
    counter, gauge,
    internal_event::{CounterName, GaugeName},
};

use self::allocator::Tracer;
pub(crate) use self::allocator::{
    AllocationGroupId, AllocationLayer, GroupedTraceableAllocator, without_allocation_tracing,
};

const NUM_GROUPS: usize = 256;

// Allocations are not tracked during startup.
// We use the Relaxed ordering for both stores and loads of this atomic as no other threads exist when
// this code is running, and all future threads will have a happens-after relationship with
// this thread -- the main thread -- ensuring that they see the latest value of TRACK_ALLOCATIONS.
pub static TRACK_ALLOCATIONS: AtomicBool = AtomicBool::new(false);

pub fn is_allocation_tracing_enabled() -> bool {
    TRACK_ALLOCATIONS.load(Ordering::Acquire)
}

/// Track allocations and deallocations separately.
struct GroupMemStatsStorage {
    allocations: [AtomicU64; NUM_GROUPS],
    deallocations: [AtomicU64; NUM_GROUPS],
}

// Reporting interval in milliseconds.
pub static REPORTING_INTERVAL_MS: AtomicU64 = AtomicU64::new(5000);

/// A registry for tracking each thread's group memory statistics.
static THREAD_LOCAL_REFS: Mutex<Vec<&'static GroupMemStatsStorage>> = Mutex::new(Vec::new());

/// Storages released by exited threads. They stay in [`THREAD_LOCAL_REFS`], so undrained counts
/// are still reported.
static FREE_STATS: Mutex<Vec<&'static GroupMemStatsStorage>> = Mutex::new(Vec::new());

/// Group memory statistics per thread.
struct GroupMemStats {
    stats: &'static GroupMemStatsStorage,
}

impl GroupMemStats {
    /// Allocates a [`GroupMemStatsStorage`], and updates the global [`THREAD_LOCAL_REFS`] registry
    /// with a reference to this newly allocated memory.
    ///
    /// Reuses a storage released by an exited thread instead, if one is available.
    pub(crate) fn new() -> Self {
        if let Some(stats) = FREE_STATS.lock().unwrap().pop() {
            _ = STATS_RELEASE.try_with(|release| release.0.set(Some(stats)));
            return GroupMemStats { stats };
        }
        let mut mutex = THREAD_LOCAL_REFS.lock().unwrap();
        let stats_ref: &'static GroupMemStatsStorage = Box::leak(Box::new(GroupMemStatsStorage {
            allocations: arr![AtomicU64::new(0) ; 256],
            deallocations: arr![AtomicU64::new(0) ; 256],
        }));
        let group_mem_stats = GroupMemStats { stats: stats_ref };
        mutex.push(stats_ref);
        _ = STATS_RELEASE.try_with(|release| release.0.set(Some(stats_ref)));
        group_mem_stats
    }
}

/// Returns this thread's storage to [`FREE_STATS`] when the thread exits.
///
/// This is kept separate from [`GroupMemStats`], which must not implement `Drop`: a destructor
/// would make `GROUP_MEM_STATS` inaccessible to (de)allocations made by later thread-local
/// destructors. Those keep writing to the released storage, which is safe because the counters
/// are atomic and only ever summed.
struct StatsRelease(Cell<Option<&'static GroupMemStatsStorage>>);

impl Drop for StatsRelease {
    fn drop(&mut self) {
        if let Some(stats) = self.0.take() {
            FREE_STATS.lock().unwrap().push(stats);
        }
    }
}

thread_local! {
    static GROUP_MEM_STATS: GroupMemStats = GroupMemStats::new();
    static STATS_RELEASE: StatsRelease = const { StatsRelease(Cell::new(None)) };
}

struct GroupInfo {
    kind: String,
    type_name: String,
    id: String,
}

impl GroupInfo {
    const fn new() -> Self {
        Self {
            kind: String::new(),
            type_name: String::new(),
            id: String::new(),
        }
    }
}

static GROUP_INFO: [Mutex<GroupInfo>; NUM_GROUPS] = arr![Mutex::new(GroupInfo::new()); 256];

pub type Allocator<A> = GroupedTraceableAllocator<A, MainTracer>;

pub const fn get_grouped_tracing_allocator<A>(allocator: A) -> Allocator<A> {
    GroupedTraceableAllocator::new(allocator, MainTracer)
}

pub struct MainTracer;

// https://github.com/vectordotdev/vector/issues/23659
#[allow(clippy::inline_always, reason = "Retain hot-path inlining")]
impl Tracer for MainTracer {
    #[inline(always)]
    fn trace_allocation(&self, object_size: usize, group_id: AllocationGroupId) {
        // Handle the case when thread local destructor is ran.
        _ = GROUP_MEM_STATS.try_with(|t| {
            t.stats.allocations[group_id.as_raw() as usize]
                .fetch_add(object_size as u64, Ordering::Relaxed)
        });
    }

    #[inline(always)]
    fn trace_deallocation(&self, object_size: usize, source_group_id: AllocationGroupId) {
        // Handle the case when thread local destructor is ran.
        _ = GROUP_MEM_STATS.try_with(|t| {
            t.stats.deallocations[source_group_id.as_raw() as usize]
                .fetch_add(object_size as u64, Ordering::Relaxed)
        });
    }
}

/// Initializes allocation tracing.
///
/// # Panics
///
/// Panics if an allocation-group metadata lock is poisoned or the reporting thread cannot be spawned.
pub fn init_allocation_tracing() {
    for group in &GROUP_INFO {
        let mut writer = group.lock().unwrap();
        *writer = GroupInfo {
            kind: "root".to_string(),
            type_name: "root".to_string(),
            id: "root".to_string(),
        };
    }
    let alloc_processor = thread::Builder::new().name("vector-alloc-processor".to_string());
    alloc_processor
        .spawn(|| {
            without_allocation_tracing(|| {
                loop {
                    report_allocations();
                    thread::sleep(Duration::from_millis(
                        REPORTING_INTERVAL_MS.load(Ordering::Relaxed),
                    ));
                }
            });
        })
        .unwrap();
}

fn report_allocations() {
    for (group_idx, group) in GROUP_INFO.iter().enumerate() {
        let mut allocations_diff = 0;
        let mut deallocations_diff = 0;
        let mutex = THREAD_LOCAL_REFS.lock().unwrap();
        for idx in 0..mutex.len() {
            allocations_diff += mutex[idx].allocations[group_idx].swap(0, Ordering::Relaxed);
            deallocations_diff += mutex[idx].deallocations[group_idx].swap(0, Ordering::Relaxed);
        }
        if allocations_diff == 0 && deallocations_diff == 0 {
            continue;
        }
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(clippy::cast_possible_wrap, reason = "Preserve signed byte deltas")]
        let mem_used_diff = allocations_diff as i64 - deallocations_diff as i64;
        let group_info = group.lock().unwrap();
        if allocations_diff > 0 {
            counter!(
                CounterName::ComponentAllocatedBytesTotal, "component_kind" => group_info.kind.clone(),
                "component_type" => group_info.type_name.clone(),
                "component_id" => group_info.id.clone()).increment(allocations_diff);
        }
        if deallocations_diff > 0 {
            counter!(
                CounterName::ComponentDeallocatedBytesTotal, "component_kind" => group_info.kind.clone(),
                "component_type" => group_info.type_name.clone(),
                "component_id" => group_info.id.clone()).increment(deallocations_diff);
        }
        if mem_used_diff > 0 {
            gauge!(
                GaugeName::ComponentAllocatedBytes, "component_type" => group_info.type_name.clone(),
                "component_id" => group_info.id.clone(),
                "component_kind" => group_info.kind.clone())
                .increment(mem_used_diff.to_f64().expect("failed to convert mem_used from int to float"));
        }
        if mem_used_diff < 0 {
            gauge!(
                GaugeName::ComponentAllocatedBytes, "component_type" => group_info.type_name.clone(),
                "component_id" => group_info.id.clone(),
                "component_kind" => group_info.kind.clone())
                .decrement(-mem_used_diff.to_f64().expect("failed to convert mem_used from int to float"));
        }
    }
}

/// Acquires an allocation group ID.
///
/// This creates an allocation group which allows callers to enter/exit the allocation group context, associating all
/// (de)allocations within the context with that group. An allocation group ID must be "attached" to
/// a [`tracing::Span`] to achieve this" we utilize the logical invariants provided by spans --
/// entering, exiting, and how spans exist as a stack -- in order to handle keeping the "current
/// allocation group" accurate across all threads.
///
/// # Panics
///
/// Panics if the allocation-group metadata lock is poisoned.
pub fn acquire_allocation_group_id(
    component_id: String,
    component_type: String,
    component_kind: String,
) -> AllocationGroupId {
    if let Some(group_id) = AllocationGroupId::register()
        && let Some(group_lock) = GROUP_INFO.get(group_id.as_raw() as usize)
    {
        let mut writer = group_lock.lock().unwrap();
        *writer = GroupInfo {
            kind: component_kind,
            type_name: component_type,
            id: component_id,
        };

        return group_id;
    }

    warn!(
        "Maximum number of registrable allocation group IDs reached ({NUM_GROUPS}). Allocations for component '{component_id}' will be attributed to the root allocation group."
    );
    AllocationGroupId::ROOT
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use vector_lib::{
        event::MetricValue,
        metrics::{Controller, init_test},
    };

    use super::*;

    /// Serializes tests that read counters, since `report_allocations` drains every group.
    static COUNTERS_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn deallocation_during_thread_teardown_is_counted() {
        struct LateFree(AllocationGroupId);
        impl Drop for LateFree {
            fn drop(&mut self) {
                MainTracer.trace_deallocation(7, self.0);
            }
        }
        thread_local! {
            static LATE_FREE: Cell<Option<LateFree>> = const { Cell::new(None) };
        }

        let _guard = COUNTERS_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let group = AllocationGroupId::register().unwrap();
        thread::spawn(move || {
            // Registered before `STATS_RELEASE`, so this runs after the storage is released.
            LATE_FREE.with(|late| late.set(Some(LateFree(group))));
            MainTracer.trace_allocation(7, group);
        })
        .join()
        .unwrap();

        let deallocated: u64 = THREAD_LOCAL_REFS
            .lock()
            .unwrap()
            .iter()
            .map(|stats| stats.deallocations[group.as_raw() as usize].load(Ordering::Relaxed))
            .sum();
        assert_eq!(deallocated, 7);
    }

    #[test]
    fn exited_thread_storage_is_reused() {
        const THREADS: usize = 100;
        let registered = || THREAD_LOCAL_REFS.lock().unwrap().len();

        let before = registered();
        for _ in 0..THREADS {
            thread::spawn(|| MainTracer.trace_allocation(1, AllocationGroupId::ROOT))
                .join()
                .unwrap();
        }
        let grown = registered() - before;

        // Each thread should reuse the previous one's storage; slack covers concurrent tests.
        assert!(
            grown <= 3,
            "{THREADS} sequential threads registered {grown} new storages"
        );
    }

    #[test]
    fn reports_thread_totals_and_drains_each_interval() {
        let _guard = COUNTERS_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        init_test();
        let group = acquire_allocation_group_id(
            "allocation-test".into(),
            "demo_logs".into(),
            "source".into(),
        );
        assert_ne!(group, AllocationGroupId::ROOT);
        let controller = Controller::get().unwrap();
        let capture = || {
            controller
                .capture_metrics()
                .into_iter()
                .filter(|metric| {
                    metric.tag_value("component_id").as_deref() == Some("allocation-test")
                })
                .map(|metric| {
                    assert_eq!(
                        metric.tag_value("component_type").as_deref(),
                        Some("demo_logs")
                    );
                    assert_eq!(
                        metric.tag_value("component_kind").as_deref(),
                        Some("source")
                    );
                    (metric.name().to_owned(), metric.value().clone())
                })
                .collect::<BTreeMap<_, _>>()
        };

        report_allocations();
        assert!(capture().is_empty());

        thread::spawn(move || {
            MainTracer.trace_allocation(60, group);
            MainTracer.trace_deallocation(10, group);
        })
        .join()
        .unwrap();

        // The first interval combines live-thread and exited-thread statistics. Later intervals
        // exercise no activity, deallocations alone, and equal allocations/deallocations.
        for (allocated, deallocated, total_allocated, total_deallocated, outstanding) in [
            (100, 20, 160.0, 30.0, 130.0),
            (0, 0, 160.0, 30.0, 130.0),
            (0, 130, 160.0, 160.0, 0.0),
            (10, 10, 170.0, 170.0, 0.0),
        ] {
            MainTracer.trace_allocation(allocated, group);
            MainTracer.trace_deallocation(deallocated, group);

            report_allocations();
            assert_eq!(
                capture(),
                BTreeMap::from([
                    (
                        "component_allocated_bytes".into(),
                        MetricValue::Gauge { value: outstanding },
                    ),
                    (
                        "component_allocated_bytes_total".into(),
                        MetricValue::Counter {
                            value: total_allocated
                        },
                    ),
                    (
                        "component_deallocated_bytes_total".into(),
                        MetricValue::Counter {
                            value: total_deallocated
                        },
                    ),
                ])
            );
            for stats in THREAD_LOCAL_REFS.lock().unwrap().iter() {
                assert_eq!(
                    stats.allocations[group.as_raw() as usize].load(Ordering::Relaxed),
                    0
                );
                assert_eq!(
                    stats.deallocations[group.as_raw() as usize].load(Ordering::Relaxed),
                    0
                );
            }
        }
    }
}
