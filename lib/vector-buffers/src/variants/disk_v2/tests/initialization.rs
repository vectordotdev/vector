use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::time::timeout;
use tracing::Instrument;

use crate::{
    assert_reader_last_writer_next_positions,
    buffer_usage_data::BufferUsageHandle,
    test::{MultiEventRecord, SizedRecord, acknowledge, install_tracing_helpers, with_temp_dir},
    variants::disk_v2::{
        Buffer, BufferError, BufferReader, BufferWriter, DiskBufferConfig, DiskBufferConfigBuilder,
        Filesystem, Ledger, ProductionFilesystem,
        tests::{create_default_buffer_v2, read_next_some, set_file_length},
        writer::RecordWriter,
    },
};

#[tokio::test]
async fn reader_doesnt_block_from_partial_write_on_last_record() {
    // When initializing, the reader will be catching up to the last record it read, which involves
    // reading individual records in the current reader data file until a record is returned whose
    // record ID matches the "last record ID read" field from the ledger.
    //
    // However, if the last record read by the reader was never fully synced to disk, we could be
    // left with a partial write: enough data to read the length delimiter, but not enough data to
    // actually read as many bytes as are indicated by said length delimiter.
    //
    // This would leave us waiting forever for bytes that will never come, because the writer isn't
    // going to do anything, as we're in initialization.
    //
    // This test ensures that if we hit a partial write during initialization, we correctly avoid
    // sitting around forever, waiting for a write that isn't coming.
    let _a = install_tracing_helpers();

    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;

            // Write a record, and then read it and acknowledge it. This puts the buffer into a
            // state where there's data in the current data file, and the ledger has a non-zero
            // record ID for where it thinks the reader needs to be. This ensures that the reader
            // actually does at least one call to `Reader::next` during `Reader::seek_to_next_record`.
            let first_bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");
            writer.close();

            let first_read = reader
                .next()
                .await
                .expect("should not fail to read record")
                .expect("should contain first record");
            assert_eq!(SizedRecord::new(64), first_read);
            acknowledge(first_read).await;

            let second_read = reader.next().await.expect("should not fail to read record");
            assert!(second_read.is_none());

            ledger.flush().expect("should not fail to flush ledger");

            // Grab the current writer data file path before dropping the buffer.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(reader);
            drop(writer);
            drop(ledger);

            // Open the data file and drop the last eight bytes of the record, which will ensure
            // that there is less data available to read than the number of bytes indicated by the
            // record's length delimiter.
            let initial_len = first_bytes_written as u64;
            let target_len = initial_len - 8;
            set_file_length(&data_file_path, initial_len, target_len)
                .await
                .expect("should not fail to truncate data file");

            // Now reopen the buffer, which should complete in a timely fashion without an immediate error.
            let reopen = timeout(
                Duration::from_millis(500),
                create_default_buffer_v2::<_, SizedRecord>(data_dir),
            )
            .await;
            assert!(
                reopen.is_ok(),
                "failed to reopen buffer in a timely fashion; likely deadlock"
            );
        }
    });

    let parent = trace_span!("reader_doesnt_block_from_partial_write_on_last_record");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn reader_doesnt_block_when_ahead_of_last_record_in_current_data_file() {
    // When initializing, the reader will be catching up to the last record it read, which involves
    // reading individual records in the current reader data file until a record is returned whose
    // record ID matches the "last record ID read" field from the ledger.
    //
    // If the current data file contains a valid last record when we initialize, but that last
    // record is _behind_ the last record read as tracked by the ledger, then we need to ensure we
    // can break out of the catch-up loop when we get to the end of the current data file.
    //
    // Our existing logic for corrupted event detection, and the writer's own initialization logic,
    // will emit an error message when we realize that data is missing based on record ID gaps.
    let _a = install_tracing_helpers();

    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create a regular buffer, no customizations required.
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;

            // Write two records, and then read and acknowledge both.
            //
            // This puts the buffer into a state where there's data in the current data file, and
            // the ledger has a non-zero record ID for where it thinks the reader needs to be. This
            // ensures that the reader actually does at least two calls to `Reader::next` during
            // `Reader::seek_to_next_record`, which is necessary to ensure that the reader leaves
            // the default state of `self.last_reader_record_id == 0`.
            let first_bytes_written = writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");

            let second_bytes_written = writer
                .write_record(SizedRecord::new(68))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");

            writer.close();

            let first_read = reader
                .next()
                .await
                .expect("should not fail to read record")
                .expect("should contain first record");
            assert_eq!(SizedRecord::new(64), first_read);
            acknowledge(first_read).await;

            let second_read = reader
                .next()
                .await
                .expect("should not fail to read record")
                .expect("should contain first record");
            assert_eq!(SizedRecord::new(68), second_read);
            acknowledge(second_read).await;

            let third_read = reader.next().await.expect("should not fail to read record");
            assert!(third_read.is_none());

            ledger.flush().expect("should not fail to flush ledger");

            // Grab the current writer data file path before dropping the buffer.
            let data_file_path = ledger.get_current_writer_data_file_path();
            drop(reader);
            drop(writer);
            drop(ledger);

            // Open the data file and truncate the second record. This will ensure that the reader
            // hits EOF after the first read, which we need to do in order to exercise the logic
            // that breaks out of the loop.
            let initial_len = first_bytes_written as u64 + second_bytes_written as u64;
            let target_len = first_bytes_written as u64;
            set_file_length(&data_file_path, initial_len, target_len)
                .await
                .expect("should not fail to truncate data file");

            // Now reopen the buffer, which should complete in a timely fashion without an immediate error.
            let reopen = timeout(
                Duration::from_millis(500),
                create_default_buffer_v2::<_, SizedRecord>(data_dir),
            )
            .await;
            assert!(
                reopen.is_ok(),
                "failed to reopen buffer in a timely fashion; likely deadlock"
            );
        }
    });

    let parent = trace_span!("reader_doesnt_block_when_ahead_of_last_record_in_current_data_file");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn restart_aligns_writer_with_reader_checkpoint_one_file_ahead() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer, reader, ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir.clone()).await;
            let previous_writer_file_id = ledger.get_current_writer_file_id();
            let reader_file_id = ledger.get_next_writer_file_id();

            // Model the durable state left when the reader abandons the writer's current file and
            // advances to the next file before the writer rolls there.
            ledger.increment_acked_reader_file_id();
            ledger.flush().expect("ledger flush should not fail");
            assert_eq!(reader_file_id, ledger.get_current_reader_file_id());
            assert_eq!(previous_writer_file_id, ledger.get_current_writer_file_id());
            assert!(
                !tokio::fs::try_exists(ledger.get_current_reader_data_file_path())
                    .await
                    .expect("checking reader data file should not fail")
            );

            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_millis(500),
                create_default_buffer_v2::<_, SizedRecord>(data_dir),
            )
            .await
            .expect("reader-ahead buffer should reopen without deadlocking");

            assert_eq!(reader_file_id, ledger.get_current_reader_file_id());
            assert_eq!(reader_file_id, ledger.get_current_writer_file_id());
            assert_eq!(0, ledger.get_total_buffer_size());

            writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            let record = reader
                .next()
                .await
                .expect("read should not fail")
                .expect("record should be present");
            assert_eq!(SizedRecord::new(64), record);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_does_not_acknowledge_records_replayed_during_initialization() {
    // When initializing, the reader replays the already-acknowledged records in its current data
    // file to reposition itself (`seek_to_next_record`). Those records are dropped, never
    // delivered, so they must not produce acknowledgements of their own: unclaimed
    // acknowledgements would be credited to the next records read, moving the ledger past records
    // that were read but never acknowledged. A crash at that point would skip those records on the
    // next start.
    let _a = install_tracing_helpers();

    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Write four records, read the first three and acknowledge only the first two. Reading
            // the third record applies the two acknowledgements to the ledger.
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            for size in 61..=64 {
                writer
                    .write_record(SizedRecord::new(size))
                    .await
                    .expect("should not fail to write");
            }
            writer.flush().await.expect("flush should not fail");

            for size in 61..=62 {
                let record = read_next_some(&mut reader).await;
                assert_eq!(SizedRecord::new(size), record);
                acknowledge(record).await;
            }
            let in_flight = read_next_some(&mut reader).await;
            assert_eq!(SizedRecord::new(63), in_flight);
            assert_reader_last_writer_next_positions!(ledger, 2, 5);

            // Stop without acknowledging the third record, as a crash would.
            ledger.flush().expect("should not fail to flush ledger");
            drop(in_flight);
            drop(reader);
            drop(writer);
            drop(ledger);
            tokio::task::yield_now().await;

            // Restart: the reader replays the first two records to reposition itself, then reads
            // the third and fourth records again. Only the third is acknowledged before the next
            // read applies acknowledgements.
            let (mut writer, mut reader, ledger) = create_default_buffer_v2(data_dir.clone()).await;
            tokio::task::yield_now().await;
            let third = read_next_some(&mut reader).await;
            assert_eq!(SizedRecord::new(63), third);
            let fourth = read_next_some(&mut reader).await;
            assert_eq!(SizedRecord::new(64), fourth);
            acknowledge(third).await;

            writer
                .write_record(SizedRecord::new(65))
                .await
                .expect("should not fail to write");
            writer.flush().await.expect("flush should not fail");
            let fifth = read_next_some(&mut reader).await;
            assert_eq!(SizedRecord::new(65), fifth);
            assert_reader_last_writer_next_positions!(ledger, 3, 6);

            // Stop again without acknowledging the fourth and fifth records: the next start must
            // resume with the fourth record.
            ledger.flush().expect("should not fail to flush ledger");
            drop(fourth);
            drop(fifth);
            drop(reader);
            drop(writer);
            drop(ledger);
            tokio::task::yield_now().await;

            let (_writer, mut reader, _ledger) =
                create_default_buffer_v2::<_, SizedRecord>(data_dir).await;
            let resumed = read_next_some(&mut reader).await;
            assert_eq!(SizedRecord::new(64), resumed);
        }
    });

    let parent = trace_span!("reader_does_not_acknowledge_records_replayed_during_initialization");
    fut.instrument(parent.or_current()).await;
}

