use std::{sync::Arc, time::Instant};

use tokio::sync::Mutex;
use tracing::Span;
use vector_common::{
    finalization::EventStatus,
    internal_event::{InternalEventHandle, Registered, register},
};

use super::limited_queue::{LimitedSender, SendError, TrySendError};
use crate::topology::overflow::OverflowSender;
use crate::{
    BufferInstrumentation, Bufferable, WhenFull,
    buffer_usage_data::BufferUsageHandle,
    internal_events::BufferSendDuration,
    variants::disk_v2::{self, DiskBufferUsageSnapshot, ProductionFilesystem, TryWriteOutcome},
};

/// Adapter for papering over various sender backends.
#[derive(Clone, Debug)]
pub enum SenderAdapter<T: Bufferable> {
    /// The in-memory channel buffer.
    InMemory(LimitedSender<T>),

    /// The disk v2 buffer.
    DiskV2(Arc<Mutex<disk_v2::BufferWriter<T, ProductionFilesystem>>>),
}

impl<T: Bufferable> From<LimitedSender<T>> for SenderAdapter<T> {
    fn from(v: LimitedSender<T>) -> Self {
        Self::InMemory(v)
    }
}

impl<T: Bufferable> From<disk_v2::BufferWriter<T, ProductionFilesystem>> for SenderAdapter<T> {
    fn from(v: disk_v2::BufferWriter<T, ProductionFilesystem>) -> Self {
        Self::DiskV2(Arc::new(Mutex::new(v)))
    }
}

impl<T> SenderAdapter<T>
where
    T: Bufferable,
{
    pub(crate) async fn send(&mut self, item: T) -> crate::Result<TryWriteOutcome<T>> {
        match self {
            Self::InMemory(tx) => tx
                .send(item)
                .await
                .map(|()| TryWriteOutcome::Written)
                .map_err(|SendError(mut item)| {
                    item.take_finalizers().update_status(EventStatus::Errored);
                    SendError(()).into()
                }),
            Self::DiskV2(writer) => {
                let mut writer = writer.lock().await;
                let Some(item) = filter_disk_item(&writer, item) else {
                    return Ok(TryWriteOutcome::Dropped);
                };
                writer
                    .write_record_outcome(item)
                    .await
                    .or_else(|e| disk_write_failed(&writer, e))
            }
        }
    }

    pub(crate) async fn try_send(&mut self, item: T) -> crate::Result<TryWriteOutcome<T>> {
        match self {
            Self::InMemory(tx) => match tx.try_send(item) {
                Ok(()) => Ok(TryWriteOutcome::Written),
                Err(TrySendError::InsufficientCapacity(item)) => Ok(TryWriteOutcome::Full(item)),
                // Match `disk_write_failed`: report a closed receiver as dropped rather than an
                // error so detached senders during reload do not abort the topology, while
                // marking finalizers errored so acking sources do not falsely confirm delivery.
                Err(TrySendError::Disconnected(mut item)) => {
                    item.take_finalizers().update_status(EventStatus::Errored);
                    warn!(
                        message = "In-memory buffer receiver closed while attempting to send. Dropping events.",
                        count = item.event_count(),
                    );
                    Ok(TryWriteOutcome::Dropped)
                }
            },
            Self::DiskV2(writer) => {
                let mut writer = writer.lock().await;

                let Some(item) = filter_disk_item(&writer, item) else {
                    return Ok(TryWriteOutcome::Dropped);
                };
                writer
                    .try_write_record(item)
                    .await
                    .or_else(|e| disk_write_failed(&writer, e))
            }
        }
    }

    pub(crate) async fn flush(&mut self) -> crate::Result<()> {
        match self {
            Self::InMemory(_) => Ok(()),
            Self::DiskV2(writer) => {
                let mut writer = writer.lock().await;
                writer.flush().await.map_err(|e| {
                    // Errors on the I/O path, which is all that flushing touches, are never recoverable.
                    error!("Disk buffer writer has encountered an unrecoverable error.");

                    e.into()
                })
            }
        }
    }

    #[must_use]
    pub fn capacity(&self) -> Option<usize> {
        match self {
            Self::InMemory(tx) => Some(tx.available_capacity()),
            Self::DiskV2(_) => None,
        }
    }

    pub(crate) fn usage_snapshot(&self) -> Option<DiskBufferUsageSnapshot> {
        match self {
            Self::InMemory(_) => Some(DiskBufferUsageSnapshot {
                event_count: 0,
                byte_size: 0,
            }),
            Self::DiskV2(writer) => writer.try_lock().ok().map(|writer| writer.usage_snapshot()),
        }
    }
}

