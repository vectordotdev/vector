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

/// Multiple links on one replay can refer to the same in-flight metrics.
#[derive(Default)]
pub(super) struct Replay(HashSet<Receipt>);

impl Replay {
    pub(super) fn coalesce(&mut self, previous: &Receipt) -> bool {
        if let Some(status) = previous.0.clone().now_or_never() {
            // A failed attempt must produce a new set of metrics.
            return status == BatchStatus::Delivered;
        }
        self.0.insert(previous.clone());
        true
    }

    pub(super) fn follow(self, retry: &EventFinalizers, waiters: &Arc<Semaphore>) {
        if !self.0.is_empty() {
            follow(self.0.into_iter(), retry, waiters);
        }
    }
}

// Never block input on delivery: the original edge may be waiting for the
// next flush. Bound both the receipts and the duplicate finalizers retained.
pub(super) fn follow(
    previous: impl ExactSizeIterator<Item = Receipt> + Send + 'static,
    retry: &EventFinalizers,
    waiters: &Arc<Semaphore>,
) {
    let permit = u32::try_from(retry.len().max(previous.len()))
        .ok()
        .and_then(|n| Arc::clone(waiters).try_acquire_many_owned(n).ok());
    let Some(permit) = permit else {
        retry.update_status(EventStatus::Errored);
        return;
    };
    let retry = retry.clone();
    drop(vector_lib::spawn_in_current_span(async move {
        let _permit = permit;
        for receipt in previous {
            retry.update_status(match receipt.0.await {
                BatchStatus::Delivered => EventStatus::Delivered,
                BatchStatus::Errored => EventStatus::Errored,
                BatchStatus::Rejected => EventStatus::Rejected,
            });
        }
    }));
}
