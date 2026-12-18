use bytes::{Buf, BufMut};
use memmap2::MmapMut;
use std::{
    io::{self, SeekFrom},
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};
use tokio::{
    fs::OpenOptions,
    io::{AsyncSeekExt, AsyncWriteExt},
    time::{Duration, timeout},
};
use tracing::Instrument;
use tracing_fluent_assertions::{Assertion, AssertionRegistry};
use vector_common::{
    byte_size_of::ByteSizeOf,
    finalization::{
        AddBatchNotifier, BatchNotifier, EventFinalizers, Finalizable, MergeFinalizable,
    },
};

use super::{
    create_buffer_v2_with_max_data_file_size, create_default_buffer_v2,
    create_default_buffer_v2_with_usage, get_corrected_max_record_size, reopen_and_drain,
};
use crate::{
    Bufferable, EventCount, assert_buffer_size, assert_enough_bytes_written,
    assert_file_does_not_exist_async, assert_file_exists_async,
    assert_reader_writer_v2_file_positions, await_timeout,
    encoding::{AsMetadata, Encodable},
    test::{SizedRecord, UndecodableRecord, acknowledge, install_tracing_helpers, with_temp_dir},
    variants::disk_v2::{ReaderError, backed_archive::BackedArchive, record::Record},
};

impl AsMetadata for u32 {
    fn into_u32(self) -> u32 {
        self
    }

    fn from_u32(value: u32) -> Option<Self> {
        if value < 32 { Some(value) } else { None }
    }
}

/// Byte length of the record length delimiter that a torn write leaves behind.
const TORN_TAIL_LEN: u64 = size_of::<u64>() as u64;

async fn data_file_size(data_file_path: &PathBuf) -> u64 {
    OpenOptions::new()
        .read(true)
        .open(data_file_path)
        .await
        .expect("open should not fail")
        .metadata()
        .await
        .expect("metadata should not fail")
        .len()
}

async fn corrupt_record_checksum(data_file_path: &PathBuf, record_start: usize, record_end: usize) {
    let data_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data_file_path)
        .await
        .expect("open should not fail");
    let std_data_file = data_file.into_std().await;
    // SAFETY: The test exclusively owns the file and mapping.
    let mut data_file_mmap =
        unsafe { MmapMut::map_mut(&std_data_file).expect("mmap should not fail") };
    drop(std_data_file);

    {
        let mut backed_record =
            BackedArchive::<_, Record>::from_backing(&mut data_file_mmap[record_start..record_end])
                .expect("archive should not fail");
        let record = backed_record.get_archive_mut();
        // SAFETY: Only the pinned checksum field is projected.
        let projected_checksum = unsafe { record.map_unchecked_mut(|record| &mut record.checksum) };
        *projected_checksum.get_mut() ^= 1 << 15;
    }

    data_file_mmap.flush().expect("flush should not fail");
}

#[tokio::test]
async fn startup_preserves_zero_length_record_for_reader_accounting() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;

            // Write a normal `SizedRecord` record.
            let bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let expected_data_file_len = bytes_written as u64;

            // Grab the current writer data file path, and then drop the writer/reader.  Once the
            // buffer is closed, we'll purposefully zero out the length delimiter, which should
            // make `RecordReader` angry.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(writer);
            drop(ledger);

            // Open the file and zero out the first four bytes.
            let mut data_file = OpenOptions::new()
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let pos = data_file
                .seek(SeekFrom::Start(0))
                .await
                .expect("seek should not fail");
            assert_eq!(0, pos);
            data_file
                .write_all(&[0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0])
                .await
                .expect("write should not fail");
            data_file.flush().await.expect("flush should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            // Now reopen the buffer. The complete zero-length frame remains part of occupancy until
            // the reader consumes it. The original payload no longer has a framing delimiter, so it
            // is still truncated as an unusable partial tail.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            let data_file = OpenOptions::new()
                .read(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            let zero_length_frame_bytes = 8;
            assert_eq!(zero_length_frame_bytes, metadata.len());
            assert_eq!(zero_length_frame_bytes, ledger.get_total_buffer_size());

            let read_error = reader.next().await.expect_err("read should fail");
            assert!(matches!(read_error, ReaderError::Deserialization { .. }));
            assert_eq!(0, ledger.get_total_buffer_size());

            writer.close();
            let final_read = reader.next().await.expect("read should not fail");
            assert_eq!(final_read, None);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_throws_error_when_finished_file_has_truncated_record_data() {
    // Right now, we _always_ assume the data is coming if we can at least read 8 bytes for the
    // length delimiter... but the point in the code where that happens is oblivious to the
    // higher-level reader/writer state, so if there was an error that lead to a data file ending
    // prematurely, the underlying reader would not be aware of this and would wait forever for
    // however many bytes.
    //
    // This is actually a higher-level problem insofar as we'll willingly continue trying to read
    // out a record even if there's only one byte left, because the contract is that when a data
    // file is done, and we've read all the records, there should be no bytes left over... which is
    // a reasonable invariant!
    //
    // If there's at least one more byte, though, or if there was a record that took up, say, 1000
    // bytes in theory but only 999 bytes got written and the writer has moved on, we'll sit there
    // forever waiting for that last byte before we move on to the next data file.
    //
    // Thus, what we want to test for is to ensure that when the writer _has_ moved on, and there's
    // not enough data to possibly continue, we correctly detect this situation and move on.  All of
    // our existing logic -- checking bytes read vs file size when deleting, checking record ID gap
    // when updating last read record ID -- should handle keeping the buffer size accurate as well
    // as detecting corrupted records, so there should be no issue there.
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a buffer with a smaller-than-normal data file size limit, just so that we can
            // force the writer to roll to another data file and then easily mess with the previous
            // data file.
            let (mut writer, _, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir.clone(), 172).await;

            // Write two smaller records, such that the first one fits entirely, and the second one
            // starts within the 128-byte zone but finishes over the limit, thus triggering data
            // file rollover.
            let first_record_size = 32;
            let first_bytes_written = writer
                .write_record(SizedRecord::new(first_record_size))
                .await
                .expect("write should not fail");
            let second_record_size = 33;
            let second_bytes_written = writer
                .write_record(SizedRecord::new(second_record_size))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let expected_first_data_file_len = first_bytes_written + second_bytes_written;
            let first_data_file_path = ledger.get_current_writer_data_file_path();

            // Make sure we're in the right state before doing a third write, which should land in
            // another data file.
            assert_buffer_size!(ledger, 2, expected_first_data_file_len);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // Do our third write, which should land in a new data file.
            let third_record_size = 34;
            let third_bytes_written = writer
                .write_record(SizedRecord::new(third_record_size))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            assert_buffer_size!(
                ledger,
                3,
                expected_first_data_file_len + third_bytes_written
            );
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            // Now drop the writer/ledger to close the buffer, so we can do some hackin' and
            // slashin' to the first data file. >:D
            drop(writer);
            drop(ledger);

            // Open the file and truncate it so that we can read the length delimiter of the second
            // record, but only part of the second record itself.
            let mut data_file = OpenOptions::new()
                .write(true)
                .open(&first_data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_first_data_file_len as u64, metadata.len());

            // Middle of the second record seems good.
            data_file
                .set_len((first_bytes_written + (second_bytes_written / 2)) as u64)
                .await
                .expect("truncating should not fail");
            data_file.flush().await.expect("flush should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            // Now reopen the buffer. Startup recovery truncates the torn tail of the first data
            // file to the last valid record boundary, so runtime sees the first valid record and
            // then the valid record in the next data file without surfacing the startup corruption
            // as a reader error.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            writer.close();
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            let data_file = OpenOptions::new()
                .read(true)
                .open(&first_data_file_path)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(first_bytes_written as u64, metadata.len());

            let first_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(first_read, Some(SizedRecord::new(first_record_size)));
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);
            acknowledge(first_read.unwrap()).await;

            let second_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(second_read, Some(SizedRecord::new(third_record_size)));
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);
            acknowledge(second_read.unwrap()).await;

            let final_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(final_read, None);
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);
        }
    })
    .await;
}

