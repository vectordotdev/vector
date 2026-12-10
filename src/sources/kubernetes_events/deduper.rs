//! Deduplication state for Kubernetes events, keyed by object UID and `resourceVersion`.

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use k8s_openapi::api::events::v1::Event as KubeEvent;
use lru::LruCache;
use tokio::time::Instant;

/// Deduplication cache keyed by event UID.
///
/// Entries are kept in least-recently-seen order, so expired entries are always at the LRU end
/// and can be pruned without scanning the whole cache. The cache is bounded both by `retention`
/// and by `max_entries`.
pub(super) struct Deduper {
    entries: LruCache<String, CachedEvent>,
    retention: Duration,
    max_entries: NonZeroUsize,
}

struct CachedEvent {
    event: Option<Arc<KubeEvent>>,
    resource_version: String,
    last_seen: Instant,
}

#[derive(Debug)]
pub(super) enum DedupResult {
    Added,
    Updated { previous: Option<Arc<KubeEvent>> },
    Duplicate,
}

/// A dedupe entry that is only committed once the corresponding Vector event has been handed to
/// the topology, so that undelivered events are re-evaluated instead of silently marked seen.
pub(super) struct PendingDedupeRecord {
    pub(super) uid: String,
    pub(super) resource_version: String,
    pub(super) event: Option<Arc<KubeEvent>>,
}

impl Deduper {
    pub(super) fn new(retention: Duration, max_entries: NonZeroUsize) -> Self {
        Self {
            // Unbounded so that capacity is not preallocated; `max_entries` is enforced in
            // `commit`.
            entries: LruCache::unbounded(),
            retention,
            max_entries,
        }
    }

    pub(super) fn evaluate(
        &mut self,
        uid: &str,
        resource_version: &str,
        include_previous: bool,
    ) -> DedupResult {
        let now = Instant::now();
        self.prune_at(now);

        // `peek_mut` keeps the LRU order untouched; recency is only refreshed together with
        // `last_seen` so that the LRU end always holds the oldest entry.
        match self.entries.peek_mut(uid) {
            Some(entry) => {
                if resource_version == entry.resource_version {
                    entry.last_seen = now;
                    self.entries.promote(uid);
                    DedupResult::Duplicate
                } else {
                    let previous = include_previous.then(|| entry.event.clone()).flatten();
                    DedupResult::Updated { previous }
                }
            }
            None => DedupResult::Added,
        }
    }

    pub(super) fn commit(&mut self, record: PendingDedupeRecord) {
        let now = Instant::now();
        self.prune_at(now);
        self.entries.put(
            record.uid,
            CachedEvent {
                event: record.event,
                resource_version: record.resource_version,
                last_seen: now,
            },
        );

        let mut evicted = 0usize;
        while self.entries.len() > self.max_entries.get() {
            self.entries.pop_lru();
            evicted += 1;
        }
        if evicted > 0 {
            debug!(
                message = "Kubernetes events deduplication cache is full; evicted least recently seen entries.",
                evicted,
                max_entries = self.max_entries.get(),
            );
        }
    }

    /// Returns when the oldest retained entry expires, or `None` if the cache is empty or the
    /// retention deadline cannot be represented as an [`Instant`].
    pub(super) fn next_expiration(&self) -> Option<Instant> {
        self.entries
            .peek_lru()
            .and_then(|(_, entry)| entry.last_seen.checked_add(self.retention))
    }

    pub(super) fn prune(&mut self) {
        self.prune_at(Instant::now());
    }

    /// Removes expired entries. Because entries are ordered by `last_seen`, this only touches
    /// expired entries plus one live entry.
    fn prune_at(&mut self, now: Instant) {
        while self
            .entries
            .peek_lru()
            .is_some_and(|(_, entry)| entry.is_expired(now, self.retention))
        {
            self.entries.pop_lru();
        }
    }

    pub(super) fn remove(&mut self, uid: &str) {
        self.entries.pop(uid);
    }

    /// Retains resource versions for replay suppression while discarding payloads that may no
    /// longer represent the version most recently delivered by another leader.
    pub(super) fn invalidate_previous_events(&mut self) {
        for (_, entry) in &mut self.entries {
            entry.event = None;
        }
    }
}

impl CachedEvent {
    fn is_expired(&self, now: Instant, retention: Duration) -> bool {
        now.saturating_duration_since(self.last_seen) >= retention
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_util::make_event;
    use super::*;
    use chrono::{TimeZone, Utc};

    fn ago(duration: Duration) -> Instant {
        Instant::now()
            .checked_sub(duration)
            .expect("test durations fit before the current instant")
    }

    fn commit_event(deduper: &mut Deduper, uid: &str, resource_version: &str) {
        let ts = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        deduper.commit(PendingDedupeRecord {
            uid: uid.to_string(),
            resource_version: resource_version.to_string(),
            event: Some(Arc::new(make_event(uid, resource_version, ts))),
        });
    }

    #[test]
    fn adds_updates_and_defers_commit() {
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);

        // Evaluate must not mutate state until commit.
        assert!(matches!(
            deduper.evaluate("uid", "z", false),
            DedupResult::Added
        ));
        assert!(!deduper.entries.contains("uid"));

        commit_event(&mut deduper, "uid", "z");
        assert!(matches!(
            deduper.evaluate("uid", "z", true),
            DedupResult::Duplicate
        ));

        // Resource versions are opaque ("z" -> "a" is an update), and evaluate leaves the
        // previously cached payload intact until commit.
        match deduper.evaluate("uid", "a", true) {
            DedupResult::Updated { previous } => {
                assert_eq!(
                    previous.unwrap().metadata.resource_version.as_deref(),
                    Some("z")
                );
            }
            other => panic!("expected DedupResult::Updated, got {other:?}"),
        }
        assert_eq!(
            deduper
                .entries
                .peek("uid")
                .map(|e| e.resource_version.as_str()),
            Some("z")
        );

        commit_event(&mut deduper, "uid", "a");
        assert_eq!(
            deduper
                .entries
                .peek("uid")
                .map(|e| e.resource_version.as_str()),
            Some("a")
        );
    }

