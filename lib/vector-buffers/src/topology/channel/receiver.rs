use std::{
    future::poll_fn,
    io, mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

use async_recursion::async_recursion;
use futures::Stream;
use tokio::select;
use tokio_util::sync::ReusableBoxFuture;
use vector_common::internal_event::emit;

use super::limited_queue::LimitedReceiver;
use crate::{
    Bufferable,
    buffer_usage_data::BufferUsageHandle,
    variants::disk_v2::{self, ProductionFilesystem},
};

/// Adapter for papering over various receiver backends.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum ReceiverAdapter<T: Bufferable> {
    /// The in-memory channel buffer.
    InMemory(LimitedReceiver<T>),

    /// The disk v2 buffer.
    DiskV2(disk_v2::BufferReader<T, ProductionFilesystem>),
}

impl<T: Bufferable> From<LimitedReceiver<T>> for ReceiverAdapter<T> {
    fn from(v: LimitedReceiver<T>) -> Self {
        Self::InMemory(v)
    }
}

impl<T: Bufferable> From<disk_v2::BufferReader<T, ProductionFilesystem>> for ReceiverAdapter<T> {
    fn from(v: disk_v2::BufferReader<T, ProductionFilesystem>) -> Self {
        Self::DiskV2(v)
    }
}

impl<T> ReceiverAdapter<T>
where
    T: Bufferable,
{
    pub(crate) async fn next(&mut self) -> Option<T> {
        match self {
            ReceiverAdapter::InMemory(rx) => rx.next().await,
            ReceiverAdapter::DiskV2(reader) => loop {
                match reader.next().await {
                    Ok(result) => break result,
                    Err(e) => match e.as_recoverable_error() {
                        Some(re) => {
                            // If we've hit a recoverable error, we'll emit an event to indicate as much but we'll still
                            // keep trying to read the next available record.
                            emit(re);
                        }
                        None => panic!("Reader encountered unrecoverable error: {e:?}"),
                    },
                }
            },
        }
    }
}

/// An item with the index of the buffer stage that produced it, where the base stage is 0 and each
/// overflow stage adds 1.
type StagedItem<T> = (T, usize);

/// Handle that stops reading from all disk stages of a buffer and awaits release of their locks.
///
/// Stopping disk stages lets any in-memory stages in a chained buffer continue draining until
/// every sender closes, while leaving unread disk records on disk for replay on reopen. Holding
/// this handle does not keep any disk buffer lock alive.
#[derive(Clone, Debug)]
pub struct DiskStopHandle {
    stages: Vec<disk_v2::DiskReaderStopHandle<ProductionFilesystem>>,
}

impl DiskStopHandle {
    /// Stops every disk stage from yielding new records and unblocks any writers waiting for space.
    pub fn stop(&self) {
        for stage in &self.stages {
            stage.stop();
        }
    }

    /// Waits until every disk stage has dropped its ledger and released its `buffer.lock`.
    pub async fn wait_for_release(&self) {
        for stage in &self.stages {
            stage.wait_for_release().await;
        }
    }
}

/// A buffer receiver.
///
/// The receiver handles retrieving events from the buffer, regardless of the overall buffer configuration.
///
/// If a buffer was configured to operate in "overflow" mode, then the receiver will be responsible
/// for querying the overflow buffer as well.  The ordering of events when operating in "overflow"
/// is undefined, as the receiver will try to manage polling both its own buffer, as well as the
/// overflow buffer, in order to fairly balance throughput.
#[derive(Debug)]
pub struct BufferReceiver<T: Bufferable> {
    base: ReceiverAdapter<T>,
    overflow: Option<Box<BufferReceiver<T>>>,
    instrumentation: Option<BufferUsageHandle>,
}

impl<T: Bufferable> BufferReceiver<T> {
    /// Creates a new [`BufferReceiver`] wrapping the given channel receiver.
    pub fn new(base: ReceiverAdapter<T>) -> Self {
        Self {
            base,
            overflow: None,
            instrumentation: None,
        }
    }

    /// Creates a new [`BufferReceiver`] wrapping the given channel receiver and overflow receiver.
    pub fn with_overflow(base: ReceiverAdapter<T>, overflow: BufferReceiver<T>) -> Self {
        Self {
            base,
            overflow: Some(Box::new(overflow)),
            instrumentation: None,
        }
    }