#[tokio::test]
async fn restart_advances_past_acknowledged_file_ending_in_complete_corrupt_record() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, reader, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir.clone(), 172).await;

            let first_bytes = writer
                .write_record(SizedRecord::new(32))
                .await
                .expect("first write should not fail");
            let corrupt_bytes = writer
                .write_record(SizedRecord::new(33))
                .await
                .expect("second write should not fail");
            writer.flush().await.expect("flush should not fail");
            let acknowledged_data_file_path = ledger.get_current_writer_data_file_path();

            writer
                .write_record(SizedRecord::new(34))
                .await
                .expect("third write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            // Model a crash after the record checkpoint reached the second file but before the
            // corresponding reader file checkpoint was flushed.
            ledger.state().increment_last_reader_record_id(3);
            ledger.flush().expect("ledger flush should not fail");

            drop(reader);
            drop(writer);
            drop(ledger);

            corrupt_record_checksum(
                &acknowledged_data_file_path,
                first_bytes,
                first_bytes + corrupt_bytes,
            )
            .await;

            let (_, _, ledger) = timeout(
                Duration::from_millis(500),
                create_default_buffer_v2::<_, SizedRecord>(data_dir),
            )
            .await
            .expect("buffer should reopen after traversing the acknowledged corrupt frame");

            assert_reader_writer_v2_file_positions!(ledger, 1, 1);
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn restart_counts_unread_leading_corrupt_record_in_reader_boundary_file() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, reader, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir.clone(), 172).await;

            writer
                .write_record(SizedRecord::new(32))
                .await
                .expect("first write should not fail");
            writer
                .write_record(SizedRecord::new(33))
                .await
                .expect("second write should not fail");
            writer.flush().await.expect("flush should not fail");

            let corrupt_bytes = writer
                .write_record(SizedRecord::new(34))
                .await
                .expect("corrupt write should not fail");
            let valid_record = SizedRecord::new(16);
            let valid_bytes = writer
                .write_record(valid_record.clone())
                .await
                .expect("valid write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            let reader_boundary_path = ledger.get_current_writer_data_file_path();

            // The records in file 0 are acknowledged, while file 1 is entirely unread. Leaving
            // the durable reader file checkpoint on file 0 models the supported file-checkpoint
            // lag that startup recovery must reconcile.
            ledger.state().increment_last_reader_record_id(2);
            ledger.flush().expect("ledger flush should not fail");

            drop(reader);
            drop(writer);
            drop(ledger);

            corrupt_record_checksum(&reader_boundary_path, 0, corrupt_bytes).await;

            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir, 172).await;
            assert_eq!(
                (corrupt_bytes + valid_bytes) as u64,
                ledger.get_total_buffer_size(),
                "recovery must count an unread leading corrupt frame"
            );

            writer.close();
            let corrupt_read = reader.next().await.expect_err("corrupt read should fail");
            assert!(matches!(corrupt_read, ReaderError::Checksum { .. }));
            assert_eq!(valid_bytes as u64, ledger.get_total_buffer_size());

            let valid_read = reader
                .next()
                .await
                .expect("valid read should not fail")
                .expect("valid record should remain readable");
            assert_eq!(valid_record, valid_read);
            acknowledge(valid_read).await;

            assert_eq!(
                None,
                reader.next().await.expect("final read should not fail")
            );
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn reader_close_persists_skipped_corrupt_record_before_unreturned_record() {
    let dir = tempfile::tempdir().unwrap();
    let (mut writer, mut reader, ledger) = create_default_buffer_v2(dir.path()).await;
    let mut record_ends = Vec::new();
    let mut end = 0;
    for size in [32, 33, 34] {
        end += writer.write_record(SizedRecord::new(size)).await.unwrap();
        record_ends.push(end);
    }
    writer.flush().await.unwrap();
    let data_file_path = ledger.get_current_writer_data_file_path();
    corrupt_record_checksum(&data_file_path, record_ends[0], record_ends[1]).await;

    let first = await_timeout!(reader.next(), 2).unwrap().unwrap();
    assert_eq!(first, SizedRecord::new(32));
    acknowledge(first).await;
    let bad_read = await_timeout!(reader.next(), 2).expect_err("read should fail");
    assert!(matches!(bad_read, ReaderError::Checksum { .. }));
    // The third record was read but never returned to a consumer.
    let unreturned = await_timeout!(reader.next(), 2).unwrap().unwrap();
    assert_eq!(unreturned, SizedRecord::new(34));

    timeout(Duration::from_secs(1), reader.close(1))
        .await
        .expect("close should not wait behind the skipped record")
        .unwrap();
    drop(reader);
    drop(unreturned);
    drop(writer);
    assert_eq!(
        reopen_and_drain::<SizedRecord>(dir.path(), ledger).await,
        vec![SizedRecord::new(34)]
    );
}

