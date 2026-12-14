use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use memmap2::MmapMut;
use tokio::{fs::OpenOptions, time::timeout};
use tracing::Instrument;

use crate::{
    buffer_usage_data::BufferUsageHandle,
    test::{MultiEventRecord, SizedRecord, acknowledge, install_tracing_helpers, with_temp_dir},
    variants::disk_v2::{
        Buffer, BufferError, BufferReader, BufferWriter, DiskBufferConfigBuilder, Ledger,
        ProductionFilesystem,
        backed_archive::BackedArchive,
        record::Record,
        tests::{
            create_buffer_v2_with_max_data_file_size, create_default_buffer_v2, set_file_length,
        },
    },
};

async fn corrupt_record_checksum(data_file_path: &Path, record_start: usize, record_end: usize) {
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

// The disk-v2 unit-test build caps `MAX_FILE_ID` at 6, so the issue's 67/68 file
// IDs cannot be represented. Model the equivalent one-file-ahead relation (1 -> 2)
// while preserving the exact reported record checkpoint and writer-next IDs.
const EXACT_WRITER_FILE_ID: u16 = 1;
const EXACT_READER_FILE_ID: u16 = 2;
const EXACT_READER_LAST_RECORD_ID: u64 = 944_257_192_911;
const EXACT_WRITER_NEXT_RECORD_ID: u64 = 944_257_287_375;
const EXACT_MAX_DATA_FILE_SIZE: u64 = 250_000;
const EXACT_FIRST_UNREAD_EVENTS: u32 = 90_000;
const EXACT_SECOND_UNREAD_EVENTS: u32 = 4_463;
const EXACT_ROLLOVER_EVENTS: u32 = 180_000;

async fn create_exact_writer(
    data_dir: PathBuf,
) -> (
    BufferWriter<MultiEventRecord, ProductionFilesystem>,
    Arc<Ledger<ProductionFilesystem>>,
) {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(EXACT_MAX_DATA_FILE_SIZE)
        .max_record_size(
            usize::try_from(EXACT_MAX_DATA_FILE_SIZE).expect("size should fit in usize"),
        )
        .build()
        .expect("creating exact test buffer config should not fail");
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("ledger should load"),
    );

    // Recreate the equivalent persisted file IDs without writing empty files. The test
    // MAX_FILE_ID is 6, so the issue's 67/68 relation is modeled as writer 1 / reader 2. The
    // writer will create buffer-data-1.dat on its first write; buffer-data-2.dat must remain absent.
    for _ in 0..EXACT_WRITER_FILE_ID {
        ledger.state().increment_writer_file_id();
    }
    for _ in 0..EXACT_WRITER_FILE_ID {
        ledger.increment_acked_reader_file_id();
    }

    // Record IDs are sequential. Start the writer at the reported acknowledged record ID so the
    // exact reported checkpoint and writer-next values can be produced with two unread records.
    // SAFETY: This test exclusively mutates the checkpoint to construct the reported state.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(EXACT_READER_LAST_RECORD_ID);
    }

    let writer = BufferWriter::new(Arc::clone(&ledger));
    (writer, ledger)
}