// The disk-v2 unit-test build caps `MAX_FILE_ID` at 6, so the 67/68 file IDs reported in
// https://github.com/vectordotdev/vector/issues/27326 are modeled as writer file 1 / reader file 2.
// The record IDs are the reported ones.
const WRITER_FILE_ID: u16 = 1;
const READER_FILE_ID: u16 = 2;
const REPORTED_READER_LAST: u64 = 944_257_192_911;
const REPORTED_WRITER_NEXT: u64 = 944_257_287_375;
const REPORTED_RECORDS: [(u64, u32); 3] = [
    (REPORTED_READER_LAST, 1),
    (REPORTED_READER_LAST + 1, 90_000),
    (REPORTED_READER_LAST + 90_001, 4_463),
];

fn reader_ahead_config(data_dir: PathBuf) -> DiskBufferConfig<ProductionFilesystem> {
    DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(250_000)
        .max_record_size(250_000)
        .build()
        .expect("creating buffer config should not fail")
}

async fn file_len(path: &Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .expect("metadata should load")
        .len()
}

/// Persists a ledger whose reader file ID is one ahead of the writer file ID, with `records`, given
/// as `(record ID, event count)`, in the writer file. The reader file is never created, and neither
/// is the writer file when `records` is empty. Returns the writer file path and its size after each
/// record.
async fn prepare_reader_ahead_state(
    data_dir: PathBuf,
    records: &[(u64, u32)],
    reader_last_record_id: u64,
    writer_next_record_id: u64,
) -> (PathBuf, Vec<u64>) {
    let ledger = Ledger::load_or_create(reader_ahead_config(data_dir), BufferUsageHandle::noop())
        .await
        .expect("ledger should load");
    for _ in 0..WRITER_FILE_ID {
        ledger.state().increment_writer_file_id();
    }
    for _ in 0..READER_FILE_ID {
        ledger.increment_acked_reader_file_id();
    }
    // SAFETY: The test exclusively owns the ledger.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .state()
        .increment_last_reader_record_id(reader_last_record_id);
    ledger.flush().expect("ledger flush should not fail");

    let writer_path = ledger.get_data_file_path(WRITER_FILE_ID);
    let mut record_ends = Vec::new();
    if !records.is_empty() {
        let data_file = ledger
            .filesystem()
            .open_file_writable_atomic(&writer_path)
            .await
            .expect("data file should be created");
        let mut writer = RecordWriter::new(
            data_file,
            0,
            ledger.config().write_buffer_size,
            ledger.config().max_data_file_size,
            ledger.config().max_record_size,
        );
        let mut file_size = 0;
        for &(record_id, events) in records {
            let (written, _) = writer
                .write_record(record_id, MultiEventRecord::new(events))
                .await
                .expect("record write should not fail");
            file_size += written as u64;
            record_ends.push(file_size);
        }
        writer.flush().await.expect("flush should not fail");
        writer.sync_all().await.expect("sync should not fail");
    }

    (writer_path, record_ends)
}