#[tokio::test]
async fn reader_skips_corrupted_record_and_continues_current_data_file() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, mut reader, ledger, usage) =
                create_default_buffer_v2_with_usage(data_dir.clone()).await;

            let first_record_size = 32;
            let first_bytes_written = writer
                .write_record(SizedRecord::new(first_record_size))
                .await
                .expect("write should not fail");
            let second_record_size = 33;
            let second_bytes_written = writer
                .write_record(SizedRecord::new(second_record_size))
                .await
                .expect("write should not fail");
            let third_record_size = 34;
            let third_bytes_written = writer
                .write_record(SizedRecord::new(third_record_size))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let initial_data_file_len =
                first_bytes_written + second_bytes_written + third_bytes_written;
            let data_file_path = ledger.get_current_writer_data_file_path();
            assert_buffer_size!(ledger, 3, initial_data_file_len);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // Flip only the checksum of the middle record. Its length delimiter and archive remain
            // valid, so the reader can consume exactly this frame and continue with the next one.
            let second_record_end = first_bytes_written + second_bytes_written;
            corrupt_record_checksum(&data_file_path, first_bytes_written, second_record_end).await;

            let first_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(first_read, Some(SizedRecord::new(first_record_size)));
            acknowledge(first_read.unwrap()).await;

            let bad_read = await_timeout!(reader.next(), 2).expect_err("read should fail");
            assert!(matches!(bad_read, ReaderError::Checksum { .. }));
            assert_eq!(
                third_bytes_written as u64,
                ledger.get_total_buffer_size(),
                "the acknowledged first record and corrupted second record should both be removed from byte occupancy"
            );
            let usage_snapshot = usage.snapshot();
            assert_eq!(0, usage_snapshot.dropped_event_count);
            assert_eq!(
                second_bytes_written as u64,
                usage_snapshot.dropped_event_byte_size,
                "the corrupt frame should leave usage byte occupancy when the reader drops it"
            );
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // The checksum error must not retire the file. Append another record to the same file
            // after the reader has skipped the corrupt frame.
            let fourth_record_size = 35;
            let fourth_bytes_written = writer
                .write_record(SizedRecord::new(fourth_record_size))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_eq!(
                (third_bytes_written + fourth_bytes_written) as u64,
                ledger.get_total_buffer_size()
            );
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            let third_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(third_read, Some(SizedRecord::new(third_record_size)));
            acknowledge(third_read.unwrap()).await;

            let fourth_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(fourth_read, Some(SizedRecord::new(fourth_record_size)));
            assert_eq!(
                fourth_bytes_written as u64,
                ledger.get_total_buffer_size(),
                "acknowledging the third record should leave only the fourth record occupied"
            );
            acknowledge(fourth_read.unwrap()).await;

            writer.close();
            let final_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(final_read, None);
            assert_eq!(0, ledger.get_total_buffer_size());
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);
        }
    })
    .await;
}

#[tokio::test]
async fn restart_preserves_valid_records_after_complete_corrupt_record() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let first_bytes = writer
                .write_record(SizedRecord::new(32))
                .await
                .expect("write should not fail");
            let corrupt_bytes = writer
                .write_record(SizedRecord::new(33))
                .await
                .expect("write should not fail");
            let third_bytes = writer
                .write_record(SizedRecord::new(34))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let data_file_path = ledger.get_current_writer_data_file_path();
            corrupt_record_checksum(&data_file_path, first_bytes, first_bytes + corrupt_bytes)
                .await;

            let first = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("first record should exist");
            acknowledge(first).await;
            assert!(matches!(
                reader.next().await,
                Err(ReaderError::Checksum { .. })
            ));

            let fourth_bytes = writer
                .write_record(SizedRecord::new(35))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            ledger.flush().expect("ledger flush should not fail");
            drop(writer);
            drop(reader);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            let expected_file_size = first_bytes + corrupt_bytes + third_bytes + fourth_bytes;
            assert_eq!(
                expected_file_size as u64,
                OpenOptions::new()
                    .read(true)
                    .open(data_file_path)
                    .await
                    .expect("open should not fail")
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );
            assert_eq!(
                (corrupt_bytes + third_bytes + fourth_bytes) as u64,
                ledger.get_total_buffer_size()
            );

            assert!(matches!(
                reader.next().await,
                Err(ReaderError::Checksum { .. })
            ));
            assert_eq!(
                (third_bytes + fourth_bytes) as u64,
                ledger.get_total_buffer_size()
            );
            let third = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("third record should survive restart");
            assert_eq!(SizedRecord::new(34), third);
            acknowledge(third).await;
            let fourth = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("fourth record should survive restart");
            assert_eq!(SizedRecord::new(35), fourth);
            acknowledge(fourth).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn restart_preserves_unread_record_after_acknowledged_corrupt_frame() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir.clone()).await;
            let corrupt_bytes = writer
                .write_record(SizedRecord::new(33))
                .await
                .expect("first write should not fail");
            let unread_record = SizedRecord::new(34);
            let unread_bytes = writer
                .write_record(unread_record.clone())
                .await
                .expect("second write should not fail");
            writer.flush().await.expect("flush should not fail");

            // Model a durable reader checkpoint after the first record without moving the reader's
            // file cursor, then corrupt that acknowledged frame. The following valid record starts
            // immediately after the checkpoint, proving that it is unread.
            ledger.state().increment_last_reader_record_id(1);
            ledger.flush().expect("ledger flush should not fail");
            let data_file_path = ledger.get_current_writer_data_file_path();

            drop(reader);
            drop(writer);
            drop(ledger);

            corrupt_record_checksum(&data_file_path, 0, corrupt_bytes).await;

            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            assert_eq!(
                unread_bytes as u64,
                ledger.get_total_buffer_size(),
                "only the unread record should occupy the recovered buffer"
            );

            let read = await_timeout!(reader.next(), 2)
                .expect("unread record should not fail")
                .expect("unread record should remain available after startup");
            assert_eq!(unread_record, read);
            assert_eq!(unread_bytes as u64, ledger.get_total_buffer_size());
            acknowledge(read).await;

            writer.close();
            assert_eq!(
                None,
                reader.next().await.expect("final read should not fail")
            );
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

// TODO: Add test that emulates "reader throws error when" such that we write three records, each to
// a separate data file, corrupt the write in the second data file, and make sure that we get our
// first and third record back and that after reading and acking the first and third record (plus
// one more read to trigger it) that we've deleted all three data files.