async fn prepare_exact_state(data_dir: PathBuf) -> (PathBuf, PathBuf, u64) {
    let (mut writer, ledger) = create_exact_writer(data_dir).await;
    writer
        .write_record(MultiEventRecord::new(1))
        .await
        .expect("first record should write");
    writer
        .write_record(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS))
        .await
        .expect("second record should write");
    writer
        .write_record(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS))
        .await
        .expect("third record should write");
    writer.flush().await.expect("writer flush should succeed");
    writer.close();

    let writer_path = ledger.get_current_writer_data_file_path();
    let writer_len_before = tokio::fs::metadata(&writer_path)
        .await
        .expect("writer data file metadata should load")
        .len();

    let finalizer = Arc::clone(&ledger).spawn_finalizer();
    let mut reader =
        BufferReader::<MultiEventRecord, ProductionFilesystem>::new(Arc::clone(&ledger), finalizer);
    reader
        .seek_to_next_record()
        .await
        .expect("reader should initialize against the durable checkpoint");

    let first = reader
        .next()
        .await
        .expect("first read should not fail")
        .expect("first record should be present");
    assert_eq!(MultiEventRecord::new(1), first);
    acknowledge(first).await;
    tokio::task::yield_now().await;

    // Reading record 2 drives `handle_pending_acknowledgements`, which is the production path
    // that persists record 1's acknowledgement into the durable record checkpoint. Record 2 is
    // read but deliberately not acknowledged; dropping it leaves it unread.
    let second = reader
        .next()
        .await
        .expect("second read should not fail")
        .expect("second record should be present");
    assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        EXACT_READER_LAST_RECORD_ID,
        "record 1's acknowledgement must be persisted through the production ack path"
    );
    drop(second);
    ledger.flush().expect("ledger flush should succeed");
    drop(reader);

    // Simulate the durable reader-file inconsistency from the issue. The record checkpoint above
    // came from the real acknowledgement path; only the reader file ID is forced one file ahead.
    ledger.increment_acked_reader_file_id();
    ledger.flush().expect("ledger flush should succeed");

    let reader_path = ledger.get_current_reader_data_file_path();
    assert_eq!(ledger.get_current_writer_file_id(), EXACT_WRITER_FILE_ID);
    assert_eq!(ledger.get_current_reader_file_id(), EXACT_READER_FILE_ID);
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        EXACT_WRITER_NEXT_RECORD_ID
    );
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        EXACT_READER_LAST_RECORD_ID
    );
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );

    (writer_path, reader_path, writer_len_before)
}

/// Constructs a deliberately corrupt exact-state checkpoint for invalid-state tests.
///
/// Valid recovery fixtures use [`prepare_exact_state`] and the production acknowledgement path.
/// This helper exists only to model an invalid durable checkpoint that production code cannot
/// produce through normal acknowledgement.
async fn prepare_corrupt_exact_state(
    data_dir: PathBuf,
    reader_checkpoint: u64,
) -> (PathBuf, PathBuf, u64) {
    let (mut writer, ledger) = create_exact_writer(data_dir).await;
    writer
        .write_record(MultiEventRecord::new(1))
        .await
        .expect("first record should write");
    writer
        .write_record(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS))
        .await
        .expect("second record should write");
    writer
        .write_record(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS))
        .await
        .expect("third record should write");
    writer.flush().await.expect("writer flush should succeed");
    writer.close();

    let writer_path = ledger.get_current_writer_data_file_path();
    let writer_len_before = tokio::fs::metadata(&writer_path)
        .await
        .expect("writer data file metadata should load")
        .len();

    ledger
        .state()
        .increment_last_reader_record_id(reader_checkpoint);
    ledger.increment_acked_reader_file_id();
    ledger.flush().expect("ledger flush should succeed");

    let reader_path = ledger.get_current_reader_data_file_path();
    assert_eq!(ledger.get_current_writer_file_id(), EXACT_WRITER_FILE_ID);
    assert_eq!(ledger.get_current_reader_file_id(), EXACT_READER_FILE_ID);
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        EXACT_WRITER_NEXT_RECORD_ID
    );
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        reader_checkpoint
    );
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );

    (writer_path, reader_path, writer_len_before)
}

async fn prepare_missing_writer_exact_state(
    data_dir: PathBuf,
) -> (Arc<Ledger<ProductionFilesystem>>, PathBuf, PathBuf) {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(EXACT_MAX_DATA_FILE_SIZE)
        .max_record_size(
            usize::try_from(EXACT_MAX_DATA_FILE_SIZE).expect("size should fit in usize"),
        )
        .build()
        .expect("creating exact test buffer config should not fail");
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("ledger should load"),
    );
    for _ in 0..EXACT_WRITER_FILE_ID {
        ledger.state().increment_writer_file_id();
    }
    for _ in 0..EXACT_WRITER_FILE_ID {
        ledger.increment_acked_reader_file_id();
    }
    // SAFETY: This test exclusively mutates the checkpoint to construct the missing-file
    // recovery state.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(EXACT_WRITER_NEXT_RECORD_ID);
    }
    ledger
        .state()
        .increment_last_reader_record_id(EXACT_READER_LAST_RECORD_ID);
    ledger.increment_acked_reader_file_id();
    ledger.flush().expect("ledger flush should succeed");

    let writer_path = ledger.get_current_writer_data_file_path();
    let reader_path = ledger.get_current_reader_data_file_path();
    assert!(
        !tokio::fs::try_exists(&writer_path)
            .await
            .expect("checking writer data file should not fail")
    );
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );

    (ledger, writer_path, reader_path)
}

