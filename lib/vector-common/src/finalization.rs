#![deny(missing_docs)]
//! This module contains the event metadata required to track an event
//! as it flows through transforms, being duplicated and merged, and
//! then report its status when the last copy is delivered or dropped.

use std::{
    cmp,
    future::Future,
    mem,
    pin::Pin,
    sync::{Arc, Weak},
    task::Poll,
};

use crossbeam_utils::atomic::AtomicCell;
use futures::future::FutureExt;
use tokio::sync::oneshot;

#[cfg(feature = "byte_size_of")]
use crate::byte_size_of::ByteSizeOf;

/// Process-local identity of a batch. Keeping this key does not delay
/// acknowledgement, and the allocation cannot be reused while the key exists.
#[derive(Clone, Debug)]
pub struct BatchId(Weak<OwnedBatchNotifier>);

impl PartialEq for BatchId {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for BatchId {}

impl std::hash::Hash for BatchId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.as_ptr().hash(state);
    }
}

/// A collection of event finalizers.
#[derive(Clone, Debug, Default)]
pub struct EventFinalizers(Vec<Arc<EventFinalizer>>);

impl Eq for EventFinalizers {}

impl PartialEq for EventFinalizers {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && (self.0.iter())
                .zip(other.0.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

impl PartialOrd for EventFinalizers {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        // There is no partial order defined structurally on
        // `EventFinalizer`. Partial equality is defined on the equality of
        // `Arc`s. Therefore, partial ordering of `EventFinalizers` is defined
        // only on the length of the finalizers.
        self.0.len().partial_cmp(&other.0.len())
    }
}

#[cfg(feature = "byte_size_of")]
impl ByteSizeOf for EventFinalizers {
    fn allocated_bytes(&self) -> usize {
        // Don't count the allocated data here, it's not really event
        // data we're interested in tracking but rather an artifact of
        // tracking and merging events.
        0
    }
}

impl EventFinalizers {
    /// Default empty finalizer set for use in `const` contexts.
    pub const DEFAULT: Self = Self(Vec::new());

    /// Creates a new `EventFinalizers` based on the given event finalizer.
    #[must_use]
    pub fn new(finalizer: EventFinalizer) -> Self {
        Self(vec![Arc::new(finalizer)])
    }

    /// Returns `true` if the collection contains no event finalizers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of event finalizers in the collection.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Identifies the common source batch, if all finalizers share one.
    /// Distinct events in a batch have distinct finalizers.
    #[must_use]
    pub fn batch_id(&self) -> Option<BatchId> {
        let (first, rest) = self.0.split_first()?;
        let batch = &first.batch.0;
        rest.iter()
            .all(|f| Arc::ptr_eq(&f.batch.0, batch))
            .then(|| BatchId(Arc::downgrade(batch)))
    }

    /// Adds a new event finalizer to the collection.
    pub fn add(&mut self, finalizer: EventFinalizer) {
        self.0.push(Arc::new(finalizer));
    }

    /// Merges the event finalizers from `other` into the collection.
    pub fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Updates the status of all event finalizers in the collection.
    pub fn update_status(&self, status: EventStatus) {
        for finalizer in &self.0 {
            finalizer.update_status(status);
        }
    }

    /// Consumes all event finalizers and updates their underlying batches immediately.
    pub fn update_sources(&mut self) {
        let finalizers = mem::take(&mut self.0);
        for finalizer in &finalizers {
            finalizer.update_batch();
        }
    }
}

impl Finalizable for EventFinalizers {
    fn take_finalizers(&mut self) -> EventFinalizers {
        mem::take(self)
    }
}

impl MergeFinalizable for EventFinalizers {
    fn merge_finalizers(&mut self, finalizers: EventFinalizers) {
        self.merge(finalizers);
    }
}

impl std::iter::FromIterator<EventFinalizers> for EventFinalizers {
    fn from_iter<T: IntoIterator<Item = EventFinalizers>>(iter: T) -> Self {
        Self(iter.into_iter().flat_map(|f| f.0.into_iter()).collect())
    }
}

/// Ordered groups of event finalizers.
///
/// This is used when a bufferable record contains multiple independently-finalized events and the
/// finalizers must be removed before the record is consumed. The group order matches the event
/// order, allowing finalizers to be reattached to their original event if the record is recovered
/// for retry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EventFinalizerGroups(Vec<EventFinalizers>);

impl EventFinalizerGroups {
    /// Creates grouped finalizers from a single flat finalizer collection.
    #[must_use]
    pub fn from_flat(finalizers: EventFinalizers) -> Self {
        Self(vec![finalizers])
    }