#[tokio::test]
async fn startup_preserves_complete_corrupt_record_and_later_valid_record() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;

            // Write two records and corrupt only the first one's archive. The second record proves
            // startup recovery can scan beyond a complete corrupt frame without deleting later
            // valid data.
            let first_bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");
            let second_bytes_written = writer
                .write_record(SizedRecord::new(65))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");

            let expected_data_file_len = first_bytes_written as u64 + second_bytes_written as u64;

            // Grab the current writer data file path, and then drop the writer/reader.  Once the
            // buffer is closed, we'll purposefully scramble the archived data -- but not the length
            // delimiter -- which should trigger `rkyv` to throw an error when we check the data.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(writer);
            drop(ledger);

            // Open the file and set the last eight bytes of the first record to something clearly
            // wrong/invalid, which should end up messing with the relative pointer stuff in the
            // archive.
            let mut data_file = OpenOptions::new()
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let target_pos = first_bytes_written as u64 - 8;
            let pos = data_file
                .seek(SeekFrom::Start(target_pos))
                .await
                .expect("seek should not fail");
            assert_eq!(target_pos, pos);
            data_file
                .write_all(&[0xd, 0xe, 0xa, 0xd, 0xb, 0xe, 0xe, 0xf])
                .await
                .expect("should not fail to write");
            data_file.flush().await.expect("flush should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            // Startup recovery preserves both complete frames and counts both byte spans. The
            // runtime reader then drops exactly the corrupt span and continues with the valid one.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            assert_eq!(expected_data_file_len, ledger.get_total_buffer_size());

            let data_file = OpenOptions::new()
                .read(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let read_error = reader.next().await.expect_err("read should fail");
            assert!(matches!(read_error, ReaderError::Deserialization { .. }));
            assert_eq!(second_bytes_written as u64, ledger.get_total_buffer_size());

            let valid_record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("valid record after corruption should remain readable");
            assert_eq!(SizedRecord::new(65), valid_record);
            acknowledge(valid_record).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn reader_throws_error_when_record_has_decoding_error() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir).await;

            // Write an `UndecodableRecord` record which will encode correctly, but always throw an
            // error when attempting to decode.
            let bytes_written = writer
                .write_record(UndecodableRecord)
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_eq!(bytes_written as u64, ledger.get_total_buffer_size());

            // Reading drops the record because its validated byte range cannot be decoded. Those
            // bytes cannot be acknowledged, so they must leave the logical buffer immediately.
            let read_result = reader.next().await;
            assert!(matches!(read_result, Err(ReaderError::Decode { .. })));
            assert_eq!(0, ledger.get_total_buffer_size());

            // Once the writer closes, the empty logical buffer must terminate instead of waiting
            // forever for bytes that were already dropped.
            drop(writer);
            let final_read = await_timeout!(reader.next(), 2).expect("read should not fail");
            assert_eq!(None, final_read);
        }
    })
    .await;
}

