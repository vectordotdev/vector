use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::StreamExt as _;
use tokio::time::timeout;
use tokio_test::{assert_pending, task::spawn};
use vector_common::finalization::{
    AddBatchNotifier as _, BatchNotifier, BatchStatus, Finalizable as _,
};

use super::*;
use crate::{
    BufferConfig, BufferInstrumentation, DiskBufferSize,
    buffer_usage_data::BufferUsageHandle,
    test::{FilterableBatch, SizedRecord, acknowledge},
    topology::{builder::IntoBuffer, channel::SenderAdapter},
    variants::disk_v2::{Buffer, DiskBufferConfigBuilder},
};

async fn test_buffer<T: Bufferable>(
    dir: &Path,
    when_full: WhenFull,
    size: MemoryBufferSize,
) -> (
    OverflowSender<T>,
    OverflowReceiver<T>,
    BufferUsageHandle,
    BufferUsageHandle,
) {
    let memory_usage = BufferUsageHandle::noop();
    let disk_usage = BufferUsageHandle::noop();
    let (memory_tx, memory_rx) = Box::new(MemoryBuffer::new(size))
        .into_buffer_parts(memory_usage.clone())
        .await
        .unwrap();
    let config = DiskBufferConfigBuilder::from_path(dir)
        .max_buffer_size(16_384)
        .max_data_file_size(4096)
        .max_record_size(4096)
        .write_buffer_size(4096)
        .build()
        .unwrap();
    let (writer, reader) = Buffer::<T>::from_config(config, disk_usage.clone())
        .await
        .unwrap();
    let mut memory_tx = StageSender::new(memory_tx, WhenFull::Block);
    memory_tx.with_usage_instrumentation(memory_usage.clone());
    let mut memory_rx = StageReceiver::new(memory_rx);
    memory_rx.with_usage_instrumentation(memory_usage.clone());
    let mut disk_tx = StageSender::new(writer.into(), when_full);
    disk_tx.with_drop_instrumentation(disk_usage.clone());
    (
        OverflowSender {
            memory: memory_tx,
            disk: disk_tx,
        },
        OverflowReceiver {
            memory: memory_rx,
            disk: StageReceiver::new(reader.into()),
        },
        memory_usage,
        disk_usage,
    )
}

fn one_event() -> MemoryBufferSize {
    MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap())
}

async fn drain(mut rx: BufferReceiver<SizedRecord>) -> Vec<SizedRecord> {
    timeout(Duration::from_secs(5), async {
        let mut items = Vec::new();
        while let Some(item) = rx.next().await {
            items.push(SizedRecord::new(item.0));
            acknowledge(item).await;
        }
        rx.finish().await.unwrap();
        items.sort_by_key(|item| item.0);
        items
    })
    .await
    .expect("buffer must drain and finish")
}

#[tokio::test]
async fn memory_is_reused_while_disk_has_backlog_and_metrics_count_each_event_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, mut rx, memory_usage, disk_usage) =
        test_buffer(dir.path(), WhenFull::Block, one_event()).await;
    tx.send(SizedRecord::new(32), None).await.unwrap();
    tx.send(SizedRecord::new(64), None).await.unwrap();
    tx.flush().await.unwrap();
    assert_eq!(memory_usage.snapshot().received_event_count, 1);
    assert_eq!(disk_usage.snapshot().received_event_count, 1);
    let first = rx.memory.next().await.unwrap();
    assert_eq!(first, SizedRecord::new(32));
    acknowledge(first).await;

    tx.send(SizedRecord::new(96), None).await.unwrap();
    assert_eq!(memory_usage.snapshot().received_event_count, 2);
    assert_eq!(disk_usage.snapshot().received_event_count, 1);
    drop(tx);
    assert_eq!(
        drain(BufferReceiver::from_overflow(rx)).await,
        vec![SizedRecord::new(64), SizedRecord::new(96)]
    );
    assert_eq!(memory_usage.snapshot().sent_event_count, 2);
    assert_eq!(disk_usage.snapshot().sent_event_count, 1);
    assert_eq!(memory_usage.snapshot().dropped_event_count_intentional, 0);
    assert_eq!(disk_usage.snapshot().dropped_event_count_intentional, 0);
}

#[tokio::test]
async fn byte_bounded_memory_overflows_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, mut rx, memory_usage, disk_usage) =
        test_buffer::<crate::topology::test_util::Sample>(
            dir.path(),
            WhenFull::Block,
            MemoryBufferSize::MaxSize(NonZeroUsize::new(16).unwrap()),
        )
        .await;
    let item = crate::topology::test_util::Sample::new_with_heap_allocated_values(2);
    tx.send(item.clone(), None).await.unwrap();
    tx.send(item.clone(), None).await.unwrap();
    tx.flush().await.unwrap();
    assert_eq!(memory_usage.snapshot().received_event_count, 1);
    assert_eq!(disk_usage.snapshot().received_event_count, 1);
    assert_eq!(rx.memory.next().await, Some(item.clone()));
    tx.send(item.clone(), None).await.unwrap();
    assert_eq!(memory_usage.snapshot().received_event_count, 2);
    drop(tx);
    assert_eq!(rx.next().await.map(|(item, _)| item), Some(item.clone()));
    assert_eq!(rx.next().await.map(|(item, _)| item), Some(item));
    assert!(rx.next().await.is_none());
    rx.finish().await.unwrap();
}

