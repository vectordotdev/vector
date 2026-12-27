use std::{
    num::NonZeroUsize,
    time::{Duration, Instant},
};

use lru::LruCache;
use metrics::Counter;

const MAX_PUBLISHERS: usize = 256;
const MAX_LABELS_PER_PUBLISHER: usize = 10_000;
// Missing providers are common on forwarded logs. Avoid reopening one on
// every event while still recovering from a temporary metadata failure.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// Windows publishers can define the same opcode differently for different tasks.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Field {
    Task(u16),
    Opcode { task: u16, opcode: u8 },
    Keywords(u64),
}

/// Evict the handle and its formatted labels together. Failed opens retain
/// only a timestamp, never a null handle.
pub(super) struct PublisherCache<H> {
    providers: LruCache<String, Result<Publisher<H>, Instant>>,
    hits: Counter,
    misses: Counter,
}

impl<H> PublisherCache<H> {
    pub(super) fn new(hits: Counter, misses: Counter) -> Self {
        Self {
            providers: LruCache::new(NonZeroUsize::new(MAX_PUBLISHERS).unwrap()),
            hits,
            misses,
        }
    }

    pub(super) fn get_or_open(
        &mut self,
        provider: &str,
        open: impl Fn(&str) -> Option<H>,
    ) -> Option<&mut Publisher<H>> {
        let load = || {
            open(provider)
                .map(|handle| Publisher::new(handle, self.hits.clone(), self.misses.clone()))
                .ok_or_else(|| Instant::now() + RETRY_INTERVAL)
        };
        let entry = self.providers.get_or_insert_mut_ref(provider, load);
        if let Err(retry_at) = entry
            && Instant::now() >= *retry_at
        {
            *entry = load();
        }
        entry.as_mut().ok()
    }
}

pub(super) struct Publisher<H> {
    pub(super) handle: H,
    labels: LruCache<Field, Result<String, Instant>>,
    retry_open_at: Option<Instant>,
    hits: Counter,
    misses: Counter,
}

impl<H> Publisher<H> {
    fn new(handle: H, hits: Counter, misses: Counter) -> Self {
        // LruCache::new reserves the full capacity up front. Most publishers
        // only need a handful of labels, so set the limit on an empty cache.
        let mut labels = LruCache::unbounded();
        labels.resize(NonZeroUsize::new(MAX_LABELS_PER_PUBLISHER).unwrap());
        Self {
            handle,
            labels,
            retry_open_at: None,
            hits,
            misses,
        }
    }

    /// On a reused publisher handle, `EvtFormatMessage` can return the task or
    /// opcode of an earlier event (#27059). Give each such lookup a fresh
    /// handle, scoped to both calls (size and render) for that field.
    pub(super) fn resolve(
        &mut self,
        field: Field,
        open: impl FnOnce() -> Option<H>,
        format: impl FnOnce(&H) -> Option<String>,
    ) -> Option<String> {
        // The parser omits zero-valued fields and their display names.
        if matches!(
            field,
            Field::Task(0) | Field::Opcode { opcode: 0, .. } | Field::Keywords(0)
        ) {
            return None;
        }
        // A render failure is indistinguishable from a missing label. Retry
        // both after a delay, without reopening on every unlabelled event.
        if let Some(value) = self.labels.get(&field)
            && !matches!(value, Err(retry_at) if Instant::now() >= *retry_at)
        {
            self.hits.increment(1);
            return value.as_ref().ok().cloned();
        }

        self.misses.increment(1);
        let value = match field {
            Field::Keywords(_) => format(&self.handle),
            Field::Task(_) | Field::Opcode { .. } => {
                // Opening failed for the publisher, not an individual field.
                // Keep serving cached names and using the shared handle.
                if self
                    .retry_open_at
                    .is_some_and(|retry| Instant::now() < retry)
                {
                    return None;
                }
                let Some(handle) = open() else {
                    self.retry_open_at = Some(Instant::now() + RETRY_INTERVAL);
                    return None;
                };
                self.retry_open_at = None;
                format(&handle)
            }
        };
        self.labels.put(
            field,
            value.clone().ok_or_else(|| Instant::now() + RETRY_INTERVAL),
        );
        value
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, OnceCell};

    use super::*;

    #[test]
    fn publisher_state_cannot_leak_between_events() {
        let mut publisher =
            Publisher::new(OnceCell::from("stale"), Counter::noop(), Counter::noop());
        let mut opens = 0;
        // Mimic wevtapi returning the first name a handle rendered.
        let mut resolve = |field, expected| {
            publisher.resolve(
                field,
                || {
                    opens += 1;
                    Some(OnceCell::new())
                },
                |handle| Some(handle.get_or_init(|| expected).to_string()),
            )
        };

        for (task, name, action) in [
            (1, "Logon", "Open"),
            (2, "Process", "Start"),
            (1, "Logon", "Open"),
        ] {
            assert_eq!(resolve(Field::Task(task), name).as_deref(), Some(name));
            assert_eq!(
                resolve(Field::Opcode { task, opcode: 1 }, action).as_deref(),
                Some(action)
            );
        }
        assert_eq!(opens, 4);
    }