#[tokio::test]
async fn writer_preserves_complete_scrambled_last_record() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let writer_did_not_mark_for_skip = assertion_registry
                .build()
                .with_name("mark_for_skip")
                .with_parent_name("writer_preserves_complete_scrambled_last_record")
                .was_not_entered()
                .finalize();

            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let starting_writer_file_id = ledger.get_current_writer_file_id();
            let expected_final_write_data_file = ledger.get_next_writer_data_file_path();
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            // Write a `SizedRecord` record that we can scramble.  Since it will be the last record
            // in the data file, the writer should detect this error when the buffer is recreated,
            // even though it doesn't actually _emit_ anything we can observe when creating the
            // buffer... but it should trigger a call to `reset`, which we _can_ observe with
            // tracing assertions.
            let bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let expected_data_file_len = bytes_written as u64;

            // Grab the current writer data file path, and then drop the writer/reader.  Once the
            // buffer is closed, we'll purposefully scramble the archived data -- but not the length
            // delimiter -- which should trigger `rkyv` to throw an error when we check the data.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(writer);
            drop(ledger);

            writer_did_not_mark_for_skip.assert();

            // Open the file and set the last eight bytes of the record to something clearly
            // wrong/invalid, which should end up messing with the relative pointer stuff in the
            // archive.
            let mut data_file = OpenOptions::new()
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let target_pos = expected_data_file_len - 8;
            let pos = data_file
                .seek(SeekFrom::Start(target_pos))
                .await
                .expect("seek should not fail");
            assert_eq!(target_pos, pos);
            data_file
                .write_all(&[0xd, 0xe, 0xa, 0xd, 0xb, 0xe, 0xe, 0xf])
                .await
                .expect("write should not fail");
            data_file.flush().await.expect("flush should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            // Reopen without truncating the complete corrupt frame. The writer appends in the same
            // file, and the reader accounts for the corrupt bytes before returning the new record.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            writer_did_not_mark_for_skip.assert();
            assert_reader_writer_v2_file_positions!(ledger, 0, starting_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(expected_data_file_len, ledger.get_total_buffer_size());

            let data_file = OpenOptions::new()
                .read(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            // Do a simple write to ensure it continues in the current data file.
            let appended_bytes = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(ledger, 0, starting_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(
                expected_data_file_len + appended_bytes as u64,
                ledger.get_total_buffer_size()
            );

            let read_error = reader.next().await.expect_err("read should fail");
            assert!(matches!(read_error, ReaderError::Deserialization { .. }));
            assert_eq!(appended_bytes as u64, ledger.get_total_buffer_size());

            let appended_record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("appended record should remain readable");
            assert_eq!(SizedRecord::new(64), appended_record);
            acknowledge(appended_record).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    });

    let parent = trace_span!("writer_preserves_complete_scrambled_last_record");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn writer_preserves_complete_last_record_with_invalid_checksum() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let writer_did_not_mark_for_skip = assertion_registry
                .build()
                .with_name("mark_for_skip")
                .with_parent_name("writer_preserves_complete_last_record_with_invalid_checksum")
                .was_not_entered()
                .finalize();

            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let starting_writer_file_id = ledger.get_current_writer_file_id();
            let expected_final_write_data_file = ledger.get_next_writer_data_file_path();
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            // Write a `SizedRecord` record that we can scramble.  Since it will be the last record
            // in the data file, the writer should detect this error when the buffer is recreated,
            // even though it doesn't actually _emit_ anything we can observe when creating the
            // buffer... but it should trigger a call to `reset`, which we _can_ observe with
            // tracing assertions.
            let bytes_written = writer
                .write_record(SizedRecord::new(13))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let expected_data_file_len = bytes_written as u64;

            // Grab the current writer data file path, and then drop the writer/reader.  Once the
            // buffer is closed, we'll reload the record as a mutable archive so we can scramble the
            // data used by the checksum calculation, but not in a way that `rkyv` won't be able to
            // deserialize it.  This would simulate something more like a bit flip than a portion of
            // the data failing to be written entirely.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(writer);
            drop(ledger);

            writer_did_not_mark_for_skip.assert();

            // Open the file, mutably deserialize the record, and flip a bit in the checksum.
            let data_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let std_data_file = data_file.into_std().await;
            // SAFETY: The test exclusively owns the file and mapping.
            let record_mmap =
                unsafe { MmapMut::map_mut(&std_data_file).expect("mmap should not fail") };
            drop(std_data_file);

            let mut backed_record = BackedArchive::<_, Record>::from_backing(record_mmap)
                .expect("archive should not fail");
            let record = backed_record.get_archive_mut();

            // Just flip the 15th bit.  Should be enough. *shrug*
            {
                // SAFETY: Only the pinned checksum field is projected.
                let projected_checksum =
                    unsafe { record.map_unchecked_mut(|record| &mut record.checksum) };
                let projected_checksum = projected_checksum.get_mut();
                let new_checksum = *projected_checksum ^ (1 << 15);
                *projected_checksum = new_checksum;
            }

            // Flush the memory-mapped data file to disk and we're done with our modification.
            backed_record
                .get_backing_ref()
                .flush()
                .expect("flush should not fail");
            drop(backed_record);

            // Reopen without truncating the complete corrupt frame. The writer appends in the same
            // file, and the reader accounts for the corrupt bytes before returning the new record.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            writer_did_not_mark_for_skip.assert();
            assert_reader_writer_v2_file_positions!(ledger, 0, starting_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(expected_data_file_len, ledger.get_total_buffer_size());

            let data_file = OpenOptions::new()
                .read(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            // Do a simple write to ensure it continues in the current data file.
            let appended_bytes = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(ledger, 0, starting_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(
                expected_data_file_len + appended_bytes as u64,
                ledger.get_total_buffer_size()
            );

            let read_error = reader.next().await.expect_err("read should fail");
            assert!(matches!(read_error, ReaderError::Checksum { .. }));
            assert_eq!(appended_bytes as u64, ledger.get_total_buffer_size());

            let appended_record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("appended record should remain readable");
            assert_eq!(SizedRecord::new(64), appended_record);
            acknowledge(appended_record).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    });

    let parent = trace_span!("writer_preserves_complete_last_record_with_invalid_checksum");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn writer_detects_when_last_record_wasnt_flushed() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let marked_for_skip = assertion_registry
                .build()
                .with_name("mark_for_skip")
                .with_parent_name("writer_detects_when_last_record_wasnt_flushed")
                .was_entered()
                .finalize();

            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let starting_writer_file_id = ledger.get_current_writer_file_id();
            let expected_final_writer_file_id = ledger.get_next_writer_file_id();
            let expected_final_write_data_file = ledger.get_next_writer_data_file_path();
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            // Write a regular record so something is in the data file.
            let bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(bytes_written, SizedRecord, 64);
            writer.flush().await.expect("flush should not fail");

            // Now unsafely increment the next writer record ID, which will cause a divergence
            // between the actual data file and the ledger.  Specifically, the code will think that
            // a record was written but never flushed, given that the next writer record ID has
            // advanced.  This represents a "lost write"/"corrupted events" scenario, where we end
            // up reporting that we missed a bunch of events, either because we skipped a file or
            // a bunch of writes never fully made it to disk.
            let writer_next_record_id = ledger.state().get_next_writer_record_id();
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(writer_next_record_id + 1);
            }

            // Grab the current writer data file path, and then drop the writer/reader.
            drop(writer);
            drop(ledger);

            // We should not have seen a call to `mark_for_skip` yet.
            assert!(!marked_for_skip.try_assert());

            // Now reopen the buffer, which should trigger a `Writer::mark_for_skip` call which
            // instructs the writer to skip to the next data file, although this doesn't happen
            // until the first write is attempted.
            let (mut writer, _, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            marked_for_skip.assert();
            assert_reader_writer_v2_file_positions!(ledger, 0, starting_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            // Do a simple write to ensure it opens the next data file.
            let _bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(ledger, 0, expected_final_writer_file_id);
            assert_file_exists_async!(&expected_final_write_data_file);
        }
    });

    let parent = trace_span!("writer_detects_when_last_record_wasnt_flushed");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn writer_fast_forwards_when_last_record_was_flushed_but_id_wasnt_incremented() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let writer_did_not_call_reset = assertion_registry
                .build()
                .with_name("reset")
                .with_parent_name(
                    "writer_fast_forwards_when_last_record_was_flushed_but_id_wasnt_incremented",
                )
                .was_not_entered()
                .finalize();

            // Create a regular buffer, no customizations required.
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let starting_writer_next_record_id = ledger.state().get_next_writer_record_id();
            let expected_final_writer_file_id = ledger.get_current_writer_file_id();
            let expected_final_write_data_file = ledger.get_next_writer_data_file_path();
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            // Write a regular record so something is in the data file.
            let bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(bytes_written, SizedRecord, 64);
            writer.flush().await.expect("flush should not fail");
            let current_writer_data_file = ledger.get_current_writer_data_file_path();

            // Now unsafely decrement the next writer record ID, which will cause a divergence
            // between the actual data file and the ledger.  Specifically, the code will think that
            // a write made it to disk but that the process was stopped, or crashed, before it was
            // able to actually increment the writer next record ID, so a record ID will exist on
            // disk that it thinks should not exist, purely from the data we have in the ledger.
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(starting_writer_next_record_id);
            }

            // Grab the current writer data file path, and then drop the writer/reader.
            drop(writer);
            drop(ledger);

            writer_did_not_call_reset.assert();

            // Now reopen the buffer. The record may already have been acknowledged upstream, so
            // startup should preserve it and fast-forward the lazy writer checkpoint to match.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            writer_did_not_call_reset.assert();
            assert_reader_writer_v2_file_positions!(ledger, 0, expected_final_writer_file_id);
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(
                starting_writer_next_record_id + 1,
                ledger.state().get_next_writer_record_id()
            );
            assert_eq!(bytes_written as u64, ledger.get_total_buffer_size());

            let data_file = OpenOptions::new()
                .read(true)
                .open(&current_writer_data_file)
                .await
                .expect("open should not fail");
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(bytes_written as u64, metadata.len());

            let recovered_record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("record should be preserved");
            assert_eq!(SizedRecord::new(64), recovered_record);
            acknowledge(recovered_record).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    });

    let parent =
        trace_span!("writer_fast_forwards_when_last_record_was_flushed_but_id_wasnt_incremented");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn writer_recovers_durable_record_from_stale_next_file_checkpoint() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let record = SizedRecord::new(64);
            let max_data_file_size = get_corrected_max_record_size(&record) as u64;
            let (mut writer, _, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir.clone(), max_data_file_size)
                    .await;
            let checkpoint_writer_file_id = ledger.get_current_writer_file_id();
            let checkpoint_next_record_id = ledger.state().get_next_writer_record_id();

            let first_record_bytes = writer
                .write_record(record.clone())
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            let second_record_bytes = writer
                .write_record(record.clone())
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_eq!(
                checkpoint_next_record_id + 2,
                ledger.state().get_next_writer_record_id()
            );

            let successor_writer_file_id = ledger.get_current_writer_file_id();
            let successor_data_file_path = ledger.get_current_writer_data_file_path();
            assert_ne!(checkpoint_writer_file_id, successor_writer_file_id);
            OpenOptions::new()
                .read(true)
                // `sync_all` requires a write-capable handle on Windows.
                .write(true)
                .open(&successor_data_file_path)
                .await
                .expect("successor data file should exist")
                .sync_all()
                .await
                .expect("sync should not fail");

            // Model a crash after the successor data file was synchronized but before the writer
            // file ID and record ID were flushed to the ledger. The source may already have
            // checkpointed the second record, so startup must recover the successor file rather
            // than treating it as stale.
            while ledger.get_current_writer_file_id() != checkpoint_writer_file_id {
                ledger.state().increment_writer_file_id();
            }
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(checkpoint_next_record_id + 1);
            }
            ledger.flush().expect("ledger flush should not fail");
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir, max_data_file_size).await;
            assert_eq!(
                successor_writer_file_id,
                ledger.get_current_writer_file_id()
            );
            assert_eq!(
                checkpoint_next_record_id + 2,
                ledger.state().get_next_writer_record_id()
            );
            assert_eq!(
                (first_record_bytes + second_record_bytes) as u64,
                ledger.get_total_buffer_size()
            );
            assert_eq!(
                second_record_bytes as u64,
                OpenOptions::new()
                    .read(true)
                    .open(successor_data_file_path)
                    .await
                    .expect("successor data file should be preserved")
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );

            for _ in 0..2 {
                let recovered_record = reader
                    .next()
                    .await
                    .expect("read should not fail")
                    .expect("record should be preserved");
                assert_eq!(record, recovered_record);
                acknowledge(recovered_record).await;
            }

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn writer_fast_forwards_valid_prefix_before_truncating_torn_tail() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let starting_writer_next_record_id = ledger.state().get_next_writer_record_id();
            let first_bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            let second_bytes_written = writer
                .write_record(SizedRecord::new(65))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            let data_file_path = ledger.get_current_writer_data_file_path();

            // Model a crash after both records reached the data file but before either writer ID
            // was checkpointed, with the second record only partially surviving.
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(starting_writer_next_record_id);
            }
            drop(writer);
            drop(ledger);

            let data_file = OpenOptions::new()
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            data_file
                .set_len((first_bytes_written + (second_bytes_written / 2)) as u64)
                .await
                .expect("truncating should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            assert_eq!(
                starting_writer_next_record_id + 1,
                ledger.state().get_next_writer_record_id()
            );
            assert_eq!(first_bytes_written as u64, ledger.get_total_buffer_size());
            assert_eq!(
                first_bytes_written as u64,
                OpenOptions::new()
                    .read(true)
                    .open(data_file_path)
                    .await
                    .expect("open should not fail")
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );

            let recovered_record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("valid prefix record should be preserved");
            assert_eq!(SizedRecord::new(64), recovered_record);
            acknowledge(recovered_record).await;

            writer.close();
            assert_eq!(None, reader.next().await.expect("read should not fail"));
            assert_eq!(0, ledger.get_total_buffer_size());
        }
    })
    .await;
}