type MultiEventBuffer = (
    BufferWriter<MultiEventRecord, ProductionFilesystem>,
    BufferReader<MultiEventRecord, ProductionFilesystem>,
    Arc<Ledger<ProductionFilesystem>>,
);

async fn start_reader_ahead_buffer(
    data_dir: PathBuf,
) -> Result<MultiEventBuffer, BufferError<MultiEventRecord>> {
    timeout(
        Duration::from_secs(5),
        Buffer::from_config_inner(reader_ahead_config(data_dir), BufferUsageHandle::noop()),
    )
    .await
    .expect("startup must not hang")
}

#[tokio::test]
async fn reader_ahead_recovers_reported_state() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, record_ends) = prepare_reader_ahead_state(
                data_dir.clone(),
                &REPORTED_RECORDS,
                REPORTED_READER_LAST,
                REPORTED_WRITER_NEXT,
            )
            .await;
            let [_, second, third] = REPORTED_RECORDS.map(|(_, n)| MultiEventRecord::new(n));

            // Read both unread records, then stop without acknowledging them, as a crash would.
            let (writer, mut reader, ledger) = start_reader_ahead_buffer(data_dir.clone())
                .await
                .expect("startup should succeed");
            assert_eq!(WRITER_FILE_ID, ledger.get_current_reader_file_id());
            assert_eq!(WRITER_FILE_ID, ledger.get_current_writer_file_id());
            assert_eq!(
                record_ends[2] - record_ends[0],
                ledger.get_total_buffer_size()
            );
            assert_eq!(record_ends[2], file_len(&writer_path).await);
            tokio::task::yield_now().await;
            assert_eq!(second, read_next_some(&mut reader).await);
            assert_eq!(third, read_next_some(&mut reader).await);
            assert_reader_last_writer_next_positions!(
                ledger,
                REPORTED_READER_LAST,
                REPORTED_WRITER_NEXT
            );
            ledger.flush().expect("ledger flush should not fail");
            drop(reader);
            drop(writer);
            drop(ledger);

            // The rewound checkpoint was persisted, and both records are still unread.
            let (mut writer, mut reader, ledger) = start_reader_ahead_buffer(data_dir)
                .await
                .expect("restart should succeed");
            assert_eq!(WRITER_FILE_ID, ledger.get_current_reader_file_id());
            let record = read_next_some(&mut reader).await;
            assert_eq!(second, record);
            acknowledge(record).await;
            let record = read_next_some(&mut reader).await;
            assert_eq!(third, record);
            assert_reader_last_writer_next_positions!(
                ledger,
                REPORTED_READER_LAST + 90_000,
                REPORTED_WRITER_NEXT
            );
            acknowledge(record).await;

            // The writer then rolls over to the file that the reader was waiting for.
            let rollover = MultiEventRecord::new(180_000);
            writer
                .write_record(rollover.clone())
                .await
                .expect("write should not fail");
            writer.flush().await.expect("flush should not fail");
            assert_eq!(READER_FILE_ID, ledger.get_current_writer_file_id());
            assert_eq!(rollover, read_next_some(&mut reader).await);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovers_checkpoint_just_before_first_record() {
    let _a = install_tracing_helpers();

    // The checkpoint is either zero or at the end of an earlier, already deleted file.
    for reader_last in [0, 5] {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let first = reader_last + 1;
                prepare_reader_ahead_state(data_dir.clone(), &[(first, 2)], reader_last, first + 2)
                    .await;

                let (_writer, mut reader, ledger) = start_reader_ahead_buffer(data_dir)
                    .await
                    .expect("startup should succeed");
                assert_eq!(WRITER_FILE_ID, ledger.get_current_reader_file_id());
                let record = timeout(Duration::from_secs(5), read_next_some(&mut reader))
                    .await
                    .expect("read must not hang");
                assert_eq!(MultiEventRecord::new(2), record);
                assert_reader_last_writer_next_positions!(ledger, reader_last, first + 2);
            }
        })
        .await;
    }
}

