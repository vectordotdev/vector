//! Splitting records whose encoded form exceeds the maximum record size.

use std::{error, fmt, mem, path::PathBuf, sync::Arc, time::Duration};

use bytes::{Buf, BufMut};
use futures::future::join_all;
use tokio::time::timeout;
use vector_common::{
    byte_size_of::ByteSizeOf,
    finalization::{
        AddBatchNotifier, BatchNotifier, BatchStatus, BatchStatusReceiver, EventFinalizer,
        EventFinalizerGroups, EventFinalizers, Finalizable, GroupedFinalizable,
    },
};

use super::{
    create_buffer_v2_with_data_file_count_limit, create_buffer_v2_with_max_data_file_size,
    create_buffer_v2_with_max_record_size_and_usage, get_corrected_max_record_size,
    get_minimum_data_file_size_for_record_payload, read_next_some,
};
use crate::{
    Bufferable, EventCount, WhenFull,
    buffer_usage_data::BufferUsageHandle,
    encoding::{EncodeFailure, FixedEncodable},
    test::{acknowledge, install_tracing_helpers, with_temp_dir},
    topology::channel::{BufferSender, SenderAdapter},
    variants::disk_v2::{
        Buffer, BufferError, BufferReader, BufferWriter, DiskBufferConfigBuilder, Filesystem,
        Ledger, ProductionFilesystem, TryWriteOutcome, WriterError, common::MAX_FILE_ID,
        writer::split_oversized_record,
    },
};

/// Bytes of payload carried by a regular item in these tests.
const ITEM_LEN: u32 = 100;

async fn try_create_split_buffer(
    data_dir: PathBuf,
    max_record_size: usize,
) -> Result<
    (
        BufferWriter<Batch, ProductionFilesystem>,
        BufferReader<Batch, ProductionFilesystem>,
        Arc<Ledger<ProductionFilesystem>>,
    ),
    BufferError<Batch>,
> {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_record_size(max_record_size)
        .build()
        .expect("creating split buffer config should not fail");
    Buffer::<Batch>::from_config_inner(config, BufferUsageHandle::noop()).await
}

/// A batch of numbered items, each carrying `len` bytes of payload and its own finalizers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Batch {
    items: Vec<(u32, u32)>,
    finalizers: Vec<EventFinalizers>,
}

impl Batch {
    fn of(lens: &[u32]) -> Self {
        Self {
            items: (0u32..).zip(lens.iter().copied()).collect(),
            finalizers: vec![EventFinalizers::default(); lens.len()],
        }
    }

    /// Gives each item its own batch notifier, returning the receivers in item order.
    fn with_receivers(mut self) -> (Self, Vec<BatchStatusReceiver>) {
        let receivers = self
            .finalizers
            .iter_mut()
            .map(|finalizers| {
                let (batch, receiver) = BatchNotifier::new_with_receiver();
                finalizers.add(EventFinalizer::new(batch));
                receiver
            })
            .collect();
        (self, receivers)
    }

    fn ids(&self) -> Vec<u32> {
        self.items.iter().map(|(id, _)| *id).collect()
    }
}

impl AddBatchNotifier for Batch {
    fn add_batch_notifier(&mut self, batch: BatchNotifier) {
        for finalizers in &mut self.finalizers {
            finalizers.add(EventFinalizer::new(batch.clone()));
        }
    }
}

impl Finalizable for Batch {
    fn take_finalizers(&mut self) -> EventFinalizers {
        self.take_finalizer_groups().flatten()
    }

    fn take_finalizer_groups(&mut self) -> EventFinalizerGroups {
        self.finalizers.iter_mut().map(mem::take).collect()
    }
}

impl GroupedFinalizable for Batch {
    fn merge_finalizer_groups(&mut self, groups: EventFinalizerGroups) {
        for (finalizers, group) in self.finalizers.iter_mut().zip(groups.into_groups()) {
            finalizers.merge(group);
        }
    }
}

impl ByteSizeOf for Batch {
    fn size_of(&self) -> usize {
        self.encoded_size().expect("always known")
    }

    fn allocated_bytes(&self) -> usize {
        0
    }
}

impl EventCount for Batch {
    fn event_count(&self) -> usize {
        self.items.len()
    }
}