/// Removes the sub-items of `item` that a disk stage cannot encode, and returns what is left.
///
/// The removed sub-items, or the whole item if none are left, are reported as dropped directly via
/// the ledger's usage handle, so they show up in the disk-v2 stage's `received` / `dropped`
/// metrics: `BufferSender` does not carry its own handle for backends that
/// `provides_instrumentation()`.
fn filter_disk_item<T: Bufferable>(
    writer: &disk_v2::BufferWriter<T, ProductionFilesystem>,
    item: T,
) -> Option<T> {
    let pre_count = item.event_count() as u64;
    let pre_size = item.size_of() as u64;
    let Some(item) = item.filter_unencodable() else {
        writer.track_dropped(pre_count, pre_size);
        return None;
    };
    let event_count = item.event_count() as u64;
    if event_count != pre_count {
        let byte_size = item.size_of() as u64;
        writer.track_dropped(pre_count - event_count, pre_size.saturating_sub(byte_size));
    }
    Some(item)
}

/// Handles a failed disk buffer write.
///
/// Record-level failures that can never succeed (a record too large to encode within the max
/// record size) are handled inside the writer and surfaced as a dropped outcome. A write that
/// waited for a reader that is now gone loses its unwritten events, which the error carries and
/// which are counted as dropped here. It is reported as a dropped outcome rather than an error.
/// The sender may be held by a component that is being removed, whose errors would still abort
/// the topology. Any other failure -- I/O errors, serialization failures, an inconsistent writer
/// state -- is genuinely unrecoverable.
fn disk_write_failed<T: Bufferable>(
    writer: &disk_v2::BufferWriter<T, ProductionFilesystem>,
    error: disk_v2::WriterError<T>,
) -> crate::Result<TryWriteOutcome<T>> {
    match error {
        disk_v2::WriterError::ReaderClosed {
            event_count,
            byte_size,
        } => {
            writer.track_dropped(event_count, byte_size);
            warn!(
                message =
                    "Disk buffer reader closed while a write was waiting for it. Dropping events.",
                count = event_count,
            );
            Ok(TryWriteOutcome::Dropped)
        }
        error => {
            error!("Disk buffer writer has encountered an unrecoverable error.");
            Err(error.into())
        }
    }
}

enum UsageAccounting {
    Accepted,
    Dropped { intentional: bool },
    NotAccepted,
}

impl UsageAccounting {
    fn record(self, instrumentation: &BufferUsageHandle, item_count: usize, item_size: usize) {
        match self {
            Self::Accepted => instrumentation
                .increment_received_event_count_and_byte_size(item_count as u64, item_size as u64),
            Self::Dropped { intentional } => {
                instrumentation.increment_received_event_count_and_byte_size(
                    item_count as u64,
                    item_size as u64,
                );
                instrumentation.increment_dropped_event_count_and_byte_size(
                    item_count as u64,
                    item_size as u64,
                    intentional,
                );
            }
            Self::NotAccepted => {}
        }
    }
}

/// A sender for one buffer. It only handles blocking or dropping when full.
#[derive(Clone, derive_more::Debug)]
pub(crate) struct StageSender<T: Bufferable> {
    base: SenderAdapter<T>,
    when_full: WhenFull,
    usage_instrumentation: Option<BufferUsageHandle>,
    drop_instrumentation: Option<BufferUsageHandle>,
    #[debug(skip)]
    send_duration: Option<Registered<BufferSendDuration>>,
}

impl<T: Bufferable> StageSender<T> {
    pub(crate) fn new(base: SenderAdapter<T>, when_full: WhenFull) -> Self {
        Self {
            base,
            when_full,
            usage_instrumentation: None,
            drop_instrumentation: None,
            send_duration: None,
        }
    }

    pub(crate) fn with_usage_instrumentation(&mut self, handle: BufferUsageHandle) {
        self.usage_instrumentation = Some(handle);
    }

    /// Tracks fullness drops for backends that account for their own accepted writes.
    pub(crate) fn with_drop_instrumentation(&mut self, handle: BufferUsageHandle) {
        self.drop_instrumentation = Some(handle);
    }

    pub(crate) fn with_send_duration_instrumentation(&mut self, stage: usize, span: &Span) {
        let _enter = span.enter();
        self.send_duration = Some(register(BufferSendDuration { stage }));
    }

    pub(crate) fn adapter(&self) -> &SenderAdapter<T> {
        &self.base
    }

    pub(crate) async fn send(
        &mut self,
        item: T,
        send_reference: Option<Instant>,
    ) -> crate::Result<()> {
        let mut sizing = self
            .usage_instrumentation
            .as_ref()
            .map(|_| (item.event_count(), item.size_of()));
        let accounting = match self.when_full {
            WhenFull::Block => match self.base.send(item).await? {
                TryWriteOutcome::Written => UsageAccounting::Accepted,
                TryWriteOutcome::Full(_) => unreachable!("blocking sends wait until space exists"),
                TryWriteOutcome::Dropped => UsageAccounting::NotAccepted,
            },
            WhenFull::DropNewest => match self.base.try_send(item).await? {
                TryWriteOutcome::Written => UsageAccounting::Accepted,
                TryWriteOutcome::Full(item) => {
                    // A disk write can accept part of a batch before running out of space.
                    if sizing.is_some() {
                        sizing = Some((item.event_count(), item.size_of()));
                    }
                    if let Some(handle) = &self.drop_instrumentation {
                        UsageAccounting::Dropped { intentional: true }.record(
                            handle,
                            item.event_count(),
                            item.size_of(),
                        );
                    }
                    UsageAccounting::Dropped { intentional: true }
                }
                TryWriteOutcome::Dropped => UsageAccounting::Dropped { intentional: false },
            },
        };
        self.record(accounting, sizing, send_reference);
        Ok(())
    }