    #[test]
    fn expiration_pruning_and_lru_order() {
        let retention = Duration::from_secs(60);
        let mut deduper = Deduper::new(retention, NonZeroUsize::MAX);

        // Replaying the same resourceVersion refreshes TTL.
        commit_event(&mut deduper, "replayed", "1");
        deduper.entries.peek_mut("replayed").unwrap().last_seen =
            ago(retention.saturating_sub(Duration::from_secs(1)));
        assert!(matches!(
            deduper.evaluate("replayed", "1", false),
            DedupResult::Duplicate
        ));
        deduper.prune();
        assert!(deduper.entries.contains("replayed"));

        // Evaluating an expired UID lazily evicts it and treats it as Added.
        deduper.entries.peek_mut("replayed").unwrap().last_seen =
            ago(retention + Duration::from_secs(1));
        assert!(matches!(
            deduper.evaluate("replayed", "1", false),
            DedupResult::Added
        ));
        assert!(!deduper.entries.contains("replayed"));

        // Evaluating an update must not promote `old` ahead of `live`, so pruning still removes it.
        commit_event(&mut deduper, "old", "1");
        commit_event(&mut deduper, "live", "1");
        assert!(matches!(
            deduper.evaluate("old", "2", false),
            DedupResult::Updated { .. }
        ));
        deduper.entries.peek_mut("old").unwrap().last_seen =
            ago(retention + Duration::from_secs(1));
        deduper.prune();
        assert!(!deduper.entries.contains("old"));
        assert!(deduper.entries.contains("live"));
    }

    #[test]
    fn capacity_evicts_lru_and_updates_in_place() {
        let mut deduper = Deduper::new(Duration::from_secs(3600), NonZeroUsize::new(2).unwrap());
        commit_event(&mut deduper, "a", "1");
        commit_event(&mut deduper, "b", "1");

        // Updating an existing UID at capacity must replace in place without evicting siblings.
        commit_event(&mut deduper, "a", "2");
        assert_eq!(deduper.entries.len(), 2);
        assert!(matches!(
            deduper.evaluate("a", "2", false),
            DedupResult::Duplicate
        ));
        assert!(matches!(
            deduper.evaluate("b", "1", false),
            DedupResult::Duplicate
        ));

        // Seeing `a` again makes `b` the least recently seen entry; adding `c` evicts `b`.
        assert!(matches!(
            deduper.evaluate("a", "2", false),
            DedupResult::Duplicate
        ));
        commit_event(&mut deduper, "c", "1");
        assert_eq!(deduper.entries.len(), 2);
        assert!(deduper.entries.contains("a"));
        assert!(!deduper.entries.contains("b"));
        assert!(deduper.entries.contains("c"));
    }

    #[test]
    fn invalidating_previous_events_preserves_resource_version_dedupe() {
        let mut deduper = Deduper::new(Duration::from_secs(60), NonZeroUsize::MAX);
        commit_event(&mut deduper, "uid", "1");
        deduper.invalidate_previous_events();

        assert!(matches!(
            deduper.evaluate("uid", "1", true),
            DedupResult::Duplicate
        ));
        assert!(matches!(
            deduper.evaluate("uid", "2", true),
            DedupResult::Updated { previous: None }
        ));

        commit_event(&mut deduper, "uid", "2");
        assert!(matches!(
            deduper.evaluate("uid", "3", true),
            DedupResult::Updated { previous: Some(_) }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn next_expiration_tracks_oldest_retained_entry() {
        let retention = Duration::from_secs(60);
        let mut deduper = Deduper::new(retention, NonZeroUsize::MAX);
        assert_eq!(deduper.next_expiration(), None);

        let first_at = Instant::now();
        commit_event(&mut deduper, "first", "1");
        assert_eq!(deduper.next_expiration(), Some(first_at + retention));

        tokio::time::advance(Duration::from_secs(10)).await;
        let second_at = Instant::now();
        commit_event(&mut deduper, "second", "1");
        assert_eq!(deduper.next_expiration(), Some(first_at + retention));

        tokio::time::advance(Duration::from_secs(50)).await;
        deduper.prune();
        assert_eq!(deduper.entries.len(), 1);
        assert_eq!(deduper.next_expiration(), Some(second_at + retention));

        tokio::time::advance(Duration::from_secs(10)).await;
        deduper.prune();
        assert!(deduper.entries.is_empty());
        assert_eq!(deduper.next_expiration(), None);

        // Unrepresentable retention deadline returns None instead of panicking.
        let mut unbounded = Deduper::new(Duration::from_secs(u64::MAX), NonZeroUsize::MAX);
        commit_event(&mut unbounded, "uid", "1");
        assert_eq!(unbounded.next_expiration(), None);
    }
}