#[derive(Debug)]
struct CodecError;
impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl error::Error for CodecError {}

impl FixedEncodable for Batch {
    type EncodeError = CodecError;
    type DecodeError = CodecError;

    fn encode<B: BufMut>(self, buf: &mut B) -> Result<(), Self::EncodeError> {
        if buf.remaining_mut() < self.encoded_size().expect("always known") {
            return Err(CodecError);
        }
        buf.put_u32(u32::try_from(self.items.len()).unwrap());
        for (id, len) in self.items {
            buf.put_u32(id);
            buf.put_u32(len);
            buf.put_bytes(0xAA, len as usize);
        }
        Ok(())
    }

    fn decode<B: Buf>(mut buf: B) -> Result<Self, Self::DecodeError> {
        let count = buf.get_u32();
        let items: Vec<_> = (0..count)
            .map(|_| {
                let id = buf.get_u32();
                let len = buf.get_u32();
                buf.advance(len as usize);
                (id, len)
            })
            .collect();
        Ok(Self {
            finalizers: vec![EventFinalizers::default(); items.len()],
            items,
        })
    }

    fn encoded_size(&self) -> Option<usize> {
        Some(
            4 + self
                .items
                .iter()
                .map(|(_, len)| 8 + *len as usize)
                .sum::<usize>(),
        )
    }
}

impl Bufferable for Batch {
    fn encode_recoverable<B: BufMut>(
        self,
        buf: &mut B,
    ) -> Result<(), EncodeFailure<Self, CodecError>> {
        let required_len = self.encoded_size().expect("always known");
        if buf.remaining_mut() < required_len {
            return Err(EncodeFailure::TooLarge {
                value: self,
                required_len,
            });
        }
        FixedEncodable::encode(self, buf).map_err(EncodeFailure::Other)
    }

    fn split_off(&mut self, at: usize) -> Option<Self> {
        (0 < at && at < self.items.len()).then(|| Self {
            items: self.items.split_off(at),
            finalizers: self.finalizers.split_off(at),
        })
    }

    fn append(&mut self, mut other: Self) {
        self.items.append(&mut other.items);
        self.finalizers.append(&mut other.finalizers);
    }
}

/// Reads records until `expected` items have arrived, returning their ids in order.
async fn read_ids<FS>(reader: &mut BufferReader<Batch, FS>, expected: usize) -> Vec<u32>
where
    FS: Filesystem,
    FS::File: Unpin,
{
    let mut ids = Vec::new();
    while ids.len() < expected {
        let record = timeout(Duration::from_secs(5), read_next_some(reader))
            .await
            .expect("record should be readable");
        ids.extend(record.ids());
    }
    ids
}

/// Sends a batch and checks which items are read back and how many are dropped.
async fn assert_split_record(lens: &[u32], expected_ids: &[u32], expected_drops: u64) {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Two regular items fit in a record; larger batches are split.
            let max_record_size = get_corrected_max_record_size(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, mut reader, _ledger, usage) =
                create_buffer_v2_with_max_record_size_and_usage::<_, Batch>(
                    data_dir,
                    max_record_size,
                )
                .await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            sender
                .send(Batch::of(lens), None)
                .await
                .expect("send should succeed");
            sender.flush().await.expect("flush should succeed");

            assert_eq!(
                read_ids(&mut reader, expected_ids.len()).await,
                expected_ids
            );
            let snapshot = usage.snapshot();
            assert_eq!(snapshot.received_event_count, lens.len() as u64);
            assert_eq!(snapshot.dropped_event_count, expected_drops);
        }
    })
    .await;
}

/// A record over the limit only because of how many events it holds is written as several records.
#[tokio::test]
async fn item_over_the_record_limit_is_written_as_several_records() {
    assert_split_record(&[ITEM_LEN; 6], &[0, 1, 2, 3, 4, 5], 0).await;
}

/// Only an event over the record limit on its own is dropped.
#[tokio::test]
async fn only_the_event_over_the_record_limit_is_dropped() {
    // Item 1 alone exceeds the record limit, so only it is dropped.
    assert_split_record(
        &[ITEM_LEN, ITEM_LEN * 10, ITEM_LEN, ITEM_LEN],
        &[0, 2, 3],
        1,
    )
    .await;
}