async fn try_create_exact_buffer(
    data_dir: PathBuf,
) -> Result<
    (
        BufferWriter<MultiEventRecord, ProductionFilesystem>,
        BufferReader<MultiEventRecord, ProductionFilesystem>,
        Arc<Ledger<ProductionFilesystem>>,
    ),
    BufferError<MultiEventRecord>,
> {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(EXACT_MAX_DATA_FILE_SIZE)
        .max_record_size(
            usize::try_from(EXACT_MAX_DATA_FILE_SIZE).expect("size should fit in usize"),
        )
        .build()
        .expect("creating exact test buffer config should not fail");
    Buffer::<MultiEventRecord>::from_config_inner(config, BufferUsageHandle::noop()).await
}

/// Reopens a `SizedRecord` buffer with the same data-file limit used by the fixture, returning
/// the startup error instead of panicking.
async fn try_create_sized_buffer(
    data_dir: PathBuf,
    max_data_file_size: u64,
) -> Result<
    (
        BufferWriter<SizedRecord, ProductionFilesystem>,
        BufferReader<SizedRecord, ProductionFilesystem>,
        Arc<Ledger<ProductionFilesystem>>,
    ),
    BufferError<SizedRecord>,
> {
    let max_record_size = usize::try_from(max_data_file_size).expect("size should fit in usize");
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(max_data_file_size)
        .max_record_size(max_record_size)
        .build()
        .expect("creating sized test buffer config should not fail");
    Buffer::<SizedRecord>::from_config_inner(config, BufferUsageHandle::noop()).await
}