#[tokio::test]
async fn writer_truncates_complete_corrupt_record_proven_post_checkpoint() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let checkpoint_next_record_id = ledger.state().get_next_writer_record_id();
            let bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            let data_file_path = ledger.get_current_writer_data_file_path();

            // Model a crash after the frame reached disk but before its writer checkpoint advanced,
            // then corrupt the otherwise complete post-checkpoint frame.
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(checkpoint_next_record_id);
            }
            corrupt_record_checksum(&data_file_path, 0, bytes_written).await;
            drop(writer);
            drop(ledger);

            let (_, _, ledger) = create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            assert_eq!(
                checkpoint_next_record_id,
                ledger.state().get_next_writer_record_id()
            );
            assert_eq!(0, ledger.get_total_buffer_size());
            assert_eq!(
                0,
                OpenOptions::new()
                    .read(true)
                    .open(data_file_path)
                    .await
                    .expect("open should not fail")
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn writer_truncates_complete_corrupt_record_after_checkpointed_prefix() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, _, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            let initial_next_record_id = ledger.state().get_next_writer_record_id();
            let checkpointed_bytes = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            let post_checkpoint_bytes = writer
                .write_record(SizedRecord::new(65))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            let data_file_path = ledger.get_current_writer_data_file_path();

            // Keep only the first record in the durable checkpoint, then corrupt the complete
            // second frame. The first record's validated end ID proves where truncation belongs.
            // SAFETY: The test exclusively mutates the checkpoint.
            unsafe {
                ledger
                    .state()
                    .unsafe_set_writer_next_record_id(initial_next_record_id + 1);
            }
            corrupt_record_checksum(
                &data_file_path,
                checkpointed_bytes,
                checkpointed_bytes + post_checkpoint_bytes,
            )
            .await;
            drop(writer);
            drop(ledger);

            let (_, _, ledger) = create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            assert_eq!(checkpointed_bytes as u64, ledger.get_total_buffer_size());
            assert_eq!(
                checkpointed_bytes as u64,
                OpenOptions::new()
                    .read(true)
                    .open(data_file_path)
                    .await
                    .expect("open should not fail")
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_throws_error_when_record_is_undecodable_via_metadata() {
    static GET_METADATA_VALUE: AtomicU32 = AtomicU32::new(0);
    static CAN_DECODE_VALUE: AtomicU32 = AtomicU32::new(0);

    #[derive(Debug)]
    struct ControllableRecord(u8);

    impl Encodable for ControllableRecord {
        type Metadata = u32;
        type EncodeError = io::Error;
        type DecodeError = io::Error;

        fn get_metadata() -> Self::Metadata {
            GET_METADATA_VALUE.load(Ordering::Relaxed)
        }

        fn can_decode(metadata: Self::Metadata) -> bool {
            CAN_DECODE_VALUE.load(Ordering::Relaxed) == metadata
        }

        fn encode<B: BufMut>(self, buffer: &mut B) -> Result<(), Self::EncodeError> {
            buffer.put_u8(self.0);
            Ok(())
        }

        fn decode<B: Buf>(_: Self::Metadata, mut buffer: B) -> Result<Self, Self::DecodeError> {
            let b = buffer.get_u8();
            Ok(ControllableRecord(b))
        }
    }

    impl AddBatchNotifier for ControllableRecord {
        fn add_batch_notifier(&mut self, batch: BatchNotifier) {
            drop(batch); // We never check acknowledgements for this type
        }
    }

    impl Finalizable for ControllableRecord {
        fn take_finalizers(&mut self) -> EventFinalizers {
            EventFinalizers::DEFAULT
        }
    }

    impl MergeFinalizable for ControllableRecord {
        fn merge_finalizers(&mut self, _finalizers: EventFinalizers) {
            // We never check acknowledgements for this type.
        }
    }

    impl ByteSizeOf for ControllableRecord {
        fn allocated_bytes(&self) -> usize {
            0
        }
    }

    impl EventCount for ControllableRecord {
        fn event_count(&self) -> usize {
            1
        }
    }

    impl Bufferable for ControllableRecord {}

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, mut reader, _ledger) = create_default_buffer_v2(data_dir).await;

            // Write two `ControllableRecord` records which will encode with metadata matching our
            // starting metadata state.  We'll then make sure we can read the first one out before
            // tweaking the value underpinning the `can_decode` logic.
            writer
                .write_record(ControllableRecord(21))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            writer
                .write_record(ControllableRecord(86))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            // Write one more `ControllableRecord` record but with an adjusted metadata value that
            // we'll make sure doesn't correctly convert from `u32` to `T::Metadata`.  This is to
            // exercise the codepath where the flags don't even seem to be valid at all i.e. bits
            // are set that aren't even defined on the Vector side.
            GET_METADATA_VALUE.store(33, Ordering::Relaxed);
            writer
                .write_record(ControllableRecord(54))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");

            // Now try to read back the first record, which should return correctly:
            let first_read_result = reader.next().await;
            assert!(matches!(
                first_read_result,
                Ok(Some(ControllableRecord(21)))
            ));

            // And now try to read back the second record, but first, we'll tweak `CAN_DECODE_VALUE`
            // so that it doesn't match the metadata value the second record was encoded with, which
            // should cause an "incompatible" error:
            CAN_DECODE_VALUE.store(1, Ordering::Relaxed);
            let second_read_result = reader.next().await;
            assert!(matches!(second_read_result, Err(ReaderError::Incompatible { .. })));

            let ReaderError::Incompatible { reason: second_read_error_reason } = second_read_result.unwrap_err() else {
                panic!("error should be ReadError::Incompatible");
            };

            let expected_second_read_error_reason = format!("record metadata not supported (metadata: {:#036b})", 0_u32);
            assert_eq!(expected_second_read_error_reason, second_read_error_reason);

            // And finally we try to read back the third record, which shouldn't even get to the
            // `can_decode` step because the metadata value just couldn't be converted:
            // And now try to read back the second record, but first, we'll tweak `CAN_DECODE_VALUE`
            // so that it doesn't match the metadata value the second record was encoded with, which
            // should cause an "incompatible" error:
            let third_read_result = reader.next().await;
            assert!(matches!(third_read_result, Err(ReaderError::Incompatible { .. })));
            let ReaderError::Incompatible { reason: third_read_error_reason } = third_read_result.unwrap_err() else {
                panic!("error should be ReadError::Incompatible");
            };

            let expected_third_read_error_reason_prefix = "invalid metadata for";
            assert!(third_read_error_reason.starts_with(expected_third_read_error_reason_prefix),
                "error reason when metadata cannot be converted should start with 'metadata invalid for', got '{third_read_error_reason}' instead");
        }
    })
    .await;
}

