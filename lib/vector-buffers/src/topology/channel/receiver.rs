use std::{
    future::Future,
    io, mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures::{Stream, future::Either};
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
#[derive(Debug)]
pub enum ReceiverAdapter<T: Bufferable> {
    /// The in-memory channel buffer.
    InMemory(LimitedReceiver<T>),

    /// The disk v2 buffer.
    ///
    /// Boxed so a memory-only receiver does not carry the disk reader's layout. The reader is
    /// several hundred bytes and would otherwise be copied with every `BufferReceiver`.
    DiskV2(Box<disk_v2::BufferReader<T, ProductionFilesystem>>),
}

impl<T: Bufferable> From<LimitedReceiver<T>> for ReceiverAdapter<T> {
    fn from(v: LimitedReceiver<T>) -> Self {
        Self::InMemory(v)
    }
}

impl<T: Bufferable> From<disk_v2::BufferReader<T, ProductionFilesystem>> for ReceiverAdapter<T> {
    fn from(v: disk_v2::BufferReader<T, ProductionFilesystem>) -> Self {
        Self::DiskV2(Box::new(v))
    }
}

impl<T> ReceiverAdapter<T>
where
    T: Bufferable,
{
    pub(crate) fn next(&mut self) -> impl Future<Output = Option<T>> + Send + '_ {
        match self {
            Self::InMemory(rx) => Either::Left(rx.next()),
            // Boxed so the memory receive future does not include the disk reader's state.
            Self::DiskV2(reader) => Either::Right(Box::pin(read_disk_record(reader))),
        }
    }
}

async fn read_disk_record<T: Bufferable>(
    reader: &mut disk_v2::BufferReader<T, ProductionFilesystem>,
) -> Option<T> {
    loop {
        match reader.next().await {
            Ok(result) => break result,
            Err(error) => match error.as_recoverable_error() {
                Some(recoverable) => emit(recoverable),
                None => panic!("Reader encountered unrecoverable error: {error:?}"),
            },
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
    #[must_use]
    pub fn new(base: ReceiverAdapter<T>) -> Self {
        Self {
            base,
            overflow: None,
            instrumentation: None,
        }
    }

    /// Creates a new [`BufferReceiver`] wrapping the given channel receiver and overflow receiver.
    #[must_use]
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
        // We want to poll both our base and overflow receivers without waiting for one or the
        // other to entirely drain before checking the other.  This ensures that we're fairly
        // servicing both receivers, and avoiding stalls in one or the other.
        //
        // This is primarily important in situations where an overflow-triggering event has
        // occurred, and is over, and items are flowing through the base receiver.  If we waited to
        // entirely drain the overflow receiver, we might cause another small stall of the pipeline
        // attached to the base receiver.
        //
        // Only the overflow call is boxed, so a receiver without an overflow stage does not
        // allocate here.
        let (item, from_base) = match self.overflow.as_mut() {
            None => match self.base.next().await {
                Some(item) => (item, true),
                None => return None,
            },
            Some(overflow) => {
                let overflow_next = Box::pin(overflow.next());
                select! {
                    Some(item) = overflow_next => (item, false),
                    Some(item) = self.base.next() => (item, true),
                    else => return None,
                }
            }
        };

        // If instrumentation is enabled, and we got the item from the base receiver, then and only
        // then do we track sending the event out.
        if let Some(handle) = self.instrumentation.as_ref()
            && from_base
        {
            handle.increment_sent_event_count_and_byte_size(
                item.event_count() as u64,
                item.size_of() as u64,
            );
        }

        Some(item)
    }

    #[must_use]
    pub fn into_stream(self) -> BufferReceiverStream<T> {
        BufferReceiverStream::new(self)
    }

    /// Waits for acknowledgements and persists checkpoints for all disk stages.
    ///
    /// Call after [`Self::next`] returns `None`. Memory stages need no additional work.
    ///
    /// # Errors
    ///
    /// Returns an error if a disk stage has not reached EOF or its checkpoint cannot be persisted.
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
}

enum StreamState<T: Bufferable> {
    Idle(BufferReceiver<T>),
    Polling,
    Closed(BufferReceiver<T>),
}

pub struct BufferReceiverStream<T: Bufferable> {
    state: StreamState<T>,
    recv_fut: ReusableBoxFuture<'static, (Option<T>, BufferReceiver<T>)>,
}

impl<T: Bufferable> BufferReceiverStream<T> {
    /// Creates a stream that yields items from `receiver`.
    #[must_use]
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

                    return Poll::Ready(result);
                }
            }
        }
    }
}

async fn make_recv_future<T: Bufferable>(
    receiver: Option<BufferReceiver<T>>,
) -> (Option<T>, BufferReceiver<T>) {
    match receiver {
        None => panic!("invalid to poll future in uninitialized state"),
        Some(mut receiver) => {
            let result = receiver.next().await;
            (result, receiver)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{mem, num::NonZeroUsize};

    use tracing::Span;

    use crate::{
        WhenFull,
        test::SizedRecord,
        topology::builder::TopologyBuilder,
        variants::disk_v2::{self, ProductionFilesystem},
    };

    fn assert_smaller_than_disk_reader(size: usize, description: &str) {
        let disk_reader =
            mem::size_of::<disk_v2::BufferReader<SizedRecord, ProductionFilesystem>>();
        assert!(
            size < disk_reader,
            "{description} is {size} bytes; the {disk_reader}-byte disk reader should be boxed"
        );
    }

    #[test]
    fn memory_receiver_does_not_store_disk_reader_inline() {
        let (_sender, receiver) = TopologyBuilder::<SizedRecord>::standalone_memory(
            NonZeroUsize::new(1).expect("capacity"),
            WhenFull::Block,
            &Span::none(),
            None,
            None,
        );
        assert_smaller_than_disk_reader(mem::size_of_val(&receiver), "memory BufferReceiver");
    }

    #[tokio::test]
    async fn memory_recv_future_omits_disk_state() {
        let (_sender, mut receiver) = TopologyBuilder::<SizedRecord>::standalone_memory(
            NonZeroUsize::new(1).expect("capacity"),
            WhenFull::Block,
            &Span::none(),
            None,
            None,
        );
        let fut = receiver.next();
        assert_smaller_than_disk_reader(
            mem::size_of_val(&fut),
            "memory BufferReceiver::next future",
        );
    }
}