// Fill a real disk without depending on its exact encoded record overhead.
async fn fill(tx: &mut OverflowSender<SizedRecord>) -> usize {
    tx.send(SizedRecord::new(32), None).await.unwrap();
    let mut count = 0;
    while tx
        .disk
        .try_send(SizedRecord::new(1024), None)
        .await
        .unwrap()
        .is_none()
    {
        tx.flush().await.unwrap();
        count += 1;
        assert!(count < 100, "small disk must become full");
    }
    assert!(count > 0);
    count
}

#[tokio::test]
async fn disk_full_blocks_until_disk_is_read_and_acknowledged() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx, _, _) = test_buffer(dir.path(), WhenFull::Block, one_event()).await;
    let count = fill(&mut tx).await;
    let mut send = spawn(async move {
        tx.send(SizedRecord::new(1024), None).await.unwrap();
        tx.flush().await.unwrap();
    });
    assert_pending!(send.poll());
    let ((), items) = tokio::join!(
        async { timeout(Duration::from_secs(5), send).await.unwrap() },
        drain(BufferReceiver::from_overflow(rx))
    );
    assert_eq!(items.len(), count + 2);
}

#[tokio::test]
async fn disk_full_drops_newest_without_double_counting() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx, memory_usage, disk_usage) =
        test_buffer(dir.path(), WhenFull::DropNewest, one_event()).await;
    let count = fill(&mut tx).await;
    timeout(
        Duration::from_secs(1),
        tx.send(SizedRecord::new(1024), None),
    )
    .await
    .unwrap()
    .unwrap();
    tx.flush().await.unwrap();
    assert_eq!(memory_usage.snapshot().received_event_count, 1);
    assert_eq!(disk_usage.snapshot().received_event_count, count as u64 + 1);
    assert_eq!(disk_usage.snapshot().dropped_event_count_intentional, 1);
    drop(tx);
    assert_eq!(
        drain(BufferReceiver::from_overflow(rx)).await.len(),
        count + 1
    );
}

#[tokio::test]
async fn disconnected_memory_receiver_drops_without_overflowing_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx, memory_usage, disk_usage) =
        test_buffer(dir.path(), WhenFull::Block, one_event()).await;
    drop(rx);

    let (batch, receiver) = BatchNotifier::new_with_receiver();
    let mut record = SizedRecord::new(32);
    record.add_batch_notifier(batch);

    tx.send(record, None).await.unwrap();
    assert_eq!(receiver.await, BatchStatus::Errored);
    let snapshot = memory_usage.snapshot();
    assert_eq!(snapshot.received_event_count, 1);
    assert_eq!(snapshot.dropped_event_count, 1);
    assert_eq!(snapshot.dropped_event_count_intentional, 0);
    assert_eq!(disk_usage.snapshot().received_event_count, 0);
}

#[tokio::test]
async fn diagnostic_snapshot_returns_none_while_disk_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx, _, _) =
        test_buffer::<SizedRecord>(dir.path(), WhenFull::Block, one_event()).await;
    let SenderAdapter::DiskV2(writer) = tx.disk.adapter() else {
        unreachable!()
    };
    let _guard = writer.lock().await;
    assert_eq!(tx.disk_usage_snapshot(), None);
}

#[derive(Clone)]
struct CountSends(Arc<AtomicUsize>);

impl BufferInstrumentation<SizedRecord> for CountSends {
    fn on_send(&self, _item: &mut SizedRecord) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn cloned_senders_instrument_once_and_keep_both_stages_open() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx, _, _) = test_buffer(dir.path(), WhenFull::Block, one_event()).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut first = BufferSender::from_overflow(tx);
    first.with_custom_instrumentation(CountSends(Arc::clone(&calls)));
    let mut second = first.clone();
    first.send(SizedRecord::new(32), None).await.unwrap();
    drop(first);
    second.send(SizedRecord::new(64), None).await.unwrap();
    second.flush().await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    drop(second);
    assert_eq!(drain(BufferReceiver::from_overflow(rx)).await.len(), 2);
}
#[tokio::test]
async fn stream_finish_waits_for_overflow_acknowledgements() {
    let dir = tempfile::tempdir().unwrap();
    let config = BufferConfig::Overflow {
        memory: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
        disk: DiskBufferSize {
            max_size: NonZeroU64::new(268_435_488).unwrap(),
        },
        when_full: WhenFull::Block,
    };
    let (mut tx, rx) = config
        .build::<SizedRecord>(
            Some(dir.path().to_path_buf()),
            "overflow".into(),
            tracing::Span::none(),
        )
        .await
        .unwrap();
    for size in [32, 64, 96] {
        tx.send(SizedRecord::new(size), None).await.unwrap();
    }
    tx.flush().await.unwrap();
    drop(tx);

    let mut stream = rx.into_stream();
    let mut finalizers = Vec::new();
    while let Some(mut record) = stream.next().await {
        finalizers.push(record.take_finalizers());
    }
    assert_eq!(finalizers.len(), 3);
    assert!(stream.next().await.is_none());
    let mut finish = spawn(stream.finish());
    assert_pending!(finish.poll());
    for finalizer in finalizers {
        acknowledge(finalizer).await;
    }
    tokio::time::timeout(Duration::from_secs(1), finish)
        .await
        .unwrap()
        .unwrap();
    assert!(stream.next().await.is_none());
    stream.finish().await.unwrap();
}

