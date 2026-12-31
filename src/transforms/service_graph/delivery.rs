//! Delivery tracking for messaging replays. The receipt is independent of
//! both inputs, so a cached producer cannot hold its own pair's receipt open.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
};

use futures::{FutureExt as _, future::Shared};
use lru::LruCache;
use tokio::sync::{Semaphore, oneshot};
use vector_lib::event::{
    BatchNotifier, BatchStatus, BatchStatusReceiver, EventFinalizer, EventFinalizers, EventStatus,
};
use vector_lib::finalization::BatchId;

#[derive(Clone)]
pub(super) struct Receipt(Shared<BatchStatusReceiver>);

// Identify a group of metrics by its shared delivery, never by the outcome.
// Only poll clones so keys keep their identity while stored.
impl PartialEq for Receipt {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for Receipt {}

impl Hash for Receipt {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.ptr_hash(state);
    }
}

pub(super) fn receipt() -> (Receipt, EventFinalizer) {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    (Receipt(receiver.shared()), EventFinalizer::new(batch))
}

pub(super) fn track(finalizers: &mut EventFinalizers) -> Receipt {
    let (receipt, observer) = receipt();
    finalizers.add(observer);
    receipt
}

/// Flattened OTLP gives each span a separate finalizer on the same batch.
/// A retry of just a producer follows its entire fan-out. If its consumer
/// also appears in this batch, the consumer already reports the pair result.
pub(super) struct ProducerBatches {
    entries: LruCache<(Receipt, BatchId), ProducerWait>,
    limit: usize,
}

enum ProducerWait {
    Paired,
    Waiting(oneshot::Sender<()>),
}

impl ProducerBatches {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            entries: LruCache::unbounded(),
            limit,
        }
    }

    fn insert(&mut self, key: (Receipt, BatchId), state: ProducerWait) {
        if let Some(ProducerWait::Waiting(cancel)) = self.entries.put(key, state) {
            // Only a confirmed pair cancels a wait. Eviction drops the
            // sender without a signal, preserving the producer's result.
            _ = cancel.send(());
        }
        if self.entries.len() > self.limit {
            self.entries.pop_lru();
        }
    }

    pub(super) fn paired(&mut self, producer: &Receipt, batch: &BatchId) {
        self.insert((producer.clone(), batch.clone()), ProducerWait::Paired);
    }

    pub(super) fn follow(
        &mut self,
        producer: &Receipt,
        batch: Option<BatchId>,
        replay: &mut Replay,
    ) {
        let Some(batch) = batch else {
            replay.wait_for(producer);
            return;
        };
        let key = (producer.clone(), batch);
        if self.entries.get(&key).is_some() {
            return;
        }
        let (cancel, signal) = oneshot::channel();
        self.insert(key, ProducerWait::Waiting(cancel));
        replay.0.insert(producer.clone(), Some(signal));
    }
}

/// Links and distinct consumers in a preserved event can all refer to
/// the same delivery. Retain one receipt for each distinct series flush.
#[derive(Default)]
pub(super) struct Replay(HashMap<Receipt, Option<oneshot::Receiver<()>>>);

impl Replay {
    pub(super) fn coalesce(&mut self, previous: &Receipt) -> bool {
        // A depleted Tokio task budget also returns Pending, even for
        // failed deliveries that are ready to retry. Exempt just this poll.
        if let Some(status) = tokio::task::unconstrained(previous.0.clone()).now_or_never() {
            // A failed attempt must produce a new set of metrics.
            return status == BatchStatus::Delivered;
        }
        self.wait_for(previous);
        true
    }

    pub(super) fn wait_for(&mut self, previous: &Receipt) {
        self.0.insert(previous.clone(), None);
    }

    pub(super) fn remove(&mut self, receipt: &Receipt) {
        self.0.remove(receipt);
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    // Never block input on delivery: the original edge may be waiting for
    // the next flush. Keep just one copy of the source finalizers per replay.
    pub(super) fn follow(&mut self, retry: &EventFinalizers, waiters: &Arc<Semaphore>) {
        if self.0.is_empty() {
            return;
        }
        let receipts = std::mem::take(self).0.into_iter();
        let permit = u32::try_from(retry.len().max(receipts.len()))
            .ok()
            .and_then(|n| Arc::clone(waiters).try_acquire_many_owned(n).ok());
        let Some(permit) = permit else {
            retry.update_status(EventStatus::Errored);
            return;
        };
        let retry = retry.clone();
        drop(vector_lib::spawn_in_current_span(async move {
            let _permit = permit;
            for (receipt, cancel) in receipts {
                let status = if let Some(cancel) = cancel {
                    tokio::select! {
                        biased;
                        Ok(()) = cancel => continue,
                        status = receipt.0 => status,
                    }
                } else {
                    receipt.0.await
                };
                retry.update_status(match status {
                    BatchStatus::Delivered => EventStatus::Delivered,
                    BatchStatus::Errored => EventStatus::Errored,
                    BatchStatus::Rejected => EventStatus::Rejected,
                });
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn evicting_a_batch_preserves_the_producers_delivery_result() {
        let mut batches = ProducerBatches::new(1);
        let (producer, observer) = receipt();
        let (retry, rx) = BatchNotifier::new_with_receiver();
        let finalizers = EventFinalizers::new(EventFinalizer::new(retry));
        let mut replay = Replay::default();
        batches.follow(&producer, finalizers.batch_id(), &mut replay);
        replay.follow(&finalizers, &Arc::new(Semaphore::new(1)));
        drop(finalizers);

        // A match for a different batch evicts the pending wait.
        let (other, _) = BatchNotifier::new_with_receiver();
        let other = EventFinalizers::new(EventFinalizer::new(other));
        batches.paired(&producer, &other.batch_id().unwrap());
        observer.update_status(EventStatus::Errored);
        drop(observer);
        assert_eq!(rx.await, BatchStatus::Errored);
    }
}