    /// Converts this receiver into an overflowing receiver using the given `BufferSender<T>`.
    ///
    /// Note: this resets the internal state of this sender, and so this should not be called except
    /// when initially constructing `BufferSender<T>`.
    #[cfg(test)]
    pub fn switch_to_overflow(&mut self, overflow: BufferReceiver<T>) {
        self.overflow = Some(Box::new(overflow));
    }

    /// Configures this receiver to instrument the items passing through it.
    pub fn with_usage_instrumentation(&mut self, handle: BufferUsageHandle) {
        self.instrumentation = Some(handle);
    }

    pub async fn next(&mut self) -> Option<T> {
        self.next_with_stage().await.map(|(item, _)| item)
    }

    #[async_recursion]
    pub(super) async fn next_with_stage(&mut self) -> Option<StagedItem<T>> {
        // We want to poll both our base and overflow receivers without waiting for one or the
        // other to entirely drain before checking the other.  This ensures that we're fairly
        // servicing both receivers, and avoiding stalls in one or the other.
        //
        // This is primarily important in situations where an overflow-triggering event has
        // occurred, and is over, and items are flowing through the base receiver.  If we waited to
        // entirely drain the overflow receiver, we might cause another small stall of the pipeline
        // attached to the base receiver.
        let overflow = self.overflow.as_mut().map(Pin::new);

        let (item, stage) = match overflow {
            None => match self.base.next().await {
                Some(item) => (item, 0),
                None => return None,
            },
            Some(mut overflow) => {
                select! {
                    Some((item, stage)) = overflow.next_with_stage() => (item, stage + 1),
                    Some(item) = self.base.next() => (item, 0),
                    else => return None,
                }
            }
        };

        // If instrumentation is enabled, and we got the item from the base receiver, then and only
        // then do we track sending the event out.
        if let Some(handle) = self.instrumentation.as_ref()
            && stage == 0
        {
            handle.increment_sent_event_count_and_byte_size(
                item.event_count() as u64,
                item.size_of() as u64,
            );
        }

        Some((item, stage))
    }

    pub fn into_stream(self) -> BufferReceiverStream<T> {
        BufferReceiverStream::new(self)
    }

    /// Returns a handle that stops all disk stages in this receiver and awaits their lock release.
    #[must_use]
    pub fn disk_stop_handle(&self) -> DiskStopHandle {
        let stages = std::iter::successors(Some(self), |stage| stage.overflow.as_deref())
            .filter_map(|stage| match &stage.base {
                ReceiverAdapter::DiskV2(reader) => Some(reader.stop_handle()),
                ReceiverAdapter::InMemory(_) => None,
            })
            .collect();
        DiskStopHandle { stages }
    }

    /// Waits for acknowledgements and persists checkpoints for all disk stages.
    ///
    /// Call after [`Self::next`] returns `None` (either at EOF or after [`DiskStopHandle::stop`]).
    /// Memory stages need no additional work.
    ///
    /// # Errors
    ///
    /// Returns an error if a disk stage has neither reached EOF nor been stopped, or if its
    /// checkpoint cannot be persisted.
    pub async fn finish(&mut self) -> io::Result<()> {
        let mut receiver = Some(self);
        while let Some(stage) = receiver {
            if let ReceiverAdapter::DiskV2(reader) = &mut stage.base {
                reader.finish().await?;
            }
            receiver = stage.overflow.as_deref_mut();
        }
        Ok(())
    }

    /// Persists acknowledgements for every item already returned, in all disk stages.
    ///
    /// `unreturned` names the stage and event count of an item that was read but never returned.
    pub(super) async fn close(&mut self, unreturned: Option<(usize, u64)>) -> io::Result<()> {
        let mut receiver = Some(self);
        let mut index = 0;
        while let Some(stage) = receiver {
            if let ReceiverAdapter::DiskV2(reader) = &mut stage.base {
                let unreturned_events = unreturned
                    .filter(|(unreturned_stage, _)| *unreturned_stage == index)
                    .map_or(0, |(_, events)| events);
                reader.close(unreturned_events).await?;
            }
            receiver = stage.overflow.as_deref_mut();
            index += 1;
        }
        Ok(())
    }
}