    /// Creates grouped finalizers from ordered per-event finalizer collections.
    #[must_use]
    pub fn from_groups(groups: Vec<EventFinalizers>) -> Self {
        Self(groups)
    }

    /// Returns the number of finalizer groups.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if there are no finalizer groups.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Consumes this value and returns the ordered finalizer groups.
    #[must_use]
    pub fn into_groups(self) -> Vec<EventFinalizers> {
        self.0
    }

    /// Consumes this value and flattens all groups into one finalizer collection.
    #[must_use]
    pub fn flatten(self) -> EventFinalizers {
        self.0.into_iter().collect()
    }

    /// Updates the status of all finalizers in all groups.
    pub fn update_status(&self, status: EventStatus) {
        for group in &self.0 {
            group.update_status(status);
        }
    }
}

impl FromIterator<EventFinalizers> for EventFinalizerGroups {
    fn from_iter<T: IntoIterator<Item = EventFinalizers>>(iter: T) -> Self {
        EventFinalizerGroups(Vec::from_iter(iter))
    }
}

/// An event finalizer is the shared data required to handle tracking the status of an event, and updating the status of
/// a batch with that when the event is dropped.
#[derive(Debug)]
pub struct EventFinalizer {
    status: AtomicCell<EventStatus>,
    batch: BatchNotifier,
}

#[cfg(feature = "byte_size_of")]
impl ByteSizeOf for EventFinalizer {
    fn allocated_bytes(&self) -> usize {
        // Don't count the batch notifier, as it's shared across
        // events in a batch.
        0
    }
}

impl EventFinalizer {
    /// Creates a new `EventFinalizer` attached to the given `batch`.
    #[must_use]
    pub fn new(batch: BatchNotifier) -> Self {
        let status = AtomicCell::new(EventStatus::Dropped);
        Self { status, batch }
    }

    /// Updates the status of the event finalizer to `status`.
    pub fn update_status(&self, status: EventStatus) {
        self.status
            .fetch_update(|old_status| Some(old_status.update(status)))
            .unwrap_or_else(|_| unreachable!());
    }

    /// Updates the underlying batch status with the status of the event finalizer.
    ///
    /// In doing so, the event finalizer is marked as "recorded", which prevents any further updates to it.
    pub fn update_batch(&self) {
        let status = self
            .status
            .fetch_update(|_| Some(EventStatus::Recorded))
            .unwrap_or_else(|_| unreachable!());
        self.batch.update_status(status);
    }
}

impl Drop for EventFinalizer {
    fn drop(&mut self) {
        self.update_batch();
    }
}

/// A convenience newtype wrapper for the one-shot receiver for an
/// individual batch status.
#[pin_project::pin_project]
pub struct BatchStatusReceiver(oneshot::Receiver<BatchStatus>);

impl Future for BatchStatusReceiver {
    type Output = BatchStatus;
    fn poll(mut self: Pin<&mut Self>, ctx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match self.0.poll_unpin(ctx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(status)) => Poll::Ready(status),
            Poll::Ready(Err(error)) => {
                error!(%error, "Batch status receiver dropped before sending.");
                Poll::Ready(BatchStatus::Errored)
            }
        }
    }
}

impl BatchStatusReceiver {
    /// Wrapper for the underlying `try_recv` function.
    ///
    /// # Errors
    ///
    /// - `TryRecvError::Empty` if no value has been sent yet.
    /// - `TryRecvError::Closed` if the sender has dropped without sending a value.
    pub fn try_recv(&mut self) -> Result<BatchStatus, oneshot::error::TryRecvError> {
        self.0.try_recv()
    }
}