struct ScrambledTestSetup {
    writer_did_not_mark_for_skip: Assertion,
    data_file_path: PathBuf,
    starting_writer_file_id: u16,
    expected_final_write_data_file: PathBuf,
    expected_data_file_len: u64,
}

async fn write_two_records_and_read_all_then_drop(
    data_dir: PathBuf,
    assertion_registry: &AssertionRegistry,
) -> ScrambledTestSetup {
    let writer_did_not_mark_for_skip = assertion_registry
        .build()
        .with_name("mark_for_skip")
        .with_parent_name("writer_and_reader_handle_when_last_record_has_scrambled_archive_data")
        .was_not_entered()
        .finalize();

    let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;

    let starting_writer_file_id = ledger.get_current_writer_file_id();
    let expected_final_write_data_file = ledger.get_next_writer_data_file_path();
    assert_file_does_not_exist_async!(&expected_final_write_data_file);

    let bytes_written_1 = writer
        .write_record(SizedRecord::new(64))
        .await
        .expect("write failed");
    let bytes_written_2 = writer
        .write_record(SizedRecord::new(68))
        .await
        .expect("write failed");
    writer.flush().await.expect("flush failed");
    writer.close();

    let expected_data_file_len = bytes_written_1 + bytes_written_2;

    let first_read = reader
        .next()
        .await
        .expect("read failed")
        .expect("missing record");
    assert_eq!(SizedRecord::new(64), first_read);
    acknowledge(first_read).await;

    let second_read = reader
        .next()
        .await
        .expect("read failed")
        .expect("missing record");
    assert_eq!(SizedRecord::new(68), second_read);
    acknowledge(second_read).await;

    let third_read = reader.next().await.expect("read failed");
    assert!(third_read.is_none());

    ledger.flush().expect("flush failed");

    ScrambledTestSetup {
        writer_did_not_mark_for_skip,
        data_file_path: ledger.get_current_writer_data_file_path(),
        starting_writer_file_id,
        expected_final_write_data_file,
        expected_data_file_len: expected_data_file_len as u64,
    }
}

#[tokio::test]
async fn writer_and_reader_handle_when_last_record_has_scrambled_archive_data() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let ScrambledTestSetup {
                writer_did_not_mark_for_skip,
                data_file_path,
                starting_writer_file_id,
                expected_final_write_data_file,
                expected_data_file_len,
            } = write_two_records_and_read_all_then_drop(data_dir.clone(), &assertion_registry)
                .await;

            writer_did_not_mark_for_skip.assert();

            // Open the file and set the last eight bytes of the record to something clearly
            // wrong/invalid, which should end up messing with the relative pointer stuff in the
            // archive.
            let mut data_file = OpenOptions::new()
                .write(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");

            // Just to make sure the data file matches our expected state before futzing with it.
            let metadata = data_file
                .metadata()
                .await
                .expect("metadata should not fail");
            assert_eq!(expected_data_file_len, metadata.len());

            let target_pos = expected_data_file_len - 8;
            let pos = data_file
                .seek(SeekFrom::Start(target_pos))
                .await
                .expect("seek should not fail");
            assert_eq!(target_pos, pos);
            data_file
                .write_all(&[0xd, 0xe, 0xa, 0xd, 0xb, 0xe, 0xe, 0xf])
                .await
                .expect("write should not fail");
            data_file.flush().await.expect("flush should not fail");
            data_file.sync_all().await.expect("sync should not fail");
            drop(data_file);

            // Reopen after corrupting an already acknowledged record. The complete frame remains
            // on disk, but recovery excludes it from unread occupancy because the durable reader
            // checkpoint proves that the frame was already traversed.
            let (mut writer, mut reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            writer_did_not_mark_for_skip.assert();
            assert_reader_writer_v2_file_positions!(
                ledger,
                starting_writer_file_id,
                starting_writer_file_id
            );
            assert_file_does_not_exist_async!(&expected_final_write_data_file);
            assert_eq!(0, ledger.get_total_buffer_size());

            let data_file = OpenOptions::new()
                .read(true)
                .open(&data_file_path)
                .await
                .expect("open should not fail");
            assert_eq!(
                expected_data_file_len,
                data_file
                    .metadata()
                    .await
                    .expect("metadata should not fail")
                    .len()
            );

            // At this point there are no unread bytes, so reader.next() should still wait.
            let result = timeout(Duration::from_millis(100), reader.next()).await;
            assert!(result.is_err(), "expected reader.next() to time out");

            // Do a simple write to ensure it appends to the current data file.
            let _bytes_written = writer
                .write_record(SizedRecord::new(72))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_reader_writer_v2_file_positions!(
                ledger,
                starting_writer_file_id,
                starting_writer_file_id
            );
            assert_file_does_not_exist_async!(&expected_final_write_data_file);

            let read = reader
                .next()
                .await
                .expect("should not fail to read record")
                .expect("should contain first record");
            assert_eq!(SizedRecord::new(72), read);
            assert_reader_writer_v2_file_positions!(
                ledger,
                starting_writer_file_id,
                starting_writer_file_id
            );
            acknowledge(read).await;
        }
    });

    let parent =
        trace_span!("writer_and_reader_handle_when_last_record_has_scrambled_archive_data");
    fut.instrument(parent.or_current()).await;
}

