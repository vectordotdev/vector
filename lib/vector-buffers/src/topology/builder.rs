use std::{error::Error, num::NonZeroUsize};

use async_trait::async_trait;
use snafu::{ResultExt, Snafu};
use tracing::Span;

use super::channel::{ChannelMetricMetadata, ReceiverAdapter, SenderAdapter};
use crate::{
    Bufferable, WhenFull,
    buffer_usage_data::{BufferUsage, BufferUsageHandle},
    config::MemoryBufferSize,
    topology::channel::{BufferReceiver, BufferSender, StageReceiver, StageSender, limited},
};

/// Value that can be used as a stage in a buffer topology.
#[async_trait]
pub trait IntoBuffer<T: Bufferable>: Send {
    /// Gets whether or not this buffer stage provides its own instrumentation, or if it should be
    /// instrumented from the outside.
    ///
    /// As some buffer stages, like the in-memory channel, never have a chance to catch the values
    /// in the middle of the channel without introducing an unnecessary hop, [`BufferSender`] and
    /// [`BufferReceiver`] can be configured to instrument all events flowing through directly.
    ///
    /// When instrumentation is provided in this way, [`vector_common::byte_size_of::ByteSizeOf`]
    ///  is used to calculate the size of the event going both into and out of the buffer.
    ///
    /// A stage that returns `true` must retain the `BufferUsageHandle` given to
    /// [`into_buffer_parts`] for as long as the buffer is in use. The usage reporter treats a stage
    /// as gone once every handle for it has been dropped, and stops reporting for it, so a
    /// self-instrumenting stage that lets its handle go silently loses its metrics. Stages that
    /// return `false` are covered by the handle the builder attaches to the sender and receiver.
    ///
    /// [`into_buffer_parts`]: IntoBuffer::into_buffer_parts
    fn provides_instrumentation(&self) -> bool {
        false
    }

    /// Converts this value into a sender and receiver pair suitable for use in a buffer topology.
    async fn into_buffer_parts(
        self: Box<Self>,
        usage_handle: BufferUsageHandle,
    ) -> Result<(SenderAdapter<T>, ReceiverAdapter<T>), Box<dyn Error + Send + Sync>>;
}

#[derive(Debug, Snafu)]
pub enum TopologyError {
    #[snafu(display("failed to build individual stage {}: {}", stage_idx, source))]
    FailedToBuildStage {
        stage_idx: usize,
        source: Box<dyn Error + Send + Sync>,
    },
}

/// Builds a single buffer. Memory-to-disk composition is implemented in `overflow`.
pub struct TopologyBuilder<T: Bufferable> {
    buffer: Box<dyn IntoBuffer<T>>,
    when_full: WhenFull,
}

impl<T: Bufferable> TopologyBuilder<T> {
    pub fn new<S: IntoBuffer<T> + 'static>(buffer: S, when_full: WhenFull) -> Self {
        Self {
            buffer: Box::new(buffer),
            when_full,
        }
    }

    /// Builds and instruments one buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the buffer cannot be opened.
    pub async fn build(
        self,
        buffer_id: String,
        span: Span,
    ) -> Result<(BufferSender<T>, BufferReceiver<T>), TopologyError> {
        let mut usage = BufferUsage::from_span(span.clone());
        let (sender, receiver) =
            build_stage(self.buffer, self.when_full, usage.add_stage(0), 0, &span).await?;
        usage.install(&buffer_id);
        Ok((
            BufferSender::from_stage(sender),
            BufferReceiver::from_stage(receiver),
        ))
    }
}

pub(crate) async fn build_stage<T: Bufferable>(
    buffer: Box<dyn IntoBuffer<T>>,
    when_full: WhenFull,
    usage: BufferUsageHandle,
    stage_idx: usize,
    span: &Span,
) -> Result<(StageSender<T>, StageReceiver<T>), TopologyError> {
    let provides_instrumentation = buffer.provides_instrumentation();
    let (sender, receiver) = buffer
        .into_buffer_parts(usage.clone())
        .await
        .context(FailedToBuildStageSnafu { stage_idx })?;
    let mut sender = StageSender::new(sender, when_full);
    let mut receiver = StageReceiver::new(receiver);
    sender.with_send_duration_instrumentation(stage_idx, span);
    if provides_instrumentation {
        sender.with_drop_instrumentation(usage);
    } else {
        sender.with_usage_instrumentation(usage.clone());
        receiver.with_usage_instrumentation(usage);
    }
    Ok((sender, receiver))
}