    #[test]
    fn keywords_share_handles_and_cache_missing_labels_per_provider() {
        let mut cache = PublisherCache::new(Counter::noop(), Counter::noop());
        let field = Field::Keywords(1);
        let first = cache.get_or_open("a", |_| Some(42)).unwrap().resolve(
            field,
            || unreachable!(),
            |handle| {
                assert_eq!(*handle, 42);
                None
            },
        );
        assert_eq!(first, None);
        let cached = cache.get_or_open("a", |_| unreachable!()).unwrap().resolve(
            field,
            || unreachable!(),
            |_| unreachable!(),
        );
        assert_eq!(cached, None);
        let other = cache.get_or_open("b", |_| Some(43)).unwrap().resolve(
            field,
            || unreachable!(),
            |_| Some("other".into()),
        );
        assert_eq!(other.as_deref(), Some("other"));
    }

    #[test]
    fn failed_render_is_retried_after_backoff() {
        let mut publisher = Publisher::new(0, Counter::noop(), Counter::noop());
        let field = Field::Task(1);
        assert_eq!(publisher.resolve(field, || Some(1), |_| None), None);
        assert_eq!(
            publisher.resolve(field, || unreachable!(), |_| unreachable!()),
            None
        );
        publisher.labels.put(field, Err(Instant::now()));
        let retry = publisher.resolve(field, || Some(2), |handle| Some(handle.to_string()));
        assert_eq!(retry.as_deref(), Some("2"));
    }

    #[test]
    fn failed_fresh_open_backs_off_across_fields_and_keeps_cached_labels() {
        let mut publisher = Publisher::new(0, Counter::noop(), Counter::noop());
        let field = Field::Task(1);
        let cached = Field::Task(2);
        publisher.resolve(cached, || Some(2), |_| Some("cached".to_string()));
        let missing = publisher.resolve(field, || None, |_| unreachable!());
        assert_eq!(missing, None);
        assert_eq!(
            publisher.resolve(
                Field::Opcode { task: 1, opcode: 1 },
                || unreachable!(),
                |_| unreachable!()
            ),
            None
        );
        assert_eq!(
            publisher
                .resolve(cached, || unreachable!(), |_| unreachable!())
                .as_deref(),
            Some("cached")
        );
        assert_eq!(
            publisher
                .resolve(
                    Field::Keywords(1),
                    || unreachable!(),
                    |h| Some(h.to_string())
                )
                .as_deref(),
            Some("0")
        );
        publisher.retry_open_at = Some(Instant::now());
        let retried = publisher.resolve(field, || Some(1), |handle| Some(handle.to_string()));
        assert!(publisher.retry_open_at.is_none());
        assert_eq!(retried.as_deref(), Some("1"));
    }

    #[test]
    fn missing_provider_is_retried_after_backoff() {
        let mut cache = PublisherCache::new(Counter::noop(), Counter::noop());
        assert!(cache.get_or_open("a", |_| None).is_none());
        assert!(cache.get_or_open("a", |_| unreachable!()).is_none());
        cache.providers.put("a".into(), Err(Instant::now()));
        assert_eq!(cache.get_or_open("a", |_| Some(42)).unwrap().handle, 42);
    }

    #[test]
    fn zero_fields_never_open_or_format() {
        let mut publisher = Publisher::new(0, Counter::noop(), Counter::noop());
        for field in [
            Field::Task(0),
            Field::Opcode { task: 1, opcode: 0 },
            Field::Keywords(0),
        ] {
            assert_eq!(
                publisher.resolve(field, || unreachable!(), |_| unreachable!()),
                None
            );
        }
        assert!(publisher.labels.is_empty());
    }

    #[test]
    fn handles_close_after_formatting_and_on_eviction() {
        struct Handle<'a>(&'a Cell<usize>);
        impl Drop for Handle<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let closed = Cell::new(0);
        let mut cache = PublisherCache::new(Counter::noop(), Counter::noop());
        let publisher = cache.get_or_open("a", |_| Some(Handle(&closed))).unwrap();
        assert_eq!(
            publisher.resolve(Field::Task(1), || Some(Handle(&closed)), |_| None),
            None
        );
        assert_eq!(closed.get(), 1);
        assert_eq!(
            publisher.resolve(Field::Task(1), || unreachable!(), |_| unreachable!()),
            None
        );
        for i in 0..MAX_PUBLISHERS {
            cache
                .get_or_open(&i.to_string(), |_| Some(Handle(&closed)))
                .unwrap();
        }
        assert_eq!(closed.get(), 2);
        assert!(!cache.providers.contains("a"));
        drop(cache);
        assert_eq!(closed.get(), MAX_PUBLISHERS + 2);
    }

    #[test]
    fn labels_are_bounded_and_recent_entries_survive_eviction() {
        let mut publisher = Publisher::new(0, Counter::noop(), Counter::noop());
        for i in 1..=MAX_LABELS_PER_PUBLISHER as u64 {
            publisher.resolve(Field::Keywords(i), || unreachable!(), |_| None);
        }
        publisher.resolve(Field::Keywords(1), || unreachable!(), |_| unreachable!());
        publisher.resolve(Field::Keywords(u64::MAX), || unreachable!(), |_| None);
        assert_eq!(publisher.labels.len(), MAX_LABELS_PER_PUBLISHER);
        assert!(publisher.labels.contains(&Field::Keywords(1)));
        assert!(!publisher.labels.contains(&Field::Keywords(2)));
    }
}