/// A non-blocking send that runs out of room partway through a split record returns the unwritten
/// pieces as one record.
#[tokio::test]
async fn try_send_returns_the_unwritten_rest_of_a_split_item() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Each data file holds exactly one two-item record, and the buffer only a few files.
            let max_data_file_size =
                get_minimum_data_file_size_for_record_payload(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, mut reader, _ledger, _usage) =
                create_buffer_v2_with_data_file_count_limit::<_, Batch>(
                    data_dir,
                    max_data_file_size,
                    3,
                )
                .await;
            let mut adapter = SenderAdapter::from(writer);

            let outcome = adapter
                .try_send(Batch::of(&[ITEM_LEN; 16]))
                .await
                .expect("try_send should not fail");
            let TryWriteOutcome::Full(rest) = outcome else {
                panic!("sixteen items cannot all fit in a three-file buffer");
            };
            adapter.flush().await.expect("flush should succeed");

            let rest_ids = rest.ids();
            let first_unwritten = *rest_ids.first().expect("the rest is never empty");
            assert!(first_unwritten > 0, "some pieces should have been written");
            assert_eq!(
                rest_ids,
                (first_unwritten..16).collect::<Vec<_>>(),
                "the rest is every unwritten item, rejoined in order",
            );
            assert_eq!(
                read_ids(&mut reader, first_unwritten as usize).await,
                (0..first_unwritten).collect::<Vec<_>>(),
                "the written pieces are the items before the rest, in order",
            );
        }
    })
    .await;
}

/// A blocking send that runs out of room partway through a split record waits for the reader.
#[tokio::test]
async fn blocking_send_waits_for_room_between_pieces() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_data_file_size =
                get_minimum_data_file_size_for_record_payload(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, mut reader, _ledger, _usage) =
                create_buffer_v2_with_data_file_count_limit::<_, Batch>(
                    data_dir,
                    max_data_file_size,
                    3,
                )
                .await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            let send = async {
                sender
                    .send(Batch::of(&[ITEM_LEN; 16]), None)
                    .await
                    .expect("send should succeed");
                sender.flush().await.expect("flush should succeed");
            };
            let ((), ids) = timeout(Duration::from_secs(10), async {
                tokio::join!(send, read_ids(&mut reader, 16))
            })
            .await
            .expect("the send should complete as the reader frees room");

            assert_eq!(ids, (0..16).collect::<Vec<_>>());
        }
    })
    .await;
}

#[test]
fn oversized_record_splits_into_balanced_pieces() {
    let batch = Batch::of(&[ITEM_LEN; 10]);
    let encoded_len = batch.encoded_size().unwrap();

    let pieces = split_oversized_record(batch, encoded_len, encoded_len / 3);

    let pieces: Vec<_> = pieces.iter().rev().map(Batch::ids).collect();
    assert_eq!(
        pieces,
        vec![vec![0, 1], vec![2, 3, 4], vec![5, 6], vec![7, 8, 9]]
    );
}