#[tokio::test]
async fn only_items_that_reach_disk_are_filtered() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, mut rx, memory_usage, disk_usage) =
        test_buffer::<FilterableBatch>(dir.path(), WhenFull::Block, one_event()).await;
    let unencodable = FilterableBatch {
        events: 5,
        post_filter: 0,
    };
    tx.send(unencodable.clone(), None).await.unwrap();
    assert_eq!(disk_usage.snapshot().received_event_count, 0);

    tx.send(
        FilterableBatch {
            events: 5,
            post_filter: 2,
        },
        None,
    )
    .await
    .unwrap();
    tx.send(unencodable.clone(), None).await.unwrap();
    tx.flush().await.unwrap();
    assert_eq!(disk_usage.snapshot().received_event_count, 10);
    assert_eq!(disk_usage.snapshot().dropped_event_count, 8);
    assert_eq!(disk_usage.snapshot().dropped_event_count_intentional, 0);
    assert_eq!(rx.memory.next().await, Some(unencodable));
    assert_eq!(memory_usage.snapshot().received_event_count, 5);
    assert_eq!(memory_usage.snapshot().sent_event_count, 5);

    drop(tx);
    assert_eq!(
        rx.next().await.map(|(item, _)| item),
        Some(FilterableBatch {
            events: 2,
            post_filter: 2
        })
    );
    assert!(rx.next().await.is_none());
    rx.finish().await.unwrap();
    assert_eq!(disk_usage.snapshot().sent_event_count, 2);
}

#[tokio::test]
async fn closing_either_stage_still_drains_the_other() {
    for close_memory in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx, _, _) = test_buffer(dir.path(), WhenFull::Block, one_event()).await;
        let OverflowSender {
            mut memory,
            mut disk,
        } = tx;
        let item = SizedRecord::new(32);
        if close_memory {
            drop(memory);
            disk.send(item.clone(), None).await.unwrap();
            disk.flush().await.unwrap();
            drop(disk);
        } else {
            drop(disk);
            memory.send(item.clone(), None).await.unwrap();
            drop(memory);
        }
        let received = timeout(Duration::from_secs(1), rx.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.0, item);
        acknowledge(received.0).await;
        assert!(rx.next().await.is_none());
        rx.finish().await.unwrap();
    }
}

#[tokio::test]
async fn receiver_close_holds_back_unreturned_record_from_overflow_stage() {
    let dir = tempfile::tempdir().unwrap();
    let config = BufferConfig::Overflow {
        memory: one_event(),
        disk: DiskBufferSize {
            max_size: NonZeroU64::new(268_435_488).unwrap(),
        },
        when_full: WhenFull::Block,
    };
    let (mut tx, mut rx) = config
        .build::<SizedRecord>(
            Some(dir.path().to_path_buf()),
            "overflow".into(),
            Span::none(),
        )
        .await
        .unwrap();
    // The first record fills the memory stage, so the second overflows to the disk stage.
    for size in [32, 64] {
        tx.send(SizedRecord::new(size), None).await.unwrap();
    }
    tx.flush().await.unwrap();

    let mut by_stage = [None, None];
    for _ in 0..2 {
        let (record, origin) = rx.next_with_origin().await.unwrap();
        let stage = match origin {
            ReadOrigin::Memory => 0,
            ReadOrigin::Disk => 1,
        };
        by_stage[stage] = Some(record);
    }
    let [Some(memory), Some(disk)] = by_stage else {
        panic!("expected one record from each stage");
    };
    assert_eq!(memory, SizedRecord::new(32));
    assert_eq!(disk, SizedRecord::new(64));
    acknowledge(memory).await;

    tokio::time::timeout(
        Duration::from_secs(1),
        rx.close(Some((ReadOrigin::Disk, 1))),
    )
    .await
    .unwrap()
    .unwrap();
    drop(rx);
    drop(disk);
    drop(tx);

    let (tx, rx) = config
        .build::<SizedRecord>(
            Some(dir.path().to_path_buf()),
            "overflow".into(),
            Span::none(),
        )
        .await
        .unwrap();
    drop(tx);
    let mut stream = rx.into_stream();
    assert_eq!(stream.next().await, Some(SizedRecord::new(64)));
    assert!(stream.next().await.is_none());
}