/// A batch notifier contains the status of the current batch along with
/// a one-shot notifier to send that status back to the source. It is
/// shared among all events of a batch.
#[derive(Clone, Debug)]
pub struct BatchNotifier(Arc<OwnedBatchNotifier>);

impl BatchNotifier {
    /// Creates a new `BatchNotifier` along with the receiver used to await its finalization status.
    #[must_use]
    pub fn new_with_receiver() -> (Self, BatchStatusReceiver) {
        let (sender, receiver) = oneshot::channel();
        let notifier = OwnedBatchNotifier {
            status: AtomicCell::new(BatchStatus::Delivered),
            notifier: Some(sender),
        };
        (Self(Arc::new(notifier)), BatchStatusReceiver(receiver))
    }

    /// Optionally creates a new `BatchNotifier` along with the receiver used to await its finalization status.
    #[must_use]
    pub fn maybe_new_with_receiver(enabled: bool) -> (Option<Self>, Option<BatchStatusReceiver>) {
        if enabled {
            let (batch, receiver) = Self::new_with_receiver();
            (Some(batch), Some(receiver))
        } else {
            (None, None)
        }
    }

    /// Creates a new `BatchNotifier` and attaches it to a group of events.
    ///
    /// The receiver used to await the finalization status of the batch is returned.
    pub fn apply_to<T: AddBatchNotifier>(items: &mut [T]) -> BatchStatusReceiver {
        let (batch, receiver) = Self::new_with_receiver();
        for item in items {
            item.add_batch_notifier(batch.clone());
        }
        receiver
    }

    /// Optionally creates a new `BatchNotifier` and attaches it to a group of events.
    ///
    /// If `enabled`, the receiver used to await the finalization status of the batch is
    /// returned. Otherwise, `None` is returned.
    pub fn maybe_apply_to<T: AddBatchNotifier>(
        enabled: bool,
        items: &mut [T],
    ) -> Option<BatchStatusReceiver> {
        enabled.then(|| Self::apply_to(items))
    }

    /// Updates the status of the notifier.
    fn update_status(&self, status: EventStatus) {
        // The status starts as Delivered and can only change if the new
        // status is different than that.
        if status != EventStatus::Delivered && status != EventStatus::Dropped {
            self.0
                .status
                .fetch_update(|old_status| Some(old_status.update(status)))
                .unwrap_or_else(|_| unreachable!());
        }
    }
}

/// The non-shared data underlying the shared `BatchNotifier`
#[derive(Debug)]
pub struct OwnedBatchNotifier {
    status: AtomicCell<BatchStatus>,
    notifier: Option<oneshot::Sender<BatchStatus>>,
}

impl OwnedBatchNotifier {
    /// Sends the status of the notifier back to the source.
    fn send_status(&mut self) {
        if let Some(notifier) = self.notifier.take() {
            let status = self.status.load();
            // Ignore the error case, as it will happen during normal
            // source shutdown and we can't detect that here.
            _ = notifier.send(status);
        }
    }
}

impl Drop for OwnedBatchNotifier {
    fn drop(&mut self) {
        self.send_status();
    }
}

/// The status of an individual batch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
#[derive(Default)]
pub enum BatchStatus {
    /// All events in the batch were accepted.
    ///
    /// This is the default.
    #[default]
    Delivered,
    /// At least one event in the batch had a transient error in delivery.
    Errored,
    /// At least one event in the batch had a permanent failure or rejection.
    Rejected,
}

impl BatchStatus {
    /// Updates the delivery status based on another batch's delivery status, returning the result.
    ///
    /// As not every status has the same priority, some updates may end up being a no-op either due to not being any
    /// different or due to being lower priority than the current status.
    fn update(self, status: EventStatus) -> Self {
        match (self, status) {
            // `Dropped` and `Delivered` do not change the status.
            (_, EventStatus::Dropped | EventStatus::Delivered) => self,
            // `Rejected` overrides `Errored` and `Delivered`
            (Self::Rejected, _) | (_, EventStatus::Rejected) => Self::Rejected,
            // `Errored` overrides `Delivered`
            (Self::Errored, _) | (_, EventStatus::Errored) => Self::Errored,
            // No change for `Delivered`
            _ => self,
        }
    }
}