/// A blocked split record marks only unwritten events as errored when cancelled or the reader closes.
async fn assert_unwritten_pieces_errored(close_reader: bool) {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_data_file_size =
                get_minimum_data_file_size_for_record_payload(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, reader, ledger, usage) = create_buffer_v2_with_data_file_count_limit::<
                _,
                Batch,
            >(data_dir, max_data_file_size, 3)
            .await;
            let mut sender = SenderAdapter::from(writer);

            // Nothing reads from the buffer, so the send waits after writing some pieces.
            let (batch, receivers) = Batch::of(&[ITEM_LEN; 16]).with_receivers();
            let mut send = Box::pin(sender.send(batch));
            assert!(
                timeout(Duration::from_millis(100), &mut send)
                    .await
                    .is_err(),
                "the send should still be waiting for room",
            );
            if close_reader {
                drop(reader);
                let outcome = timeout(Duration::from_secs(1), &mut send)
                    .await
                    .expect("closing the reader should unblock the send")
                    .expect("the send should not fail");
                assert!(matches!(outcome, TryWriteOutcome::Dropped));
            }
            drop(send);
            sender.flush().await.expect("flush should succeed");

            let statuses = join_all(receivers).await;
            let written = statuses
                .iter()
                .take_while(|status| **status == BatchStatus::Delivered)
                .count();
            assert!(written > 0, "some pieces should have been written");
            assert!(written < statuses.len(), "some pieces should be unwritten");
            assert!(
                statuses[written..]
                    .iter()
                    .all(|status| *status == BatchStatus::Errored),
                "every unwritten event is errored: {statuses:?}",
            );
            if close_reader {
                let snapshot = usage.snapshot();
                assert_eq!(snapshot.received_event_count, 16);
                assert_eq!(snapshot.dropped_event_count, (16 - written) as u64);
                assert_eq!(snapshot.dropped_event_count_intentional, 0);
                // Each unwritten item uses 108 bytes and each remaining piece adds a 4-byte header.
                let unwritten = (16 - written) as u64;
                let item_bytes = unwritten * u64::from(8 + ITEM_LEN);
                assert!(
                    (item_bytes + 4..=item_bytes + 4 * unwritten)
                        .contains(&snapshot.dropped_event_byte_size),
                );
                // Published written bytes remain in the ledger after the drops cancel out.
                assert_eq!(
                    snapshot.received_byte_size - snapshot.dropped_event_byte_size,
                    ledger.get_total_buffer_size(),
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn cancelled_send_errors_the_unwritten_pieces() {
    assert_unwritten_pieces_errored(false).await;
}

#[tokio::test]
async fn reader_closure_drops_only_the_unwritten_pieces() {
    assert_unwritten_pieces_errored(true).await;
}

/// A full file-ID ring blocks inside `try_write_record_inner` with a current and pending piece.
async fn assert_reader_closure_counts_current_and_pending(blocking: bool) {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();
        async move {
            let pair = Batch::of(&[ITEM_LEN, ITEM_LEN]);
            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&pair);
            let (mut writer, reader, _ledger) =
                create_buffer_v2_with_max_data_file_size::<_, Batch>(data_dir, max_data_file_size)
                    .await;

            // Leave one file for the first piece of the split batch.
            for _ in 0..MAX_FILE_ID - 1 {
                writer.write_record(pair.clone()).await.unwrap();
                writer.flush().await.unwrap();
            }
            let (batch, receivers) = Batch::of(&[ITEM_LEN; 6]).with_receivers();
            let mut write = Box::pin(async {
                if blocking {
                    writer.write_record(batch).await.map(drop)
                } else {
                    writer.try_write_record(batch).await.map(drop)
                }
            });
            assert!(
                timeout(Duration::from_millis(100), &mut write)
                    .await
                    .is_err()
            );
            drop(reader);
            let error = timeout(Duration::from_secs(1), &mut write)
                .await
                .expect("closing the reader should unblock the writer")
                .expect_err("the unwritten pieces should be returned as an error");
            assert_eq!(
                error,
                WriterError::ReaderClosed {
                    event_count: 4,
                    byte_size: 2 * u64::from(4 + 2 * (8 + ITEM_LEN)),
                },
            );
            drop(write);

            let statuses = join_all(receivers).await;
            assert_eq!(
                statuses,
                vec![
                    BatchStatus::Delivered,
                    BatchStatus::Delivered,
                    BatchStatus::Errored,
                    BatchStatus::Errored,
                    BatchStatus::Errored,
                    BatchStatus::Errored,
                ],
            );
        }
    })
    .await;
}

#[tokio::test]
async fn blocking_reader_closure_counts_current_and_pending() {
    assert_reader_closure_counts_current_and_pending(true).await;
}