#[allow(clippy::large_enum_variant)]
enum StreamState<T: Bufferable> {
    Idle(BufferReceiver<T>),
    Polling,
    Closed(BufferReceiver<T>),
}

pub struct BufferReceiverStream<T: Bufferable> {
    state: StreamState<T>,
    recv_fut: ReusableBoxFuture<'static, (Option<StagedItem<T>>, BufferReceiver<T>)>,
    disk_stop_handle: DiskStopHandle,
}

impl<T: Bufferable> BufferReceiverStream<T> {
    pub fn new(receiver: BufferReceiver<T>) -> Self {
        let disk_stop_handle = receiver.disk_stop_handle();
        Self {
            state: StreamState::Idle(receiver),
            recv_fut: ReusableBoxFuture::new(make_recv_future(None)),
            disk_stop_handle,
        }
    }

    /// Returns a handle that stops all disk stages in this stream and awaits their lock release.
    #[must_use]
    pub fn disk_stop_handle(&self) -> DiskStopHandle {
        self.disk_stop_handle.clone()
    }

    /// Finishes the receiver's acknowledgements and checkpoints after the stream ends (either at
    /// EOF or after [`DiskStopHandle::stop`]).
    ///
    /// Before the stream ends, this is a no-op so reloads can reuse idle or pending receivers.
    ///
    /// # Errors
    ///
    /// Returns an error if a disk stage's checkpoint cannot be persisted.
    pub async fn finish(&mut self) -> io::Result<()> {
        if let StreamState::Closed(receiver) = &mut self.state {
            receiver.finish().await?;
        }
        Ok(())
    }

    /// Stops reading and persists acknowledgements for every item already returned.
    ///
    /// Unlike [`Self::finish`], this does not require EOF. Disk reads cannot be cancelled without
    /// losing their position, so a read still in progress is completed first, which waits until a
    /// record arrives or every writer is closed. If any sender remains open and idle, this can wait
    /// indefinitely. Callers that need a bounded shutdown must close or drop all senders first, or
    /// wrap this future in a timeout. Its item is never returned. A disk stage replays
    /// it on reopen; a memory stage counts it as sent and does not replay it.
    /// Dropping the returned future drops the buffer without persisting acknowledgements that have
    /// not been applied yet.
    ///
    /// # Errors
    ///
    /// Returns an error if a disk stage's checkpoint cannot be persisted.
    pub async fn close(mut self) -> io::Result<()> {
        let (mut receiver, unreturned) = match mem::replace(&mut self.state, StreamState::Polling) {
            StreamState::Idle(receiver) | StreamState::Closed(receiver) => (receiver, None),
            StreamState::Polling => {
                let (unreturned, receiver) = poll_fn(|cx| self.recv_fut.poll(cx)).await;
                (receiver, unreturned)
            }
        };
        let result = receiver
            .close(
                unreturned
                    .as_ref()
                    .map(|(item, stage)| (*stage, item.event_count() as u64)),
            )
            .await;
        // Drop the buffer before the unreturned item so that its acknowledgement is never applied.
        drop(receiver);
        drop(unreturned);
        result
    }
}

impl<T: Bufferable> Stream for BufferReceiverStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match mem::replace(&mut self.state, StreamState::Polling) {
                s @ StreamState::Closed(_) => {
                    self.state = s;
                    return Poll::Ready(None);
                }
                StreamState::Idle(receiver) => {
                    self.recv_fut.set(make_recv_future(Some(receiver)));
                }
                StreamState::Polling => {
                    let (result, receiver) = ready!(self.recv_fut.poll(cx));
                    self.state = if result.is_none() {
                        StreamState::Closed(receiver)
                    } else {
                        StreamState::Idle(receiver)
                    };

                    return Poll::Ready(result.map(|(item, _)| item));
                }
            }
        }
    }
}

async fn make_recv_future<T: Bufferable>(
    receiver: Option<BufferReceiver<T>>,
) -> (Option<StagedItem<T>>, BufferReceiver<T>) {
    match receiver {
        None => panic!("invalid to poll future in uninitialized state"),
        Some(mut receiver) => {
            let result = receiver.next_with_stage().await;
            (result, receiver)
        }
    }
}