/// The status of an individual event.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
#[derive(Default)]
pub enum EventStatus {
    /// All copies of this event were dropped without being finalized.
    ///
    /// This is the default.
    #[default]
    Dropped,
    /// All copies of this event were delivered successfully.
    Delivered,
    /// At least one copy of this event encountered a retriable error.
    Errored,
    /// At least one copy of this event encountered a permanent failure or rejection.
    Rejected,
    /// This status has been recorded and should not be updated.
    Recorded,
}

impl EventStatus {
    /// Updates the status based on another event's status, returning the result.
    ///
    /// As not every status has the same priority, some updates may end up being a no-op either due to not being any
    /// different or due to being lower priority than the current status.
    ///
    /// # Panics
    ///
    /// Passing a new status of `Dropped` is a programming error and will panic in debug/test builds.
    #[must_use]
    pub fn update(self, status: Self) -> Self {
        match (self, status) {
            // `Recorded` always overwrites existing status and is never updated
            (_, Self::Recorded) | (Self::Recorded, _) => Self::Recorded,
            // `Dropped` always updates to the new status.
            (Self::Dropped, _) => status,
            // Updates *to* `Dropped` are nonsense.
            (_, Self::Dropped) => {
                debug_assert!(false, "Updating EventStatus to Dropped is nonsense");
                self
            }
            // `Rejected` overrides `Errored` or `Delivered`.
            (Self::Rejected, _) | (_, Self::Rejected) => Self::Rejected,
            // `Errored` overrides `Delivered`.
            (Self::Errored, _) | (_, Self::Errored) => Self::Errored,
            // No change for `Delivered`.
            (Self::Delivered, Self::Delivered) => Self::Delivered,
        }
    }
}

/// An object to which we can add a batch notifier.
pub trait AddBatchNotifier {
    /// Adds a single shared batch notifier to this type.
    fn add_batch_notifier(&mut self, notifier: BatchNotifier);
}

/// An object that can be finalized.
pub trait Finalizable {
    /// Consumes the finalizers of this object.
    ///
    /// Typically used for coalescing the finalizers of multiple items, such as when batching finalizable objects where
    /// all finalizations will be processed when the batch itself is processed.
    fn take_finalizers(&mut self) -> EventFinalizers;

    /// Consumes this object's finalizers while preserving independent finalizer groups.
    ///
    /// The default implementation treats this object as a single finalization group. Container
    /// types that can later split into independently-finalized events should override this method
    /// and return one group per event.
    fn take_finalizer_groups(&mut self) -> EventFinalizerGroups {
        EventFinalizerGroups::from_flat(self.take_finalizers())
    }
}

/// A scalar [`Finalizable`] object whose finalizers can be reattached after being taken.
pub trait MergeFinalizable: Finalizable {
    /// Merges the given finalizers back into this object.
    fn merge_finalizers(&mut self, finalizers: EventFinalizers);
}

/// A [`Finalizable`] buffer record whose grouped finalizers can be reattached after being taken.
///
/// Used to reattach finalizers to a record that is being returned for retry, such as when a
/// `disk_v2` write is rejected because the buffer is full. Scalar records receive this behavior
/// automatically through [`MergeFinalizable`]. Containers that can later split into independently
/// finalized events must implement this trait directly to preserve each finalizer group's owner.
pub trait GroupedFinalizable: Finalizable {
    /// Merges grouped finalizers back into this object.
    fn merge_finalizer_groups(&mut self, finalizers: EventFinalizerGroups);
}

impl<T: MergeFinalizable> GroupedFinalizable for T {
    fn merge_finalizer_groups(&mut self, finalizers: EventFinalizerGroups) {
        self.merge_finalizers(finalizers.flatten());
    }
}

impl<T: Finalizable> Finalizable for Option<T> {
    fn take_finalizers(&mut self) -> EventFinalizers {
        match self {
            Some(item) => item.take_finalizers(),
            None => EventFinalizers::default(),
        }
    }