/// Regression test for <https://github.com/vectordotdev/vector/issues/18336>
///
/// # Bug Description
///
/// When a Vector process is killed mid-write (e.g., by OOM killer), it may leave a partial write
/// at the end of a disk buffer data file. A "partial write" here means the 8-byte length delimiter
/// was flushed to disk but the actual record data was not (because it was still in the OS page
/// cache or the writer's internal buffer when the process died).
///
/// Historically, on restart `validate_last_write()` detected the corrupted tail and marked the
/// writer to lazily skip to the next data file, without advancing the ledger's writer file ID. A
/// reader that had valid but unacknowledged records before the partial write would deliver those
/// records, reach the torn tail while still on the writer's current (unfinalized) file, and
/// busy-spin forever inside `try_next_record` waiting for bytes that would never arrive -- pinning
/// a core at 100% and wedging the sink so it stopped forwarding data entirely.
///
/// # Recovery Behavior Under Test
///
/// Startup recovery (see `checkpoint_recovery.rs`, added in #25845) now reconciles data files
/// against the durable ledger checkpoints before normal reads begin: `validate_last_write()`
/// detects the undecodable tail, and `reconcile_current_data_file_with_checkpoint()` truncates it
/// at the last complete record boundary. The torn tail is therefore gone before the reader can
/// ever observe it, and the writer continues appending to the same data file.
///
/// This test asserts both halves of that behavior:
///
/// 1. The data file shrinks back to the last complete record boundary across the restart. This
///    pins the mechanism directly -- before the fix the torn tail survived recovery and the file
///    stayed oversized.
/// 2. The end-to-end symptom from the issue report is gone: after restarting on a buffer with
///    valid-but-unread records followed by a torn tail, the reader delivers the existing records
///    and then resumes delivering newly written records, instead of wedging forever.
#[tokio::test]
async fn reader_resumes_after_restart_with_torn_tail_beyond_unread_records() {
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a buffer and write two records (A and B), flushing both to disk. Neither is
            // acknowledged, so both remain unread after restart.
            let (mut writer, reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;

            let bytes_a = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write A should not fail");
            writer.flush().await.expect("flush should not fail");

            let bytes_b = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write B should not fail");
            writer.flush().await.expect("flush should not fail");

            // The size the data file must return to once recovery truncates the torn tail.
            let clean_data_file_size = (bytes_a + bytes_b) as u64;

            // Flush the ledger so both records are covered by the durable writer checkpoint.
            ledger.flush().expect("should not fail to flush ledger");

            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(reader);
            drop(writer);
            drop(ledger);

            // Simulate a process crash: append only the 8-byte length delimiter of a new record,
            // with no record data following. The value 1024 claims "1024 bytes of data follow",
            // but nothing does. This mimics what happens when the OS flushes the write buffer
            // partially before the process is killed.
            {
                let mut data_file = OpenOptions::new()
                    .append(true)
                    .open(&data_file_path)
                    .await
                    .expect("should not fail to open data file for appending");
                let fake_record_length: u64 = 1024;
                data_file
                    .write_all(&fake_record_length.to_be_bytes())
                    .await
                    .expect("should not fail to write fake length delimiter");
                data_file.flush().await.expect("flush should not fail");
                data_file.sync_all().await.expect("sync should not fail");
            }

            // Both complete records must be on disk before the torn tail, otherwise the rest of
            // this test is not exercising the scenario it describes.
            assert_eq!(
                clean_data_file_size + TORN_TAIL_LEN,
                data_file_size(&data_file_path).await,
                "data file should hold both complete records plus the torn tail"
            );

            // Reopen the buffer, simulating a process restart. Startup recovery truncates the torn
            // tail at the last complete record boundary and leaves the writer positioned to append
            // new records to the same data file.
            let (mut writer, mut reader, _) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;

            // Startup recovery must have truncated the torn tail back to the last complete record
            // boundary. This is the mechanism that prevents the original hang: with the tail gone,
            // the reader can never observe a length delimiter promising bytes that never arrive.
            // Before the upstream fix, the tail survived recovery and the file stayed oversized.
            assert_eq!(
                clean_data_file_size,
                data_file_size(&data_file_path).await,
                "startup recovery should truncate the torn tail from the data file"
            );

            // The valid-but-unread records A and B must be delivered normally.
            let read_a = await_timeout!(reader.next(), 2)
                .expect("reading record A should not fail")
                .expect("record A should be present");
            assert_eq!(read_a, SizedRecord::new(64));

            let read_b = await_timeout!(reader.next(), 2)
                .expect("reading record B should not fail")
                .expect("record B should be present");
            assert_eq!(read_b, SizedRecord::new(64));

            // Write a new record after the restart. With the original bug, the reader was busy-
            // spinning at the torn tail and would never observe this write: the sink wedged and
            // stopped forwarding data (the symptom reported in #18336). Recovery must instead let
            // the reader pick up new records promptly.
            writer
                .write_record(SizedRecord::new(96))
                .await
                .expect("write C should not fail");
            writer.flush().await.expect("flush should not fail");

            let read_c = await_timeout!(reader.next(), 2)
                .expect("reader must resume delivering records after restart with a torn tail")
                .expect("record C should be present");
            assert_eq!(read_c, SizedRecord::new(96));

            drop(reader);
            drop(writer);
        }
    });

    fut.await;
}
