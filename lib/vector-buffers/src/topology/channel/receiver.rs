use std::{
    future::poll_fn,
    io, mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures::Stream;
use tokio_util::sync::ReusableBoxFuture;
use vector_common::internal_event::emit;

use super::limited_queue::LimitedReceiver;
use crate::topology::overflow::OverflowReceiver;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadOrigin {
    Memory,
    Disk,
}

type ReadItem<T> = (T, ReadOrigin);

/// A receiver for one buffer, with optional external usage accounting.
#[derive(Debug)]
pub(crate) struct StageReceiver<T: Bufferable> {
    base: ReceiverAdapter<T>,
    instrumentation: Option<BufferUsageHandle>,
}

impl<T: Bufferable> StageReceiver<T> {
    pub(crate) fn new(base: ReceiverAdapter<T>) -> Self {
        Self {
            base,
            instrumentation: None,
        }
    }

    pub(crate) fn with_usage_instrumentation(&mut self, handle: BufferUsageHandle) {
        self.instrumentation = Some(handle);
    }

    pub(crate) async fn next(&mut self) -> Option<T> {
        let item = self.base.next().await?;
        if let Some(handle) = &self.instrumentation {
            handle.increment_sent_event_count_and_byte_size(
                item.event_count() as u64,
                item.size_of() as u64,
            );
        }
        Some(item)
    }

    fn origin(&self) -> ReadOrigin {
        match &self.base {
            ReceiverAdapter::InMemory(_) => ReadOrigin::Memory,
            ReceiverAdapter::DiskV2(_) => ReadOrigin::Disk,
        }
    }

    pub(crate) async fn close(&mut self, unreturned_events: u64) -> io::Result<()> {
        match &mut self.base {
            ReceiverAdapter::InMemory(_) => Ok(()),
            ReceiverAdapter::DiskV2(reader) => reader.close(unreturned_events).await,
        }
    }

    pub(crate) async fn finish(&mut self) -> io::Result<()> {
        match &mut self.base {
            ReceiverAdapter::InMemory(_) => Ok(()),
            ReceiverAdapter::DiskV2(reader) => reader.finish().await,
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum Receiver<T: Bufferable> {
    Single(StageReceiver<T>),
    Overflow(OverflowReceiver<T>),
}

/// Receives events from the configured buffer.
#[derive(Debug)]
pub struct BufferReceiver<T: Bufferable> {
    inner: Receiver<T>,
}

impl<T: Bufferable> BufferReceiver<T> {
    pub fn new(base: ReceiverAdapter<T>) -> Self {
        Self::from_stage(StageReceiver::new(base))
    }

    pub(crate) fn from_stage(receiver: StageReceiver<T>) -> Self {
        Self {
            inner: Receiver::Single(receiver),
        }
    }

    pub(crate) fn from_overflow(receiver: OverflowReceiver<T>) -> Self {
        Self {
            inner: Receiver::Overflow(receiver),
        }
    }

    pub async fn next(&mut self) -> Option<T> {
        self.next_with_origin().await.map(|(item, _)| item)
    }

    pub(crate) async fn next_with_origin(&mut self) -> Option<ReadItem<T>> {
        match &mut self.inner {
            Receiver::Single(receiver) => {
                let origin = receiver.origin();
                receiver.next().await.map(|item| (item, origin))
            }
            Receiver::Overflow(receiver) => receiver.next().await,
        }
    }

    pub(crate) async fn close(&mut self, unreturned: Option<(ReadOrigin, u64)>) -> io::Result<()> {
        let unreturned_events = unreturned
            .filter(|(origin, _)| *origin == ReadOrigin::Disk)
            .map_or(0, |(_, events)| events);
        match &mut self.inner {
            Receiver::Single(receiver) => receiver.close(unreturned_events).await,
            Receiver::Overflow(receiver) => receiver.close(unreturned_events).await,
        }
    }

    pub fn into_stream(self) -> BufferReceiverStream<T> {
        BufferReceiverStream::new(self)
    }

    /// Waits for disk acknowledgements and persists the checkpoint after EOF.
    ///
    /// # Errors
    ///
    /// Returns an error if disk has not reached EOF or its checkpoint cannot be persisted.
    pub async fn finish(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Receiver::Single(receiver) => receiver.finish().await,
            Receiver::Overflow(receiver) => receiver.finish().await,
        }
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
    recv_fut: ReusableBoxFuture<'static, (Option<ReadItem<T>>, BufferReceiver<T>)>,
}

impl<T: Bufferable> BufferReceiverStream<T> {
    pub fn new(receiver: BufferReceiver<T>) -> Self {
        Self {
            state: StreamState::Idle(receiver),
            recv_fut: ReusableBoxFuture::new(make_recv_future(None)),
        }
    }

    /// Finishes the receiver's acknowledgements and checkpoints after EOF.
    ///
    /// Before EOF, this is a no-op so reloads can reuse idle or pending receivers.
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
                    .map(|(item, origin)| (*origin, item.event_count() as u64)),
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
) -> (Option<ReadItem<T>>, BufferReceiver<T>) {
    match receiver {
        None => panic!("invalid to poll future in uninitialized state"),
        Some(mut receiver) => {
            let result = receiver.next_with_origin().await;
            (result, receiver)
        }
    }
}