    fn take_finalizer_groups(&mut self) -> EventFinalizerGroups {
        match self {
            Some(item) => item.take_finalizer_groups(),
            None => EventFinalizerGroups::default(),
        }
    }
}

impl<T: Finalizable> Finalizable for Vec<T> {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.iter_mut()
            .fold(EventFinalizers::default(), |mut acc, x| {
                acc.merge(x.take_finalizers());
                acc
            })
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot::error::TryRecvError::Empty;

    use super::*;

    #[test]
    fn batch_id_distinguishes_batches_without_holding_them_open() {
        let (first, mut rx) = BatchNotifier::new_with_receiver();
        let (second, _) = BatchNotifier::new_with_receiver();
        let mut events = EventFinalizers::default();
        assert_eq!(events.batch_id(), None);
        events.add(EventFinalizer::new(first.clone()));
        let id = events.batch_id().unwrap();
        events.add(EventFinalizer::new(first));
        assert_eq!(events.batch_id().as_ref(), Some(&id));
        events.add(EventFinalizer::new(second.clone()));
        assert_eq!(events.batch_id(), None);
        drop(events);
        assert_eq!(rx.try_recv(), Ok(BatchStatus::Delivered));
        let other = EventFinalizers::new(EventFinalizer::new(second));
        assert_ne!(other.batch_id(), Some(id));
    }

    #[test]
    fn defaults() {
        let finalizer = EventFinalizers::default();
        assert_eq!(finalizer.len(), 0);
    }

