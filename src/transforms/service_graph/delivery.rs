//! Delivery tracking for messaging replays. The receipt is independent of
//! both inputs, so a cached producer cannot hold its own pair's receipt open.

use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    sync::Arc,
};

use futures::{FutureExt, future::Shared};
use tokio::sync::Semaphore;
use vector_lib::event::{
    BatchNotifier, BatchStatus, BatchStatusReceiver, EventFinalizer, EventFinalizers, EventStatus,
};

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

/// Links and distinct consumers in a preserved event can all refer to
/// the same delivery. Retain one receipt for each distinct series flush.
#[derive(Default)]
pub(super) struct Replay(HashSet<Receipt>);

impl Replay {
    pub(super) fn coalesce(&mut self, previous: &Receipt) -> bool {
        if let Some(status) = previous.0.clone().now_or_never() {
            // A failed attempt must produce a new set of metrics.
            return status == BatchStatus::Delivered;
        }
        self.wait_for(previous);
        true
    }

    pub(super) fn wait_for(&mut self, previous: &Receipt) {
        self.0.insert(previous.clone());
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
            for receipt in receipts {
                retry.update_status(match receipt.0.await {
                    BatchStatus::Delivered => EventStatus::Delivered,
                    BatchStatus::Errored => EventStatus::Errored,
                    BatchStatus::Rejected => EventStatus::Rejected,
                });
            }
        }));
    }
}
