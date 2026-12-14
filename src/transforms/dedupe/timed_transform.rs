use std::{future::ready, num::NonZeroUsize, pin::Pin, time::Instant};
use vector_lib::internal_event::emit;

use futures::{Stream, StreamExt};
use lru::LruCache;

use super::{
    common::{FieldMatchConfig, TimedCacheConfig},
    transform::{CacheEntry, FieldIds, build_cache_entry},
};
use crate::{event::Event, internal_events::DedupeEventsDropped, transforms::TaskTransform};

#[derive(Clone)]
pub struct TimedDedupe {
    fields: FieldMatchConfig,
    field_ids: FieldIds,
    cache: LruCache<CacheEntry, Instant>,
    time_config: TimedCacheConfig,
}

impl TimedDedupe {
    #[must_use]
    pub fn new(
        num_entries: NonZeroUsize,
        fields: FieldMatchConfig,
        time_config: TimedCacheConfig,
    ) -> Self {
        Self {
            fields,
            field_ids: FieldIds::default(),
            cache: LruCache::new(num_entries),
            time_config,
        }
    }

    pub fn transform_one(&mut self, event: Event) -> Option<Event> {
        let cache_entry = build_cache_entry(&event, &self.fields, &mut self.field_ids);
        let now = Instant::now();
        let drop_event = if let Some(&time) = self.cache.get(&cache_entry) {
            let drop = now.duration_since(time) < self.time_config.max_age_ms;
            if self.time_config.refresh_on_drop || !drop {
                self.cache.put(cache_entry, now);
            }
            drop
        } else {
            self.cache.put(cache_entry, now);
            false
        };
        if drop_event {
            emit(DedupeEventsDropped { count: 1 });
            None
        } else {
            Some(event)
        }
    }
}

impl TaskTransform<Event> for TimedDedupe {
    fn transform(
        self: Box<Self>,
        task: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>>
    where
        Self: 'static,
    {
        let mut inner = self;
        Box::pin(task.filter_map(move |v| ready(inner.transform_one(v))))
    }
}