#[tokio::test]
async fn reader_ahead_with_unread_records_rewinds_exact_reported_state() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, writer_len_before) =
                prepare_exact_state(data_dir.clone()).await;

            let (_writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("reopen must not hang")
                    .expect("validated reader-ahead recovery should succeed");

            assert_eq!(
                ledger.get_current_reader_file_id(),
                EXACT_WRITER_FILE_ID,
                "the durable reader file checkpoint must be rewound to the test writer file"
            );
            assert_eq!(ledger.get_current_writer_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID
            );
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                EXACT_WRITER_NEXT_RECORD_ID
            );

            tokio::task::yield_now().await;
            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "replaying record 1 must not advance the durable checkpoint"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "recovery must not truncate the writer data file"
            );
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail"),
                "recovery must not create the future rollover file"
            );

            acknowledge(second).await;
            acknowledge(third).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reader_ahead_delivers_unread_records_before_rollover() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(data_dir.clone(), 1024)
                    .await;
            let writer_path = ledger.get_current_writer_data_file_path();
            writer
                .write_record(SizedRecord::new(400))
                .await
                .expect("first record should write");
            writer
                .write_record(SizedRecord::new(401))
                .await
                .expect("second record should write");
            writer.flush().await.expect("writer flush should succeed");
            writer.close();

            let first = reader
                .next()
                .await
                .expect("first read should not fail")
                .expect("first record should be present");
            assert_eq!(SizedRecord::new(400), first);
            acknowledge(first).await;
            tokio::task::yield_now().await;

            // Reading record 2 drives `handle_pending_acknowledgements`, which is the production
            // path that persists record 1's acknowledgement. Record 2 is read but deliberately not
            // acknowledged; dropping it leaves it unread.
            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(SizedRecord::new(401), second);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                1,
                "record 1's acknowledgement must be persisted through the production ack path"
            );
            drop(second);

            ledger.flush().expect("ledger flush should succeed");
            // Simulate the durable reader-file inconsistency from the issue. The record checkpoint
            // above came from the real acknowledgement path; only the reader file ID is forced one
            // file ahead while record 2 remains unread in the writer's current file.
            ledger.increment_acked_reader_file_id();
            ledger.flush().expect("ledger flush should succeed");

            let reader_path = ledger.get_current_reader_data_file_path();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("writer data file metadata should load")
                .len();
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail")
            );

            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 1024),
            )
            .await
            .expect("reopen must not hang")
            .expect("reader-ahead recovery should succeed");

            assert_eq!(ledger.get_current_reader_file_id(), 0);
            tokio::task::yield_now().await;
            let second_after_recovery = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(SizedRecord::new(401), second_after_recovery);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                1,
                "replaying record 1 must not advance the durable checkpoint"
            );
            assert_ne!(SizedRecord::new(400), second_after_recovery);
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail"),
                "recovery must not create the rollover file"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before
            );

            acknowledge(second_after_recovery).await;
            writer
                .write_record(SizedRecord::new(402))
                .await
                .expect("rollover record should write");
            writer.flush().await.expect("writer flush should succeed");
            assert_eq!(
                ledger.get_current_writer_file_id(),
                1,
                "writer should roll to the next data file after recovery"
            );
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(SizedRecord::new(402), third);
            acknowledge(third).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovery_continues_across_normal_rollover() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, _reader_path, writer_len_before) =
                prepare_exact_state(data_dir.clone()).await;

            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("reopen must not hang")
                    .expect("reader-ahead recovery should succeed");

            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            acknowledge(second).await;
            acknowledge(third).await;
            ledger.flush().expect("ledger flush should succeed");

            writer
                .write_record(MultiEventRecord::new(EXACT_ROLLOVER_EVENTS))
                .await
                .expect("rollover record should write");
            writer.flush().await.expect("writer flush should succeed");

            assert_eq!(
                ledger.get_current_writer_file_id(),
                EXACT_READER_FILE_ID,
                "writer should roll to the next data file"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "rollover must not rewrite the recovered file"
            );
            let fourth = reader
                .next()
                .await
                .expect("fourth read should not fail")
                .expect("fourth record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_ROLLOVER_EVENTS), fourth);
            acknowledge(fourth).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_invalid_record_boundary_fails_explicitly() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, writer_len_before) =
                prepare_corrupt_exact_state(data_dir.clone(), EXACT_READER_LAST_RECORD_ID + 1)
                    .await;

            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("invalid recovery must not hang")
            else {
                panic!("checkpoint inside a record must fail explicitly");
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("reader record checkpoint 944257192912"),
                "{message}"
            );
            assert!(message.contains("falls inside record"), "{message}");
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");

            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "invalid recovery must not truncate the writer data file"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail")
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_missing_writer_data_file_fails_explicitly() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (ledger, _writer_path, _reader_path) =
                prepare_missing_writer_exact_state(data_dir).await;

            let finalizer = Arc::clone(&ledger).spawn_finalizer();
            let reader = BufferReader::<MultiEventRecord, ProductionFilesystem>::new(
                Arc::clone(&ledger),
                finalizer,
            );
            let error = reader
                .reconcile_checkpoint_window(None)
                .await
                .expect_err("missing writer data file must fail explicitly");
            let message = error.to_string();
            assert!(
                message.contains("required writer data file is missing"),
                "{message}"
            );
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert!(
                message.contains("reader record checkpoint 944257192911"),
                "{message}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_missing_earlier_file_fails_explicitly() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, writer_len_before) = prepare_corrupt_exact_state(
                data_dir.clone(),
                EXACT_READER_LAST_RECORD_ID - 1_000_000,
            )
            .await;

            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("missing-file recovery must not hang")
            else {
                panic!("missing earlier data file must fail explicitly");
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(message.contains("precedes the first record"), "{message}");
            assert!(
                message.contains("required earlier data file is missing or not checkpointed"),
                "{message}"
            );

            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "missing-file recovery must not truncate the retained data file"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail")
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_zero_checkpoint_after_missing_prefix_fails_explicitly() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, writer_len_before) =
                prepare_corrupt_exact_state(data_dir.clone(), 0).await;

            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("zero-checkpoint recovery must not hang")
            else {
                panic!("a zero checkpoint with a missing record prefix must fail explicitly");
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("first retained record is 944257192911"),
                "{message}"
            );
            assert!(
                message.contains("zero record checkpoint requires record 1"),
                "{message}"
            );

            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "zero-checkpoint recovery must not truncate the data file"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail")
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovery_persists_corrected_checkpoint_across_restart() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            prepare_exact_state(data_dir.clone()).await;

            let (writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("first recovery must not hang")
            .expect("first recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            tokio::task::yield_now().await;

            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "replaying record 1 must not advance the durable checkpoint"
            );
            acknowledge(second).await;
            tokio::task::yield_now().await;

            // Reading record 3 drives the production acknowledgement path for record 2. Record 3
            // is then dropped without acknowledgement, so it must remain unread after restart.
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID + u64::from(EXACT_FIRST_UNREAD_EVENTS),
                "record 2's acknowledgement must be persisted through the production ack path"
            );
            drop(third);
            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let (_writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("second reopen must not hang")
                    .expect("persisted corrected checkpoint should reopen");

            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID + u64::from(EXACT_FIRST_UNREAD_EVENTS)
            );
            let third_again = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should remain after restart");
            assert_eq!(
                MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS),
                third_again
            );
            acknowledge(third_again).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovery_survives_crash_before_any_unread_delivery() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            prepare_exact_state(data_dir.clone()).await;

            let (writer, reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("first recovery must not hang")
            .expect("first recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID
            );

            // Simulate a crash immediately after the corrected reader-file checkpoint is persisted,
            // before any unread record is read or acknowledged.
            drop(reader);
            drop(writer);
            drop(ledger);

            let (_writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("second reopen must not hang")
                    .expect("corrected checkpoint should reopen");

            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID
            );
            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should remain available");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should remain available");
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            acknowledge(second).await;
            acknowledge(third).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovery_does_not_acknowledge_replayed_records() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            prepare_exact_state(data_dir.clone()).await;

            let (writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("first recovery must not hang")
            .expect("first recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID
            );
            tokio::task::yield_now().await;

            // The first `next` runs `handle_pending_acknowledgements` before reading record 2. If
            // startup replay attached a finalizer to record 1, its acknowledgement would be
            // credited to record 2 here.
            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "replaying record 1 must not acknowledge record 2"
            );

            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "reading record 3 must not acknowledge a replayed record"
            );

            // Drop both unread records without acknowledging them and persist the checkpoint, as a
            // crash before acknowledgement would. Neither record was acknowledged, so both must
            // remain available after restart.
            drop(second);
            drop(third);
            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("second reopen must not hang")
                    .expect("unacknowledged records should reopen");

            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "unacknowledged records must remain unread after restart"
            );
            let second_again = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("record 2 must not be skipped");
            assert_eq!(
                MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS),
                second_again
            );
            let third_again = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("record 3 must not be skipped");
            assert_eq!(
                MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS),
                third_again
            );
            acknowledge(second_again).await;
            acknowledge(third_again).await;
            ledger.flush().expect("ledger flush should succeed");

            // Continue through a normal writer rollover after the crash/recovery sequence.
            writer
                .write_record(MultiEventRecord::new(EXACT_ROLLOVER_EVENTS))
                .await
                .expect("rollover record should write");
            writer.flush().await.expect("writer flush should succeed");
            assert_eq!(
                ledger.get_current_writer_file_id(),
                EXACT_READER_FILE_ID,
                "writer should roll to the next data file"
            );
            let fourth = reader
                .next()
                .await
                .expect("fourth read should not fail")
                .expect("fourth record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_ROLLOVER_EVENTS), fourth);
            acknowledge(fourth).await;
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_behind_writer_restart_preserves_normal_reads() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(data_dir.clone(), 1024)
                    .await;
            for size in 401..=404 {
                writer
                    .write_record(SizedRecord::new(size))
                    .await
                    .expect("record should write");
            }
            writer.flush().await.expect("writer flush should succeed");
            writer.close();

            let first = reader
                .next()
                .await
                .expect("first read should not fail")
                .expect("first record should be present");
            assert_eq!(SizedRecord::new(401), first);
            acknowledge(first).await;
            tokio::task::yield_now().await;

            // Reading record 2 drives the production acknowledgement path for record 1. Record 2
            // is read but not acknowledged; it must remain unread after the restart.
            let in_flight = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(SizedRecord::new(402), in_flight);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                1,
                "record 1's acknowledgement must be persisted through the production ack path"
            );
            drop(in_flight);

            ledger.flush().expect("ledger flush should succeed");
            let reader_file_id = ledger.get_current_reader_file_id();
            let writer_file_id = ledger.get_current_writer_file_id();
            assert!(
                reader_file_id < writer_file_id,
                "reader should remain behind the writer"
            );

            drop(reader);
            drop(writer);
            drop(ledger);

            let (_writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(data_dir, 1024),
            )
            .await
            .expect("reopen must not hang");

            for size in 402..=404 {
                let record = reader
                    .next()
                    .await
                    .expect("remaining read should not fail")
                    .expect("remaining record should be present");
                assert_eq!(SizedRecord::new(size), record);
                acknowledge(record).await;
            }
            ledger.flush().expect("ledger flush should succeed");
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_missing_writer_data_file_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (ledger, writer_path, _reader_path) =
                prepare_missing_writer_exact_state(data_dir.clone()).await;
            drop(ledger);

            assert!(
                !tokio::fs::try_exists(&writer_path)
                    .await
                    .expect("checking writer data file should not fail")
            );

            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("production startup must not hang")
            else {
                panic!("missing writer data file must fail production startup explicitly");
            };
            let message = error.to_string();
            assert!(
                message.contains("required writer data file is missing"),
                "{message}"
            );
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert!(
                message.contains("reader record checkpoint 944257192911"),
                "{message}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn wrapped_reader_ahead_accepts_checkpoint_at_end_of_preceding_file() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, reader, ledger) =
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(data_dir.clone(), 172)
                    .await;

            let mut written = 0u64;
            while ledger.get_current_writer_file_id() != 5 {
                writer
                    .write_record(SizedRecord::new(32))
                    .await
                    .expect("record should write while filling the wrapped window");
                writer.flush().await.expect("writer flush should succeed");
                written += 1;
                assert!(written < 200, "fixture failed to reach the wrapped window");
            }
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                written + 1,
                "fixture record IDs should be contiguous"
            );

            // Model a durable checkpoint at the last record of the preceding retained file,
            // with the persisted reader file ID still at the beginning of the retained window.
            ledger.state().increment_last_reader_record_id(written - 1);
            ledger.flush().expect("ledger flush should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 5);

            let writer_path = ledger.get_current_writer_data_file_path();
            let reader_path = ledger.get_current_reader_data_file_path();
            drop(reader);
            drop(writer);
            drop(ledger);

            let (_writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 172),
            )
            .await
            .expect("wrapped reader-ahead recovery must not hang")
            .expect("checkpoint at the preceding file boundary must be recoverable");

            assert_eq!(
                ledger.get_current_reader_file_id(),
                5,
                "recovery should position the reader at the writer file"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                written - 1,
                "the durable record checkpoint must be preserved"
            );
            assert!(
                tokio::fs::try_exists(&writer_path)
                    .await
                    .expect("checking writer data file should not fail")
            );
            assert!(
                tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail")
            );

            let record = reader
                .next()
                .await
                .expect("reading the first unread record should not fail")
                .expect("the record in the writer's current file should be present");
            assert_eq!(SizedRecord::new(32), record);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                written - 1,
                "startup replay must not acknowledge the unread record"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_traverses_complete_corrupt_frame_before_checkpoint() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (mut writer, reader, ledger) =
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(data_dir.clone(), 1024)
                    .await;

            let first_bytes = writer
                .write_record(SizedRecord::new(32))
                .await
                .expect("first record should write");
            writer
                .write_record(SizedRecord::new(33))
                .await
                .expect("second record should write");
            writer
                .write_record(SizedRecord::new(34))
                .await
                .expect("third record should write");
            writer
                .write_record(SizedRecord::new(35))
                .await
                .expect("fourth record should write");
            writer.flush().await.expect("writer flush should succeed");

            let data_file_path = ledger.get_current_writer_data_file_path();
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);

            // Records 1 and 2 are acknowledged; record 1 is the complete corrupt frame that
            // recovery must traverse without losing record 2's checkpoint or records 3 and 4.
            ledger.state().increment_last_reader_record_id(2);
            ledger.increment_acked_reader_file_id();
            ledger.flush().expect("ledger flush should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 0);

            drop(reader);
            drop(writer);
            drop(ledger);

            corrupt_record_checksum(&data_file_path, 0, first_bytes).await;

            let (_writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 1024),
            )
            .await
            .expect("corrupt-prefix recovery must not hang")
            .expect("a complete corrupt acknowledged frame must not block recovery");

            let third = reader
                .next()
                .await
                .expect("reading record 3 should not fail")
                .expect("record 3 should be present");
            assert_eq!(SizedRecord::new(34), third);
            let fourth = reader
                .next()
                .await
                .expect("reading record 4 should not fail")
                .expect("record 4 should be present");
            assert_eq!(SizedRecord::new(35), fourth);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                2,
                "startup replay must not acknowledge unread records"
            );
        }
    })
    .await;
}
