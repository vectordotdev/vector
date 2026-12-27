//! Delivery tracking for messaging replays. The receipt is independent of
//! both inputs, so a cached producer cannot hold its own pair's receipt open.

use std::sync::Arc;

use futures::{FutureExt, future::Shared};
use tokio::sync::Semaphore;
use vector_lib::event::{
    BatchNotifier, BatchStatus, BatchStatusReceiver, EventFinalizer, EventFinalizers, EventStatus,
};

pub(super) type Receipt = Shared<BatchStatusReceiver>;

pub(super) fn receipt() -> (Receipt, EventFinalizer) {
    let (batch, receiver) = BatchNotifier::new_with_receiver();
    (receiver.shared(), EventFinalizer::new(batch))
}

pub(super) fn track(finalizers: &mut EventFinalizers) -> Receipt {
    let (receipt, observer) = receipt();
    finalizers.add(observer);
    receipt
}

/// Only coalesce a retry if the previous attempt succeeded or is still in
/// flight. A failed attempt must produce a new set of metrics.
pub(super) fn coalesce(
    previous: Option<&Receipt>,
    retry: &EventFinalizers,
    waiters: &Arc<Semaphore>,
) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    if let Some(status) = previous.clone().now_or_never() {
        return status == BatchStatus::Delivered;
    }
    if !retry.is_empty() {
        follow(previous.clone(), retry, waiters);
    }
    true
}

// Never block input on delivery: the original edge may be waiting for the
// next flush. Bound the number of duplicate finalizers waiting on a sink.
pub(super) fn follow(previous: Receipt, retry: &EventFinalizers, waiters: &Arc<Semaphore>) {
    let permit = u32::try_from(retry.len())
        .ok()
        .and_then(|n| Arc::clone(waiters).try_acquire_many_owned(n).ok());
    let Some(permit) = permit else {
        retry.update_status(EventStatus::Errored);
        return;
    };
    let retry = retry.clone();
    drop(vector_lib::spawn_in_current_span(async move {
        let _permit = permit;
        retry.update_status(match previous.await {
            BatchStatus::Delivered => EventStatus::Delivered,
            BatchStatus::Errored => EventStatus::Errored,
            BatchStatus::Rejected => EventStatus::Rejected,
        });
    }));
}
