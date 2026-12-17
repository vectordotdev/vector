//! Splitting records whose encoded form exceeds the maximum record size.

use std::{error, fmt, mem, time::Duration};

use bytes::{Buf, BufMut};
use tokio::time::timeout;
use vector_common::{
    byte_size_of::ByteSizeOf,
    finalization::{
        AddBatchNotifier, BatchNotifier, BatchStatus, BatchStatusReceiver, EventFinalizer,
        EventFinalizerGroups, EventFinalizers, Finalizable, GroupedFinalizable,
    },
};

use super::{
    create_buffer_v2_with_data_file_count_limit, create_buffer_v2_with_max_record_size_and_usage,
    get_corrected_max_record_size, get_minimum_data_file_size_for_record_payload, read_next_some,
};
use crate::{
    Bufferable, EventCount, WhenFull,
    encoding::{EncodeFailure, FixedEncodable},
    test::{install_tracing_helpers, with_temp_dir},
    topology::channel::{BufferSender, SenderAdapter},
    variants::disk_v2::{
        BufferReader, Filesystem, TryWriteOutcome, writer::split_oversized_record,
    },
};

/// Bytes of payload carried by a regular item in these tests.
const ITEM_LEN: u32 = 100;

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

/// A record over the limit only because of how many events it holds is written as several records.
#[tokio::test]
async fn item_over_the_record_limit_is_written_as_several_records() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Two regular items fit in a record; six do not.
            let max_record_size = get_corrected_max_record_size(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, mut reader, _ledger, usage) =
                create_buffer_v2_with_max_record_size_and_usage::<_, Batch>(
                    data_dir,
                    max_record_size,
                )
                .await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            sender
                .send(Batch::of(&[ITEM_LEN; 6]), None)
                .await
                .expect("send should succeed");
            sender.flush().await.expect("flush should succeed");

            assert_eq!(read_ids(&mut reader, 6).await, vec![0, 1, 2, 3, 4, 5]);
            let snapshot = usage.snapshot();
            assert_eq!(snapshot.received_event_count, 6);
            assert_eq!(
                snapshot.dropped_event_count, 0,
                "splitting means no event is lost to the record limit",
            );
        }
    })
    .await;
}

/// Only an event over the record limit on its own is dropped.
#[tokio::test]
async fn only_the_event_over_the_record_limit_is_dropped() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_record_size = get_corrected_max_record_size(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, mut reader, _ledger, usage) =
                create_buffer_v2_with_max_record_size_and_usage::<_, Batch>(
                    data_dir,
                    max_record_size,
                )
                .await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            // Item 1 alone is ten times the record limit.
            let oversized = u32::try_from(max_record_size * 10).unwrap();
            sender
                .send(Batch::of(&[ITEM_LEN, oversized, ITEM_LEN, ITEM_LEN]), None)
                .await
                .expect("send should succeed");
            sender.flush().await.expect("flush should succeed");

            assert_eq!(read_ids(&mut reader, 3).await, vec![0, 2, 3]);
            let snapshot = usage.snapshot();
            assert_eq!(
                snapshot.dropped_event_count, 1,
                "only the event that cannot fit a record on its own is dropped",
            );
        }
    })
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

/// A blocking send cancelled partway through a split record marks the unwritten events as errored.
#[tokio::test]
async fn cancelled_send_errors_the_unwritten_pieces() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_data_file_size =
                get_minimum_data_file_size_for_record_payload(&Batch::of(&[ITEM_LEN, ITEM_LEN]));
            let (writer, _reader, _ledger, _usage) = create_buffer_v2_with_data_file_count_limit::<
                _,
                Batch,
            >(data_dir, max_data_file_size, 3)
            .await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            // Nothing reads from the buffer, so the send waits for room until it is cancelled.
            let (batch, receivers) = Batch::of(&[ITEM_LEN; 16]).with_receivers();
            let send = timeout(Duration::from_millis(100), sender.send(batch, None)).await;
            assert!(send.is_err(), "the send should still be waiting for room");

            let mut statuses = Vec::new();
            for receiver in receivers {
                statuses.push(receiver.await);
            }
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
        }
    })
    .await;
}