    #[test]
    fn sends_notification() {
        let (fin, mut receiver) = make_finalizer();
        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(fin);
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[test]
    fn early_update() {
        let (mut fin, mut receiver) = make_finalizer();
        fin.update_status(EventStatus::Rejected);
        assert_eq!(receiver.try_recv(), Err(Empty));
        fin.update_sources();
        assert_eq!(fin.len(), 0);
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Rejected));
    }

    #[test]
    fn clone_events() {
        let (fin1, mut receiver) = make_finalizer();
        let fin2 = fin1.clone();
        assert_eq!(fin1.len(), 1);
        assert_eq!(fin2.len(), 1);
        assert_eq!(fin1, fin2);

        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(fin1);
        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(fin2);
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[test]
    fn merge_events() {
        let mut fin0 = EventFinalizers::default();
        let (fin1, mut receiver1) = make_finalizer();
        let (fin2, mut receiver2) = make_finalizer();

        assert_eq!(fin0.len(), 0);
        fin0.merge(fin1);
        assert_eq!(fin0.len(), 1);
        fin0.merge(fin2);
        assert_eq!(fin0.len(), 2);

        assert_eq!(receiver1.try_recv(), Err(Empty));
        assert_eq!(receiver2.try_recv(), Err(Empty));
        drop(fin0);
        assert_eq!(receiver1.try_recv(), Ok(BatchStatus::Delivered));
        assert_eq!(receiver2.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[test]
    fn scalar_grouped_merge_flattens_groups() {
        let (fin1, mut receiver1) = make_finalizer();
        let (fin2, mut receiver2) = make_finalizer();
        let mut merged = EventFinalizers::default();

        merged.merge_finalizer_groups(EventFinalizerGroups::from_groups(vec![fin1, fin2]));
        assert_eq!(merged.len(), 2);
        assert_eq!(receiver1.try_recv(), Err(Empty));
        assert_eq!(receiver2.try_recv(), Err(Empty));

        drop(merged);
        assert_eq!(receiver1.try_recv(), Ok(BatchStatus::Delivered));
        assert_eq!(receiver2.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[ignore = "The current implementation does not deduplicate finalizers"]
    #[test]
    fn clone_and_merge_events() {
        let (mut fin1, mut receiver) = make_finalizer();
        let fin2 = fin1.clone();
        fin1.merge(fin2);
        assert_eq!(fin1.len(), 1);

        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(fin1);
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    }

    #[test]
    fn multi_event_batch() {
        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let event1 = EventFinalizers::new(EventFinalizer::new(batch.clone()));
        let mut event2 = EventFinalizers::new(EventFinalizer::new(batch.clone()));
        let event3 = EventFinalizers::new(EventFinalizer::new(batch.clone()));
        // Also clone one…
        let event4 = event1.clone();
        drop(batch);
        assert_eq!(event1.len(), 1);
        assert_eq!(event2.len(), 1);
        assert_eq!(event3.len(), 1);
        assert_eq!(event4.len(), 1);
        assert_ne!(event1, event2);
        assert_ne!(event1, event3);
        assert_eq!(event1, event4);
        assert_ne!(event2, event3);
        assert_ne!(event2, event4);
        assert_ne!(event3, event4);
        // …and merge another
        event2.merge(event3);
        assert_eq!(event2.len(), 2);

        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(event1);
        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(event2);
        assert_eq!(receiver.try_recv(), Err(Empty));
        drop(event4);
        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
    }

    fn make_finalizer() -> (EventFinalizers, BatchStatusReceiver) {
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let finalizer = EventFinalizers::new(EventFinalizer::new(batch));
        assert_eq!(finalizer.len(), 1);
        (finalizer, receiver)
    }

    #[test]
    fn event_status_updates() {
        use EventStatus::{Delivered, Dropped, Errored, Recorded, Rejected};

        assert_eq!(Dropped.update(Dropped), Dropped);
        assert_eq!(Dropped.update(Delivered), Delivered);
        assert_eq!(Dropped.update(Errored), Errored);
        assert_eq!(Dropped.update(Rejected), Rejected);
        assert_eq!(Dropped.update(Recorded), Recorded);

        //assert_eq!(Delivered.update(Dropped), Delivered);
        assert_eq!(Delivered.update(Delivered), Delivered);
        assert_eq!(Delivered.update(Errored), Errored);
        assert_eq!(Delivered.update(Rejected), Rejected);
        assert_eq!(Delivered.update(Recorded), Recorded);

        //assert_eq!(Errored.update(Dropped), Errored);
        assert_eq!(Errored.update(Delivered), Errored);
        assert_eq!(Errored.update(Errored), Errored);
        assert_eq!(Errored.update(Rejected), Rejected);
        assert_eq!(Errored.update(Recorded), Recorded);

        //assert_eq!(Rejected.update(Dropped), Rejected);
        assert_eq!(Rejected.update(Delivered), Rejected);
        assert_eq!(Rejected.update(Errored), Rejected);
        assert_eq!(Rejected.update(Rejected), Rejected);
        assert_eq!(Rejected.update(Recorded), Recorded);

        //assert_eq!(Recorded.update(Dropped), Recorded);
        assert_eq!(Recorded.update(Delivered), Recorded);
        assert_eq!(Recorded.update(Errored), Recorded);
        assert_eq!(Recorded.update(Rejected), Recorded);
        assert_eq!(Recorded.update(Recorded), Recorded);
    }

    #[test]
    fn batch_status_update() {
        use BatchStatus::{Delivered, Errored, Rejected};

        assert_eq!(Delivered.update(EventStatus::Dropped), Delivered);
        assert_eq!(Delivered.update(EventStatus::Delivered), Delivered);
        assert_eq!(Delivered.update(EventStatus::Errored), Errored);
        assert_eq!(Delivered.update(EventStatus::Rejected), Rejected);
        assert_eq!(Delivered.update(EventStatus::Recorded), Delivered);

        assert_eq!(Errored.update(EventStatus::Dropped), Errored);
        assert_eq!(Errored.update(EventStatus::Delivered), Errored);
        assert_eq!(Errored.update(EventStatus::Errored), Errored);
        assert_eq!(Errored.update(EventStatus::Rejected), Rejected);
        assert_eq!(Errored.update(EventStatus::Recorded), Errored);

        assert_eq!(Rejected.update(EventStatus::Dropped), Rejected);
        assert_eq!(Rejected.update(EventStatus::Delivered), Rejected);
        assert_eq!(Rejected.update(EventStatus::Errored), Rejected);
        assert_eq!(Rejected.update(EventStatus::Rejected), Rejected);
        assert_eq!(Rejected.update(EventStatus::Recorded), Rejected);
    }
}