    /// Tries to accept an item, returning it unchanged if the buffer is full.
    pub(crate) async fn try_send(
        &mut self,
        item: T,
        send_reference: Option<Instant>,
    ) -> crate::Result<Option<T>> {
        let sizing = self
            .usage_instrumentation
            .as_ref()
            .map(|_| (item.event_count(), item.size_of()));
        let accounting = match self.base.try_send(item).await? {
            TryWriteOutcome::Written => UsageAccounting::Accepted,
            TryWriteOutcome::Full(item) => {
                self.record(UsageAccounting::NotAccepted, sizing, send_reference);
                return Ok(Some(item));
            }
            TryWriteOutcome::Dropped => UsageAccounting::Dropped { intentional: false },
        };
        self.record(accounting, sizing, send_reference);
        Ok(None)
    }

    fn record(
        &self,
        accounting: UsageAccounting,
        sizing: Option<(usize, usize)>,
        send_reference: Option<Instant>,
    ) {
        if let Some(instrumentation) = &self.usage_instrumentation
            && let Some((count, size)) = sizing
        {
            accounting.record(instrumentation, count, size);
        }
        if let Some(duration) = &self.send_duration
            && let Some(reference) = send_reference
        {
            duration.emit(reference.elapsed());
        }
    }

    pub(crate) async fn flush(&mut self) -> crate::Result<()> {
        self.base.flush().await
    }
}

#[derive(Clone, Debug)]
enum Sender<T: Bufferable> {
    Single(StageSender<T>),
    Overflow(OverflowSender<T>),
}

/// Sends events to the configured buffer and invokes optional instrumentation once per event.
#[derive(Clone, derive_more::Debug)]
pub struct BufferSender<T: Bufferable> {
    inner: Sender<T>,
    #[debug(skip)]
    custom_instrumentation: Option<Arc<dyn BufferInstrumentation<T>>>,
}

impl<T: Bufferable> BufferSender<T> {
    #[must_use]
    pub fn new(base: SenderAdapter<T>, when_full: WhenFull) -> Self {
        Self::from_stage(StageSender::new(base, when_full))
    }

    pub(crate) fn from_stage(sender: StageSender<T>) -> Self {
        Self {
            inner: Sender::Single(sender),
            custom_instrumentation: None,
        }
    }

    pub(crate) fn from_overflow(sender: OverflowSender<T>) -> Self {
        Self {
            inner: Sender::Overflow(sender),
            custom_instrumentation: None,
        }
    }

    pub fn with_custom_instrumentation(&mut self, instrumentation: impl BufferInstrumentation<T>) {
        self.custom_instrumentation = Some(Arc::new(instrumentation));
    }

    /// Returns disk usage without waiting for a busy writer.
    #[must_use]
    pub fn disk_usage_snapshot(&self) -> Option<DiskBufferUsageSnapshot> {
        match &self.inner {
            Sender::Single(sender) => sender.adapter().usage_snapshot(),
            Sender::Overflow(sender) => sender.disk_usage_snapshot(),
        }
    }

    #[cfg(test)]
    pub(crate) fn get_base_ref(&self) -> &SenderAdapter<T> {
        match &self.inner {
            Sender::Single(sender) => sender.adapter(),
            Sender::Overflow(_) => {
                unreachable!("capacity helpers only accept single memory buffers")
            }
        }
    }

    /// Sends an item using the configured full-buffer policy.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying buffer cannot accept the write.
    pub async fn send(
        &mut self,
        mut item: T,
        send_reference: Option<Instant>,
    ) -> crate::Result<()> {
        if let Some(instrumentation) = &self.custom_instrumentation {
            instrumentation.on_send(&mut item);
        }
        match &mut self.inner {
            Sender::Single(sender) => sender.send(item, send_reference).await,
            Sender::Overflow(sender) => sender.send(item, send_reference).await,
        }
    }

    /// Flushes pending disk writes.
    ///
    /// # Errors
    ///
    /// Returns an error if writing buffered records to disk fails.
    pub async fn flush(&mut self) -> crate::Result<()> {
        match &mut self.inner {
            Sender::Single(sender) => sender.flush().await,
            Sender::Overflow(sender) => sender.flush().await,
        }
    }
}