#[tokio::test]
async fn reader_ahead_traverses_corrupt_acknowledged_record() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let records = [(1, 1), (2, 1), (3, 2), (5, 3)];
            let (writer_path, _) =
                prepare_reader_ahead_state(data_dir.clone(), &records, 2, 8).await;

            // Flip a payload byte of record 1, which follows its 8-byte length delimiter. The frame
            // stays complete, but its checksum no longer matches.
            let mut data = tokio::fs::read(&writer_path)
                .await
                .expect("read should not fail");
            data[8] ^= 1;
            tokio::fs::write(&writer_path, data)
                .await
                .expect("write should not fail");

            let (_writer, mut reader, ledger) = start_reader_ahead_buffer(data_dir)
                .await
                .expect("startup should succeed");
            assert_eq!(MultiEventRecord::new(2), read_next_some(&mut reader).await);
            assert_eq!(MultiEventRecord::new(3), read_next_some(&mut reader).await);
            assert_reader_last_writer_next_positions!(ledger, 2, 8);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_fails_when_unread_records_cannot_be_located() {
    let _a = install_tracing_helpers();

    let missing = "required writer data file is missing";
    let unrecoverable = "contained no recoverable unread records after writer validation";
    // Records, reader last ID, writer next ID, whether the last record is torn, expected reason.
    let cases = [
        // The checkpoint falls inside a multi-event record.
        (
            &[(1, 1), (2, 4)][..],
            3,
            6,
            false,
            "falls inside record 2..=5",
        ),
        // Records between the checkpoint and the first retained record are gone.
        (
            &[(5, 2)][..],
            2,
            7,
            false,
            "precedes the next valid record (5)",
        ),
        (
            &[(5, 2)][..],
            0,
            7,
            false,
            "precedes the next valid record (5)",
        ),
        // The writer file does not exist. Writer validation creates it before recovery runs.
        (&[][..], 1, 6, false, missing),
        // Writer validation truncates the only unread record.
        (&[(2, 4)][..], 1, 6, true, unrecoverable),
        (&[(1, 1), (2, 4)][..], 1, 6, true, unrecoverable),
    ];

    for (records, reader_last, writer_next, torn, reason) in cases {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let (writer_path, mut record_ends) =
                    prepare_reader_ahead_state(data_dir.clone(), records, reader_last, writer_next)
                        .await;
                if torn {
                    let full_len = record_ends.pop().expect("a torn case needs a record");
                    set_file_length(&writer_path, full_len, full_len - 8)
                        .await
                        .expect("truncation should not fail");
                }

                let Err(error) = start_reader_ahead_buffer(data_dir.clone()).await else {
                    panic!("startup should fail: {reason}");
                };
                let message = error.to_string();
                assert!(message.contains(reason), "{message}");

                // Every complete record and the durable checkpoint are left as they were.
                assert_eq!(
                    record_ends.last().copied().unwrap_or(0),
                    file_len(&writer_path).await,
                    "{message}"
                );
                let ledger = Ledger::load_or_create(
                    reader_ahead_config(data_dir),
                    BufferUsageHandle::noop(),
                )
                .await
                .expect("ledger should load");
                assert_eq!(READER_FILE_ID, ledger.get_current_reader_file_id());
                assert_eq!(WRITER_FILE_ID, ledger.get_current_writer_file_id());
                assert_reader_last_writer_next_positions!(ledger, reader_last, writer_next);
            }
        })
        .await;
    }
}