impl<T: Bufferable> TopologyBuilder<T> {
    /// Creates a memory-only buffer topology.
    ///
    /// This is a convenience method for `vector` as it is used for inter-transform channels, and we
    /// can simplifying needing to require callers to do all the boilerplate to create the builder,
    /// create the stage, installing buffer usage metrics that aren't required, and so on.
    ///
    #[allow(clippy::print_stderr)]
    #[must_use]
    pub fn standalone_memory(
        max_events: NonZeroUsize,
        when_full: WhenFull,
        receiver_span: &Span,
        metadata: Option<ChannelMetricMetadata>,
        ewma_half_life_seconds: Option<f64>,
    ) -> (BufferSender<T>, BufferReceiver<T>) {
        let usage_handle = BufferUsageHandle::noop();
        usage_handle.set_buffer_limits(None, Some(max_events.get()));

        let limit = MemoryBufferSize::MaxEvents(max_events);
        let (sender, receiver) = limited(limit, metadata, ewma_half_life_seconds);

        let mut sender = StageSender::new(sender.into(), when_full);
        sender.with_send_duration_instrumentation(0, receiver_span);
        let receiver = StageReceiver::new(receiver.into());

        (
            BufferSender::from_stage(sender),
            BufferReceiver::from_stage(receiver),
        )
    }

    /// Creates a memory-only buffer topology with the given buffer usage handle.
    ///
    /// This is specifically required for the tests that occur under `buffers`, as we assert things
    /// like channel capacity left, which cannot be done on in-memory v1 buffers as they use the
    /// more abstract `Sink`-based adapters.
    ///
    /// This is a convenience method for `vector` as it is used for inter-transform channels, and we
    /// can simplifying needing to require callers to do all the boilerplate to create the builder,
    /// create the stage, installing buffer usage metrics that aren't required, and so on.
    #[cfg(test)]
    #[must_use]
    pub fn standalone_memory_test(
        max_events: NonZeroUsize,
        when_full: WhenFull,
        usage_handle: BufferUsageHandle,
        metadata: Option<ChannelMetricMetadata>,
    ) -> (BufferSender<T>, BufferReceiver<T>) {
        usage_handle.set_buffer_limits(None, Some(max_events.get()));

        let limit = MemoryBufferSize::MaxEvents(max_events);
        let (sender, receiver) = limited(limit, metadata, None);

        let mut sender = StageSender::new(sender.into(), when_full);
        let mut receiver = StageReceiver::new(receiver.into());

        sender.with_usage_instrumentation(usage_handle.clone());
        receiver.with_usage_instrumentation(usage_handle);

        (
            BufferSender::from_stage(sender),
            BufferReceiver::from_stage(receiver),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use tracing::Span;

    use super::TopologyBuilder;
    use crate::{
        WhenFull,
        topology::test_util::{Sample, assert_current_send_capacity},
        variants::MemoryBuffer,
    };

    #[tokio::test]
    async fn single_stage_topology_block() {
        let builder = TopologyBuilder::<Sample>::new(
            MemoryBuffer::with_max_events(NonZeroUsize::new(1).unwrap()),
            WhenFull::Block,
        );
        let result = builder.build(String::from("test"), Span::none()).await;
        assert!(result.is_ok());

        let (mut sender, _) = result.unwrap();
        assert_current_send_capacity(&mut sender, Some(1));
    }

    #[tokio::test]
    async fn single_stage_topology_drop_newest() {
        let builder = TopologyBuilder::<Sample>::new(
            MemoryBuffer::with_max_events(NonZeroUsize::new(1).unwrap()),
            WhenFull::DropNewest,
        );
        let result = builder.build(String::from("test"), Span::none()).await;
        assert!(result.is_ok());

        let (mut sender, _) = result.unwrap();
        assert_current_send_capacity(&mut sender, Some(1));
    }
}