#[tokio::test]
async fn nonblocking_reader_closure_counts_current_and_pending() {
    assert_reader_closure_counts_current_and_pending(false).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reader_ahead_recovery_accepts_split_record_boundaries() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_record_size = get_corrected_max_record_size(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (mut writer, mut reader, ledger, _usage) =
                create_buffer_v2_with_max_record_size_and_usage::<_, Batch>(
                    data_dir.clone(),
                    max_record_size,
                )
                .await;

            let bytes_written = writer
                .write_record(Batch::of(&[ITEM_LEN; 6]))
                .await
                .expect("split record write should succeed");
            assert!(bytes_written > 0);
            writer.flush().await.expect("writer flush should succeed");
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                7,
                "six items split into three two-event physical records with IDs 1..=6"
            );

            let first = timeout(Duration::from_secs(5), read_next_some(&mut reader))
                .await
                .expect("first split piece should be readable");
            assert_eq!(first.ids(), vec![0, 1]);
            acknowledge(first).await;
            tokio::task::yield_now().await;

            let second = timeout(Duration::from_secs(5), read_next_some(&mut reader))
                .await
                .expect("second split piece should be readable");
            assert_eq!(second.ids(), vec![2, 3]);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                2,
                "acknowledging split piece 0-1 must advance the durable checkpoint to ID 2"
            );
            let remaining_bytes = ledger.get_total_buffer_size();
            assert!(remaining_bytes > 0);
            drop(second);

            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.get_next_writer_file_id(), 1);
            ledger.increment_acked_reader_file_id();
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(
                ledger.get_current_reader_file_id(),
                ledger.get_next_writer_file_id()
            );
            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_split_buffer(data_dir, max_record_size),
            )
            .await
            .expect("split reader-ahead recovery must not hang")
            .expect("split reader-ahead recovery should succeed");
            assert_eq!(
                ledger.get_current_reader_file_id(),
                0,
                "the reader file checkpoint should rewind to the writer file"
            );
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                2,
                "the durable split-piece checkpoint should be preserved"
            );
            assert_eq!(ledger.state().get_next_writer_record_id(), 7);
            assert_eq!(
                ledger.get_total_buffer_size(),
                remaining_bytes,
                "unread split pieces accounting should survive recovery"
            );

            let third = timeout(Duration::from_secs(5), read_next_some(&mut reader))
                .await
                .expect("first recovered split piece should be readable");
            assert_eq!(
                third.ids(),
                vec![2, 3],
                "the acknowledged split piece 0-1 must not be redelivered"
            );
            acknowledge(third).await;
            tokio::task::yield_now().await;

            let fourth = timeout(Duration::from_secs(5), read_next_some(&mut reader))
                .await
                .expect("second recovered split piece should be readable");
            assert_eq!(fourth.ids(), vec![4, 5]);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                4,
                "acknowledging split piece 2-3 must advance the durable checkpoint to ID 4"
            );
            acknowledge(fourth).await;
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("split recovery EOF must not hang")
                .expect("split recovery EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("split recovery finalization must not hang")
                .expect("split recovery finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

#[tokio::test]
async fn split_record_checkpoint_inside_physical_piece_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_record_size = get_corrected_max_record_size(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (mut writer, reader, ledger, _usage) =
                create_buffer_v2_with_max_record_size_and_usage::<_, Batch>(
                    data_dir.clone(),
                    max_record_size,
                )
                .await;
            writer
                .write_record(Batch::of(&[ITEM_LEN; 6]))
                .await
                .expect("split record write should succeed");
            writer.flush().await.expect("writer flush should succeed");
            assert_eq!(ledger.state().get_next_writer_record_id(), 7);

            let writer_path = ledger.get_current_writer_data_file_path();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("split writer metadata should load")
                .len();

            // Test-only invalid state: checkpoint 3 falls inside split physical piece 3..=4.
            ledger.state().increment_last_reader_record_id(3);
            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let result = timeout(
                Duration::from_secs(5),
                try_create_split_buffer(data_dir.clone(), max_record_size),
            )
            .await
            .expect("split overlap recovery must not hang");
            let Err(error) = result else {
                panic!("checkpoint inside a split physical record must be rejected");
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("reader record checkpoint falls inside record 3..=4"),
                "{message}"
            );
            assert!(message.contains("reader record checkpoint 3"), "{message}");
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("split writer metadata should load")
                    .len(),
                writer_len_before,
                "rejecting an overlapping split checkpoint must not truncate the writer file"
            );

            let config = DiskBufferConfigBuilder::from_path(data_dir)
                .max_record_size(max_record_size)
                .build()
                .expect("creating split buffer config should not fail");
            let ledger = Arc::new(
                Ledger::load_or_create(config, BufferUsageHandle::noop())
                    .await
                    .expect("ledger should reload after rejected split recovery"),
            );
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.state().get_next_writer_record_id(), 7);
        }
    })
    .await;
}
