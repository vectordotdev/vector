use std::{collections::HashMap, num::NonZeroUsize};

use lru::LruCache;
use metrics::{Counter, counter};

/// Windows publishers can define the same opcode differently for different tasks.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Field {
    Task(u16),
    Opcode { task: u16, opcode: u8 },
    Keywords(u64),
}

pub(super) struct FormatCache {
    providers: HashMap<String, LruCache<Field, Option<String>>>,
    hits: Counter,
    misses: Counter,
}

impl FormatCache {
    pub(super) fn new() -> Self {
        Self {
            providers: HashMap::new(),
            hits: counter!("windows_event_log_cache_hits_total"),
            misses: counter!("windows_event_log_cache_misses_total"),
        }
    }

    /// On a reused publisher handle, `EvtFormatMessage` can return the task or
    /// opcode of an earlier event (#27059). Give each such lookup a fresh
    /// handle, scoped to both calls (size and render) for that field.
    pub(super) fn resolve<H>(
        &mut self,
        provider: &str,
        field: Field,
        shared: &H,
        open: impl FnOnce() -> Option<H>,
        format: impl FnOnce(&H) -> Option<String>,
    ) -> Option<String> {
        if let Some(value) = self
            .providers
            .get_mut(provider)
            .and_then(|cache| cache.get(&field))
        {
            self.hits.increment(1);
            return value.clone();
        }

        self.misses.increment(1);
        let value = match field {
            Field::Keywords(_) => format(shared),
            // A transient failure opening the publisher should be retried.
            Field::Task(_) | Field::Opcode { .. } => format(&open()?),
        };
        self.providers
            .entry(provider.to_owned())
            .or_insert_with(|| LruCache::new(NonZeroUsize::new(10_000).unwrap()))
            .put(field, value.clone());
        value
    }
}

#[cfg(test)]
mod tests {
    use std::cell::OnceCell;

    use super::*;

    #[test]
    fn publisher_state_cannot_leak_between_events() {
        let mut cache = FormatCache::new();
        let shared = OnceCell::from("stale");
        let mut opens = 0;
        // Mimic wevtapi returning the first name a handle rendered.
        let mut resolve = |field, expected| {
            cache.resolve(
                "provider",
                field,
                &shared,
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
        let mut cache = FormatCache::new();
        let field = Field::Keywords(1);
        let first = cache.resolve(
            "a",
            field,
            &42,
            || unreachable!(),
            |handle| {
                assert_eq!(*handle, 42);
                None
            },
        );
        assert_eq!(first, None);
        let cached = cache.resolve("a", field, &42, || unreachable!(), |_| unreachable!());
        assert_eq!(cached, None);
        let other = cache.resolve("b", field, &42, || unreachable!(), |_| Some("other".into()));
        assert_eq!(other.as_deref(), Some("other"));
    }

    #[test]
    fn failed_open_does_not_poison_cache() {
        let mut cache = FormatCache::new();
        let field = Field::Task(1);
        let missing = cache.resolve("a", field, &0, || None, |_| unreachable!());
        assert_eq!(missing, None);
        let retried = cache.resolve(
            "a",
            field,
            &0,
            || Some(1),
            |handle| Some(handle.to_string()),
        );
        assert_eq!(retried.as_deref(), Some("1"));
    }
}
