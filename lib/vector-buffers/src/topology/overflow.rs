//! Fixed memory-to-disk composition.
//!
//! Overflow policy lives here. Individual stages only know how to send, try to send,
//! receive, and finish; neither the memory queue nor disk storage implements routing.

use std::{io, time::Instant};

use tracing::Span;

use super::{
    builder::{TopologyError, build_stage},
    channel::{BufferReceiver, BufferSender, ReadOrigin, StageReceiver, StageSender},
};
use crate::{
    Bufferable, DiskBufferUsageSnapshot, MemoryBufferSize, WhenFull,
    buffer_usage_data::BufferUsage,
    variants::{DiskV2Buffer, MemoryBuffer},
};

pub(crate) async fn build<T: Bufferable + Clone>(
    memory: MemoryBufferSize,
    disk: DiskV2Buffer,
    when_full: WhenFull,
    buffer_id: String,
    span: Span,
) -> Result<(BufferSender<T>, BufferReceiver<T>), TopologyError> {
    let mut usage = BufferUsage::from_span(span.clone());
    let (memory_tx, memory_rx) = build_stage(
        Box::new(MemoryBuffer::new(memory)),
        WhenFull::Block,
        usage.add_stage(0),
        0,
        &span,
    )
    .await?;
    let (disk_tx, disk_rx) =
        build_stage(Box::new(disk), when_full, usage.add_stage(1), 1, &span).await?;
    usage.install(&buffer_id);
    Ok((
        BufferSender::from_overflow(OverflowSender {
            memory: memory_tx,
            disk: disk_tx,
        }),
        BufferReceiver::from_overflow(OverflowReceiver {
            memory: memory_rx,
            disk: disk_rx,
        }),
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct OverflowSender<T: Bufferable> {
    memory: StageSender<T>,
    disk: StageSender<T>,
}

impl<T: Bufferable> OverflowSender<T> {
    pub(crate) async fn send(&mut self, item: T, reference: Option<Instant>) -> crate::Result<()> {
        if let Some(item) = self.memory.try_send(item, reference).await? {
            self.disk.send(item, reference).await?;
        }
        Ok(())
    }

    pub(crate) async fn flush(&mut self) -> crate::Result<()> {
        self.disk.flush().await
    }

    pub(crate) fn disk_usage_snapshot(&self) -> Option<DiskBufferUsageSnapshot> {
        self.disk.adapter().usage_snapshot()
    }
}

#[derive(Debug)]
pub(crate) struct OverflowReceiver<T: Bufferable> {
    memory: StageReceiver<T>,
    disk: StageReceiver<T>,
}

impl<T: Bufferable> OverflowReceiver<T> {
    pub(crate) async fn next(&mut self) -> Option<(T, ReadOrigin)> {
        // Fair polling lets disk drain even while new events keep arriving in memory.
        // A closed stage must not end the combined receiver while the other has data.
        tokio::select! {
            Some(item) = self.memory.next() => Some((item, ReadOrigin::Memory)),
            Some(item) = self.disk.next() => Some((item, ReadOrigin::Disk)),
            else => None,
        }
    }

    pub(crate) async fn close(&mut self, unreturned_events: u64) -> io::Result<()> {
        self.disk.close(unreturned_events).await
    }

    pub(crate) async fn finish(&mut self) -> io::Result<()> {
        self.disk.finish().await
    }
}

#[cfg(test)]
mod tests;
