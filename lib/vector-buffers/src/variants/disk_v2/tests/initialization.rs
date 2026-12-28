use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::{Buf, BufMut};
use memmap2::MmapMut;
use tokio::{
    fs::OpenOptions,
    io::{AsyncSeekExt, AsyncWriteExt},
    time::timeout,
};
use tracing::Instrument;
use vector_common::{
    byte_size_of::ByteSizeOf,
    finalization::{
        AddBatchNotifier, BatchNotifier, EventFinalizers, Finalizable, MergeFinalizable,
    },
};

use crate::{
    Bufferable, EventCount,
    buffer_usage_data::BufferUsageHandle,
    encoding::FixedEncodable,
    test::{MultiEventRecord, SizedRecord, acknowledge, install_tracing_helpers, with_temp_dir},
    variants::disk_v2::{
        Buffer, BufferError, BufferReader, BufferWriter, DiskBufferConfig, DiskBufferConfigBuilder,
        Filesystem, Ledger, ProductionFilesystem,
        backed_archive::BackedArchive,
        common::MAX_FILE_ID,
        record::Record,
        tests::{
            create_buffer_v2_with_max_data_file_size, create_default_buffer_v2, set_file_length,
        },
        writer::RecordWriter,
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

/// Test record whose payload byte is either decodable (nonzero) or deliberately
/// undecodable (zero), while always carrying a valid checksum and one event.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConditionalRecord(u8);

impl ConditionalRecord {
    const fn new(value: u8) -> Self {
        Self(value)
    }
}

impl AddBatchNotifier for ConditionalRecord {
    fn add_batch_notifier(&mut self, batch: BatchNotifier) {
        drop(batch);
    }
}

impl Finalizable for ConditionalRecord {
    fn take_finalizers(&mut self) -> EventFinalizers {
        EventFinalizers::default()
    }
}

impl MergeFinalizable for ConditionalRecord {
    fn merge_finalizers(&mut self, finalizers: EventFinalizers) {
        drop(finalizers);
    }
}

impl ByteSizeOf for ConditionalRecord {
    fn allocated_bytes(&self) -> usize {
        0
    }
}

impl EventCount for ConditionalRecord {
    fn event_count(&self) -> usize {
        1
    }
}

impl FixedEncodable for ConditionalRecord {
    type EncodeError = io::Error;
    type DecodeError = io::Error;

    fn encode<B>(self, buffer: &mut B) -> Result<(), Self::EncodeError>
    where
        B: BufMut,
    {
        if buffer.remaining_mut() < 1 {
            return Err(io::Error::other(
                "not enough capacity for conditional record",
            ));
        }
        buffer.put_u8(self.0);
        Ok(())
    }

    fn decode<B>(mut buffer: B) -> Result<Self, Self::DecodeError>
    where
        B: Buf,
    {
        if !buffer.has_remaining() {
            return Err(io::Error::other("conditional record payload is missing"));
        }
        let value = buffer.get_u8();
        if value == 0 {
            Err(io::Error::other("deliberately undecodable record"))
        } else {
            Ok(Self::new(value))
        }
    }

    fn encoded_size(&self) -> Option<usize> {
        Some(1)
    }
}

impl Bufferable for ConditionalRecord {}

fn conditional_buffer_config(
    data_dir: PathBuf,
    max_data_file_size: u64,
) -> DiskBufferConfig<ProductionFilesystem> {
    let max_record_size =
        usize::try_from(max_data_file_size).expect("max data file size should fit in usize");
    DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(max_data_file_size)
        .max_record_size(max_record_size)
        .build()
        .expect("conditional buffer config should build")
}

async fn write_conditional_data_file(
    ledger: &Arc<Ledger<ProductionFilesystem>>,
    data_file_id: u16,
    records: &[(u64, u8)],
) -> Vec<u64> {
    let data_file_path = ledger.get_data_file_path(data_file_id);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&data_file_path)
        .await
        .expect("conditional data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let mut record_bytes = Vec::with_capacity(records.len());

    for &(record_id, value) in records {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, ConditionalRecord::new(value))
            .await
            .expect("conditional record should write");
        assert_eq!(None, flush_result);
        record_bytes.push(u64::try_from(bytes_written).expect("record size should fit into u64"));
    }

    writer
        .flush()
        .await
        .expect("conditional writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("conditional writer sync should succeed");
    record_bytes
}

struct ConditionalWrappedWindow {
    ledger: Arc<Ledger<ProductionFilesystem>>,
    predecessor_path: PathBuf,
    predecessor_bytes: Vec<u64>,
    writer_path: PathBuf,
    writer_bytes: Vec<u64>,
}

async fn prepare_conditional_wrapped_window(
    data_dir: PathBuf,
    predecessor_records: &[(u64, u8)],
    writer_records: &[(u64, u8)],
    checkpoint: u64,
) -> ConditionalWrappedWindow {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("conditional ledger should load"),
    );

    for (data_file_id, record_id) in [(1, 1), (2, 2), (3, 3), (4, 4)] {
        write_conditional_data_file(&ledger, data_file_id, &[(record_id, 1)]).await;
    }
    let predecessor_path = ledger.get_data_file_path(5);
    let predecessor_bytes = write_conditional_data_file(&ledger, 5, predecessor_records).await;
    let writer_path = ledger.get_data_file_path(0);
    let writer_bytes = write_conditional_data_file(&ledger, 0, writer_records).await;

    let last_predecessor_id = predecessor_records
        .last()
        .map(|&(record_id, _)| record_id)
        .expect("predecessor records should not be empty");
    let writer_next_record_id = writer_records
        .last()
        .map(|&(record_id, _)| record_id + 1)
        .expect("writer records should not be empty");
    assert!(last_predecessor_id < writer_next_record_id);

    // Reader file 1 -> writer file 0 models a full wrapped window using the
    // test-only `MAX_FILE_ID = 6` wraparound relation.
    ledger.increment_acked_reader_file_id();
    ledger.state().increment_last_reader_record_id(checkpoint);
    // SAFETY: This test fixture exclusively constructs contiguous record IDs
    // matching the records written above.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .flush()
        .expect("conditional ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), 1);
    assert_eq!(ledger.get_current_writer_file_id(), 0);
    assert_eq!(ledger.state().get_last_reader_record_id(), checkpoint);
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        writer_next_record_id
    );

    ConditionalWrappedWindow {
        ledger,
        predecessor_path,
        predecessor_bytes,
        writer_path,
        writer_bytes,
    }
}

async fn try_create_conditional_buffer(
    data_dir: PathBuf,
) -> Result<
    (
        BufferWriter<ConditionalRecord, ProductionFilesystem>,
        BufferReader<ConditionalRecord, ProductionFilesystem>,
        Arc<Ledger<ProductionFilesystem>>,
    ),
    BufferError<ConditionalRecord>,
> {
    let config = conditional_buffer_config(data_dir, 4096);
    Buffer::<ConditionalRecord>::from_config_inner(config, BufferUsageHandle::noop()).await
}

struct SameFileSizedWindow {
    data_file_path: PathBuf,
    record_bytes: Vec<u64>,
}

async fn prepare_same_file_sized_window(
    data_dir: PathBuf,
    records: &[(u64, u32)],
    corrupt_indices: &[usize],
    reader_last_record_id: u64,
) -> SameFileSizedWindow {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("same-file ledger should load"),
    );

    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 1);

    let data_file_path = ledger.get_data_file_path(1);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&data_file_path)
        .await
        .expect("same-file data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let mut record_bytes = Vec::with_capacity(records.len());
    for &(record_id, payload_size) in records {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, SizedRecord::new(payload_size))
            .await
            .expect("same-file record should write");
        assert_eq!(None, flush_result);
        record_bytes.push(u64::try_from(bytes_written).expect("record size should fit into u64"));
    }
    writer
        .flush()
        .await
        .expect("same-file writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("same-file writer sync should succeed");

    let last_record_id = records
        .last()
        .map(|&(record_id, _)| record_id)
        .expect("same-file records should not be empty");
    assert!(reader_last_record_id <= last_record_id);
    let writer_next_record_id = last_record_id + 1;
    // SAFETY: This test fixture exclusively constructs contiguous record IDs
    // matching the records written above.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .state()
        .increment_last_reader_record_id(reader_last_record_id);
    ledger
        .flush()
        .expect("same-file ledger flush should succeed");
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        reader_last_record_id
    );
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        writer_next_record_id
    );
    drop(ledger);

    for &index in corrupt_indices {
        let record_start = record_bytes[..index].iter().sum::<u64>();
        let record_end = record_start + record_bytes[index];
        corrupt_record_checksum(
            &data_file_path,
            usize::try_from(record_start).expect("record start should fit in usize"),
            usize::try_from(record_end).expect("record end should fit in usize"),
        )
        .await;
    }

    SameFileSizedWindow {
        data_file_path,
        record_bytes,
    }
}

fn exact_buffer_config(data_dir: PathBuf) -> DiskBufferConfig<ProductionFilesystem> {
    DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(EXACT_MAX_DATA_FILE_SIZE)
        .max_record_size(
            usize::try_from(EXACT_MAX_DATA_FILE_SIZE).expect("size should fit in usize"),
        )
        .build()
        .expect("creating exact test buffer config should not fail")
}

async fn prepare_same_file_multi_event_window(
    data_dir: PathBuf,
    records: &[(u64, u32)],
    reader_last_record_id: u64,
) -> SameFileSizedWindow {
    let config = exact_buffer_config(data_dir);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("same-file multi-event ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 1);

    let data_file_path = ledger.get_data_file_path(1);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&data_file_path)
        .await
        .expect("same-file multi-event data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let mut record_bytes = Vec::with_capacity(records.len());
    for &(record_id, event_count) in records {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, MultiEventRecord::new(event_count))
            .await
            .expect("same-file multi-event record should write");
        assert_eq!(None, flush_result);
        record_bytes.push(u64::try_from(bytes_written).expect("record size should fit into u64"));
    }
    writer
        .flush()
        .await
        .expect("same-file multi-event writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("same-file multi-event writer sync should succeed");
    drop(writer);

    let (last_record_id, last_event_count) = *records
        .last()
        .expect("same-file multi-event records should not be empty");
    let writer_next_record_id = last_record_id + u64::from(last_event_count);
    // SAFETY: This test fixture exclusively constructs contiguous record IDs matching the records
    // written above.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .state()
        .increment_last_reader_record_id(reader_last_record_id);
    ledger
        .flush()
        .expect("same-file multi-event ledger flush should succeed");
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        reader_last_record_id
    );
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        writer_next_record_id
    );
    drop(ledger);

    SameFileSizedWindow {
        data_file_path,
        record_bytes,
    }
}

async fn prepare_torn_writer_exact_state(data_dir: PathBuf) -> (PathBuf, PathBuf, u64) {
    let (ledger, writer_path, reader_path) = prepare_missing_writer_exact_state(data_dir).await;
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("torn writer data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let (bytes_written, flush_result) = writer
        .write_record(EXACT_READER_LAST_RECORD_ID + 1, MultiEventRecord::new(4))
        .await
        .expect("torn writer record should write");
    assert_eq!(None, flush_result);
    writer
        .flush()
        .await
        .expect("torn writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("torn writer sync should succeed");
    drop(writer);

    let full_len = u64::try_from(bytes_written).expect("record size should fit into u64");
    let torn_len = full_len - 8;
    assert!(torn_len > 0, "torn writer file must remain nonempty");
    set_file_length(&writer_path, full_len, torn_len)
        .await
        .expect("torn writer file truncation should succeed");
    assert_eq!(
        tokio::fs::metadata(&writer_path)
            .await
            .expect("torn writer metadata should load")
            .len(),
        torn_len
    );
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );
    drop(ledger);
    (writer_path, reader_path, torn_len)
}

async fn prepare_acked_prefix_torn_tail_exact_state(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf, u64, u64) {
    let config = exact_buffer_config(data_dir);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("acked-prefix torn-tail ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 2);

    let writer_path = ledger.get_data_file_path(1);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("acked-prefix torn-tail data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let (prefix_written, flush_result) = writer
        .write_record(1, MultiEventRecord::new(1))
        .await
        .expect("acknowledged prefix record should write");
    assert_eq!(None, flush_result);
    let (unread_written, flush_result) = writer
        .write_record(2, MultiEventRecord::new(4))
        .await
        .expect("torn unread record should write");
    assert_eq!(None, flush_result);
    writer
        .flush()
        .await
        .expect("acked-prefix writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("acked-prefix writer sync should succeed");
    drop(writer);

    let prefix_bytes = u64::try_from(prefix_written).expect("record size should fit into u64");
    let full_len =
        prefix_bytes + u64::try_from(unread_written).expect("record size should fit into u64");
    let torn_len = full_len - 8;
    assert!(
        prefix_bytes < torn_len,
        "torn tail must remain after the acknowledged prefix"
    );
    set_file_length(&writer_path, full_len, torn_len)
        .await
        .expect("acked-prefix torn tail truncation should succeed");
    assert_eq!(
        tokio::fs::metadata(&writer_path)
            .await
            .expect("acked-prefix metadata should load")
            .len(),
        torn_len
    );

    // Record 1 (ID 1) is acknowledged; record 2 (ID 2, 4 events) is unread and torn.
    // SAFETY: This fixture exclusively constructs contiguous record IDs matching the records
    // written above.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(6);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("acked-prefix torn-tail ledger flush should succeed");
    let reader_path = ledger.get_current_reader_data_file_path();
    assert_eq!(ledger.state().get_last_reader_record_id(), 1);
    assert_eq!(ledger.state().get_next_writer_record_id(), 6);
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );
    drop(ledger);
    (writer_path, reader_path, prefix_bytes, torn_len)
}

async fn prepare_empty_writer_reader_ahead_state(
    data_dir: PathBuf,
    reader_last_record_id: u64,
    writer_next_record_id: u64,
) -> (PathBuf, PathBuf) {
    let config = exact_buffer_config(data_dir);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("empty-writer reader-ahead ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();
    let writer_path = ledger.get_data_file_path(1);
    let reader_path = ledger.get_data_file_path(2);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("empty writer data file should be created");
    data_file
        .sync_all()
        .await
        .expect("empty writer sync should succeed");
    drop(data_file);
    assert_eq!(
        tokio::fs::metadata(&writer_path)
            .await
            .expect("empty writer metadata should load")
            .len(),
        0
    );
    // SAFETY: This test fixture exclusively constructs the intended checkpoint state.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .state()
        .increment_last_reader_record_id(reader_last_record_id);
    ledger
        .flush()
        .expect("empty-writer reader-ahead ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), 2);
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        reader_last_record_id
    );
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        writer_next_record_id
    );
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );
    drop(ledger);
    (writer_path, reader_path)
}

async fn prepare_valid_unread_writer_file_state(data_dir: PathBuf) -> u64 {
    let config = exact_buffer_config(data_dir);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("valid-unread writer-file ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 2);

    let writer_path = ledger.get_data_file_path(1);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("valid-unread writer data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let (bytes_written, flush_result) = writer
        .write_record(1, MultiEventRecord::new(1))
        .await
        .expect("valid unread record should write");
    assert_eq!(None, flush_result);
    writer
        .flush()
        .await
        .expect("valid unread writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("valid unread writer sync should succeed");
    drop(writer);

    // SAFETY: This test fixture exclusively constructs contiguous record IDs matching the records
    // written above.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(2);
    }
    ledger
        .flush()
        .expect("valid-unread writer ledger flush should succeed");
    assert_eq!(ledger.state().get_last_reader_record_id(), 0);
    assert_eq!(ledger.state().get_next_writer_record_id(), 2);
    let reader_path = ledger.get_current_reader_data_file_path();
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking reader data file should not fail")
    );
    drop(ledger);
    u64::try_from(bytes_written).expect("record size should fit into u64")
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
    let (writer, reader, ledger, _usage) =
        try_create_sized_buffer_with_usage(data_dir, max_data_file_size).await?;
    Ok((writer, reader, ledger))
}

async fn try_create_sized_buffer_with_usage(
    data_dir: PathBuf,
    max_data_file_size: u64,
) -> Result<
    (
        BufferWriter<SizedRecord, ProductionFilesystem>,
        BufferReader<SizedRecord, ProductionFilesystem>,
        Arc<Ledger<ProductionFilesystem>>,
        BufferUsageHandle,
    ),
    BufferError<SizedRecord>,
> {
    let max_record_size = usize::try_from(max_data_file_size).expect("size should fit in usize");
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(max_data_file_size)
        .max_record_size(max_record_size)
        .build()
        .expect("creating sized test buffer config should not fail");
    let usage_handle = BufferUsageHandle::noop();
    let (writer, reader, ledger) =
        Buffer::<SizedRecord>::from_config_inner(config, usage_handle.clone()).await?;
    Ok((writer, reader, ledger, usage_handle))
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
#[allow(clippy::too_many_lines)]
async fn reader_ahead_recovery_continues_across_normal_rollover() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, _reader_path, writer_len_before) =
                prepare_exact_state(data_dir.clone()).await;

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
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
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("post-rollover EOF must not hang")
                .expect("post-rollover EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("post-rollover finalization must not hang")
                .expect("post-rollover finalization should succeed");
            assert_eq!(
                ledger.get_current_reader_file_id(),
                EXACT_READER_FILE_ID,
                "reader file checkpoint should have advanced to the rollover file"
            );
            assert_eq!(ledger.get_current_writer_file_id(), EXACT_READER_FILE_ID);
            let durable_checkpoint = ledger.state().get_last_reader_record_id();
            assert_eq!(
                durable_checkpoint,
                ledger.state().get_next_writer_record_id() - 1
            );
            assert_eq!(ledger.get_total_buffer_size(), 0);

            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("restart after file checkpoint advancement must not hang")
                    .expect("checkpointed buffer should reopen");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_READER_FILE_ID);
            assert_eq!(ledger.get_current_writer_file_id(), EXACT_READER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                durable_checkpoint
            );
            assert_eq!(ledger.get_total_buffer_size(), 0);
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("restart EOF must not hang")
                .expect("restart EOF should not fail");
            assert_eq!(
                eof, None,
                "records acknowledged before restart must not be redelivered"
            );
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("restart finalization must not hang")
                .expect("restart finalization should succeed");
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
            assert_eq!(
                ledger.get_current_reader_file_id(),
                EXACT_WRITER_FILE_ID,
                "the durable reader file checkpoint must remain on the rewound writer file"
            );
            assert_ne!(
                ledger.get_current_reader_file_id(),
                ledger.get_next_writer_file_id(),
                "the reader file checkpoint must not advance past the rewound file while record 3 is unread"
            );
            drop(third);
            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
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
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("post-restart EOF must not hang")
                .expect("post-restart EOF should not fail");
            assert_eq!(eof, None, "all recovered records should be drained");
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("post-restart finalization must not hang")
                .expect("post-restart finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_WRITER_NEXT_RECORD_ID - 1
            );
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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn wrapped_reader_ahead_corrupt_unread_frame_is_accounted_and_finalizes() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_data_file_size = 512;
            let (mut writer, reader, ledger) =
                create_buffer_v2_with_max_data_file_size::<_, SizedRecord>(
                    data_dir.clone(),
                    max_data_file_size,
                )
                .await;

            let mut written = 0u64;
            let mut first_file5_id = None;
            let mut first_file5_bytes = None;
            while ledger.get_current_writer_file_id() != 5 {
                let record_id = ledger.state().get_next_writer_record_id();
                let bytes_written = writer
                    .write_record(SizedRecord::new(8))
                    .await
                    .expect("fixture record should write");
                writer.flush().await.expect("fixture flush should succeed");
                written += 1;
                if ledger.get_current_writer_file_id() == 5 {
                    first_file5_id = Some(record_id);
                    first_file5_bytes = Some(
                        u64::try_from(bytes_written).expect("record size should fit into u64"),
                    );
                }
                assert!(written < 500, "fixture failed to reach the wrapped window");
            }
            let first_unread_record_id = first_file5_id.expect("file 5 should contain a record");
            let corrupt_bytes = first_file5_bytes.expect("first file 5 record size should exist");
            assert_eq!(first_unread_record_id, written);

            let valid_record_two = SizedRecord::new(9);
            let valid_record_three = SizedRecord::new(10);
            let valid_bytes_two = u64::try_from(
                writer
                    .write_record(valid_record_two.clone())
                    .await
                    .expect("second unread record should write"),
            )
            .expect("record size should fit into u64");
            writer.flush().await.expect("writer flush should succeed");
            written += 1;
            assert_eq!(
                ledger.get_current_writer_file_id(),
                5,
                "fixture must keep the valid unread records in writer file 5"
            );

            let valid_bytes_three = u64::try_from(
                writer
                    .write_record(valid_record_three.clone())
                    .await
                    .expect("third unread record should write"),
            )
            .expect("record size should fit into u64");
            writer.flush().await.expect("writer flush should succeed");
            written += 1;
            assert_eq!(
                ledger.get_current_writer_file_id(),
                5,
                "fixture must keep all unread records in writer file 5"
            );

            let writer_next_record_id = written + 1;
            let durable_checkpoint = first_unread_record_id - 1;
            ledger
                .state()
                .increment_last_reader_record_id(durable_checkpoint);
            ledger.flush().expect("ledger flush should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 5);
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                writer_next_record_id
            );

            let writer_path = ledger.get_current_writer_data_file_path();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("writer data file metadata should load")
                .len();
            drop(reader);
            drop(writer);
            drop(ledger);

            corrupt_record_checksum(
                &writer_path,
                0,
                usize::try_from(corrupt_bytes).expect("record size should fit into usize"),
            )
            .await;

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, max_data_file_size),
            )
            .await
            .expect("corrupt unread frame recovery must not hang")
            .expect("recovery must preserve the corrupt unread frame and valid records");

            assert_eq!(ledger.get_current_reader_file_id(), 5);
            assert_eq!(ledger.get_current_writer_file_id(), 5);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                durable_checkpoint,
                "startup recover must preserve the durable record checkpoint"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                corrupt_bytes + valid_bytes_two + valid_bytes_three,
                "startup must count the corrupt unread frame and both valid unread records"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer data file metadata should load")
                    .len(),
                writer_len_before,
                "recovery must not truncate the writer data file"
            );

            writer.close();
            let mut corrupt_errors = 0u32;
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("reading after recovery must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                        corrupt_errors += 1;
                        assert_eq!(
                            ledger.get_total_buffer_size(),
                            valid_bytes_two + valid_bytes_three,
                            "the corrupt unread frame bytes must be removed exactly once"
                        );
                        assert_eq!(
                            usage.snapshot().dropped_event_byte_size,
                            corrupt_bytes,
                            "the corrupt unread frame bytes must be recorded as dropped"
                        );
                        assert_eq!(
                            ledger.state().get_last_reader_record_id(),
                            durable_checkpoint,
                            "dropping the corrupt unread frame must not advance the durable checkpoint"
                        );
                    }
                    Err(error) => panic!("unexpected read error: {error}"),
                }
            }
            assert_eq!(
                valid_records,
                vec![valid_record_two, valid_record_three],
                "all valid unread records must remain readable in order"
            );
            // Reading the valid records after the corrupt frame inserts a synthetic gap marker
            // for the corrupt record's event ID. Upstream now processes eligible gap markers even
            // without a later acknowledgement, so the durable checkpoint advances once for it.
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                durable_checkpoint + 1,
                "the corrupt one-event gap must advance the durable checkpoint once before acknowledgement"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three,
                "valid unread records must remain accounted before acknowledgement"
            );

            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "buffer finalization hung: total_buffer_size={}, dropped_bytes={}, corrupt_errors={corrupt_errors}",
                        ledger.get_total_buffer_size(),
                        usage.snapshot().dropped_event_byte_size
                    )
                })
                .expect("buffer finalization should succeed");

            assert_eq!(
                corrupt_errors, 1,
                "the complete corrupt unread frame must surface through the normal read path exactly once"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                0,
                "no phantom unread bytes may remain after valid records are acknowledged"
            );
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                corrupt_bytes,
                "corrupt frame accounting must be applied exactly once"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                writer_next_record_id - 1,
                "acknowledging all valid records must advance the durable checkpoint once"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn wrapped_reader_ahead_skips_undecodable_predecessor_when_checkpoint_is_later() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let checkpoint = 8;
            let ConditionalWrappedWindow {
                ledger,
                predecessor_path,
                predecessor_bytes,
                writer_path,
                writer_bytes,
            } = prepare_conditional_wrapped_window(
                data_dir.clone(),
                &[(5, 1), (6, 0), (7, 1)],
                &[(8, 1), (9, 2), (10, 3)],
                checkpoint,
            )
            .await;
            let predecessor_len_before = tokio::fs::metadata(&predecessor_path)
                .await
                .expect("predecessor metadata should load")
                .len();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("writer metadata should load")
                .len();
            drop(ledger);

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_conditional_buffer(data_dir),
            )
            .await
            .expect("conditional wrapped recovery must not hang")
            .expect("checkpoint strictly after the predecessor final record must be recoverable");

            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                checkpoint,
                "recovery must preserve the durable record checkpoint"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                writer_bytes[1] + writer_bytes[2],
                "only records after the checkpoint may be counted as unread"
            );
            assert!(
                !predecessor_bytes.is_empty() && predecessor_bytes.len() == 3,
                "fixture should include records before and after the undecodable predecessor payload"
            );
            assert_eq!(
                tokio::fs::metadata(&predecessor_path)
                    .await
                    .expect("predecessor metadata should load")
                    .len(),
                predecessor_len_before,
                "recovery must not truncate the predecessor file"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer metadata should load")
                    .len(),
                writer_len_before
            );

            writer.close();
            let second = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("unread read must not hang")
                .expect("unread read should not fail")
                .expect("first unread record should be present");
            assert_eq!(ConditionalRecord::new(2), second);
            let third = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("unread read must not hang")
                .expect("unread read should not fail")
                .expect("second unread record should be present");
            assert_eq!(ConditionalRecord::new(3), third);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                checkpoint,
                "startup replay must not acknowledge unread records"
            );

            acknowledge(second).await;
            acknowledge(third).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("EOF drain must not hang")
                .expect("EOF drain should not fail");
            assert_eq!(None, eof);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("finalization must not hang")
                .expect("finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 10);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_predecessor_checkpoint_equal_is_not_skipped() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let ConditionalWrappedWindow {
                ledger,
                predecessor_path,
                writer_path,
                ..
            } = prepare_conditional_wrapped_window(
                data_dir.clone(),
                &[(5, 1), (6, 0), (7, 1)],
                &[(8, 1), (9, 2), (10, 3)],
                7,
            )
            .await;
            let predecessor_len_before = tokio::fs::metadata(&predecessor_path)
                .await
                .expect("predecessor metadata should load")
                .len();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("writer metadata should load")
                .len();
            drop(ledger);

            let startup = timeout(
                Duration::from_secs(5),
                try_create_conditional_buffer(data_dir),
            )
            .await
            .expect("equal-predecessor validation must not hang");
            let Err(error) = startup else {
                panic!(
                    "predecessor checkpoint equality must retain exact validation and fail on the undecodable historical payload"
                );
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("record checkpoint payload at record 6 could not be decoded"),
                "{message}"
            );
            assert!(
                !message.contains("precedes the first record"),
                "the predecessor scan must not have been skipped: {message}"
            );
            assert_eq!(
                tokio::fs::metadata(&predecessor_path)
                    .await
                    .expect("predecessor metadata should load")
                    .len(),
                predecessor_len_before
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer metadata should load")
                    .len(),
                writer_len_before
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_ambiguous_predecessor_classification_is_not_skipped() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let ConditionalWrappedWindow {
                ledger,
                predecessor_path,
                writer_path,
                ..
            } = prepare_conditional_wrapped_window(
                data_dir.clone(),
                &[(5, 1), (6, 0), (7, 0)],
                &[(8, 1), (9, 2), (10, 3)],
                8,
            )
            .await;
            let predecessor_len_before = tokio::fs::metadata(&predecessor_path)
                .await
                .expect("predecessor metadata should load")
                .len();
            let writer_len_before = tokio::fs::metadata(&writer_path)
                .await
                .expect("writer metadata should load")
                .len();
            drop(ledger);

            let startup = timeout(
                Duration::from_secs(5),
                try_create_conditional_buffer(data_dir),
            )
            .await
            .expect("ambiguous-predecessor validation must not hang");
            let Err(error) = startup else {
                panic!(
                    "an undecodable final predecessor record leaves classification ambiguous and must not skip exact validation"
                );
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("record checkpoint payload at record 6 could not be decoded"),
                "{message}"
            );
            assert!(
                !message.contains("precedes the first record"),
                "the predecessor scan must not have been skipped: {message}"
            );
            assert_eq!(
                tokio::fs::metadata(&predecessor_path)
                    .await
                    .expect("predecessor metadata should load")
                    .len(),
                predecessor_len_before
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer metadata should load")
                    .len(),
                writer_len_before
            );
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn same_file_startup_corrupt_unread_frame_is_accounted_and_finalizes() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window = prepare_same_file_sized_window(
                data_dir.clone(),
                &[(3, 8), (4, 9), (5, 10)],
                &[0],
                2,
            )
            .await;
            let corrupt_bytes = window.record_bytes[0];
            let valid_bytes_two = window.record_bytes[1];
            let valid_bytes_three = window.record_bytes[2];
            let writer_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("same-file writer metadata should load")
                .len();

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("same-file recovery must not hang")
            .expect("same-file recovery should succeed");

            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                2,
                "recovery must preserve the durable record checkpoint"
            );
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(
                ledger.get_total_buffer_size(),
                corrupt_bytes + valid_bytes_two + valid_bytes_three,
                "startup must count the corrupt frame and both valid unread records"
            );
            assert_eq!(
                tokio::fs::metadata(&window.data_file_path)
                    .await
                    .expect("same-file writer metadata should load")
                    .len(),
                writer_len_before,
                "same-file recovery must not truncate the writer file"
            );

            writer.close();
            let mut corrupt_errors = 0u32;
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("same-file read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                        corrupt_errors += 1;
                        assert_eq!(
                            ledger.get_total_buffer_size(),
                            valid_bytes_two + valid_bytes_three,
                            "the corrupt frame bytes must be removed exactly once"
                        );
                        assert_eq!(
                            usage.snapshot().dropped_event_byte_size,
                            corrupt_bytes,
                            "the corrupt frame bytes must be recorded as dropped"
                        );
                        assert_eq!(
                            ledger.state().get_last_reader_record_id(),
                            2,
                            "dropping the corrupt frame must not advance the durable checkpoint"
                        );
                    }
                    Err(error) => panic!("unexpected same-file read error: {error}"),
                }
            }

            assert_eq!(
                valid_records,
                vec![SizedRecord::new(9), SizedRecord::new(10)],
                "all valid unread records must remain readable in order"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three,
                "valid records must remain accounted before acknowledgement"
            );
            // The corrupt record ID 3 is skipped by a synthetic gap marker once the next valid
            // record is read; eligible gap markers are processed without a later acknowledgement.
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                3,
                "the corrupt one-event gap must advance the durable checkpoint once before acknowledgement"
            );

            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "same-file finalization hung: total_buffer_size={}, dropped_bytes={}, corrupt_errors={corrupt_errors}",
                        ledger.get_total_buffer_size(),
                        usage.snapshot().dropped_event_byte_size
                    )
                })
                .expect("same-file finalization should succeed");

            assert_eq!(
                corrupt_errors, 1,
                "the complete corrupt unread frame must surface exactly once"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                0,
                "no phantom occupancy may remain after acknowledgement"
            );
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                corrupt_bytes,
                "corrupt frame accounting must be applied exactly once"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                5,
                "acknowledging valid records must advance the checkpoint to the final record"
            );
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn same_file_startup_corrupt_only_unread_tail_is_accounted_and_finalizes() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window = prepare_same_file_sized_window(data_dir.clone(), &[(3, 8)], &[0], 2).await;
            let corrupt_bytes = window.record_bytes[0];
            let writer_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("same-file writer metadata should load")
                .len();

            {
                let (mut writer, mut reader, ledger, usage) = timeout(
                    Duration::from_secs(5),
                    try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
                )
                .await
                .expect("corrupt-only same-file recovery must not hang")
                .expect("corrupt-only same-file recovery should succeed");

                assert_eq!(ledger.get_current_reader_file_id(), 1);
                assert_eq!(ledger.get_current_writer_file_id(), 1);
                assert_eq!(ledger.state().get_last_reader_record_id(), 2);
                assert_eq!(ledger.state().get_next_writer_record_id(), 4);
                assert_eq!(ledger.get_total_buffer_size(), corrupt_bytes);
                assert_eq!(
                    tokio::fs::metadata(&window.data_file_path)
                        .await
                        .expect("same-file writer metadata should load")
                        .len(),
                    writer_len_before
                );

                writer.close();
                let error = timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("corrupt-only read must not hang")
                    .expect_err("corrupt-only unread tail must surface a checksum error");
                assert!(matches!(
                    error,
                    crate::variants::disk_v2::ReaderError::Checksum { .. }
                ));
                assert_eq!(ledger.get_total_buffer_size(), 0);
                assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
                let eof = timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("corrupt-only EOF drain must not hang")
                    .expect("corrupt-only EOF drain should not fail");
                assert_eq!(None, eof);
                timeout(Duration::from_secs(5), reader.finish())
                    .await
                    .expect("corrupt-only finalization must not hang")
                    .expect("corrupt-only finalization should succeed");
                assert_eq!(ledger.get_total_buffer_size(), 0);
                assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
                assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            }

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("corrupt-only second reopen must not hang")
            .expect("corrupt-only second reopen should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.get_total_buffer_size(), corrupt_bytes);
            writer.close();
            let error = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("corrupt-only second read must not hang")
                .expect_err("corrupt-only unread tail must remain reportable after restart");
            assert!(matches!(
                error,
                crate::variants::disk_v2::ReaderError::Checksum { .. }
            ));
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("corrupt-only second EOF drain must not hang")
                .expect("corrupt-only second EOF drain should not fail");
            assert_eq!(None, eof);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("corrupt-only second finalization must not hang")
                .expect("corrupt-only second finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn same_file_startup_multiple_corrupt_unread_frames_are_accounted_once() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window = prepare_same_file_sized_window(
                data_dir.clone(),
                &[(3, 8), (4, 9), (5, 10), (6, 11)],
                &[0, 1],
                2,
            )
            .await;
            let corrupt_bytes_one = window.record_bytes[0];
            let corrupt_bytes_two = window.record_bytes[1];
            let valid_bytes_one = window.record_bytes[2];
            let valid_bytes_two = window.record_bytes[3];
            let writer_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("same-file writer metadata should load")
                .len();

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("multiple-corrupt same-file recovery must not hang")
            .expect("multiple-corrupt same-file recovery should succeed");

            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            assert_eq!(ledger.state().get_next_writer_record_id(), 7);
            assert_eq!(
                ledger.get_total_buffer_size(),
                corrupt_bytes_one + corrupt_bytes_two + valid_bytes_one + valid_bytes_two
            );
            assert_eq!(
                tokio::fs::metadata(&window.data_file_path)
                    .await
                    .expect("same-file writer metadata should load")
                    .len(),
                writer_len_before
            );

            writer.close();
            let mut corrupt_errors = 0u32;
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("multiple-corrupt same-file read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                        corrupt_errors += 1;
                        let expected_dropped = if corrupt_errors == 1 {
                            corrupt_bytes_one
                        } else {
                            corrupt_bytes_one + corrupt_bytes_two
                        };
                        let expected_remaining = if corrupt_errors == 1 {
                            corrupt_bytes_two + valid_bytes_one + valid_bytes_two
                        } else {
                            valid_bytes_one + valid_bytes_two
                        };
                        assert!(corrupt_errors <= 2);
                        assert_eq!(
                            usage.snapshot().dropped_event_byte_size,
                            expected_dropped
                        );
                        assert_eq!(ledger.get_total_buffer_size(), expected_remaining);
                        assert_eq!(ledger.state().get_last_reader_record_id(), 2);
                    }
                    Err(error) => panic!("unexpected multiple-corrupt read error: {error}"),
                }
            }

            assert_eq!(
                corrupt_errors, 2,
                "each complete corrupt unread frame must surface exactly once"
            );
            assert_eq!(
                valid_records,
                vec![SizedRecord::new(10), SizedRecord::new(11)]
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_one + valid_bytes_two
            );
            // Corrupt record IDs 3 and 4 form one synthetic gap of two events, which is processed
            // as soon as the following valid record is read, before its acknowledgement arrives.
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                4,
                "the corrupt two-event gap must advance the durable checkpoint before acknowledgement"
            );

            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "multiple-corrupt finalization hung: total_buffer_size={}, dropped_bytes={}, corrupt_errors={corrupt_errors}",
                        ledger.get_total_buffer_size(),
                        usage.snapshot().dropped_event_byte_size
                    )
                })
                .expect("multiple-corrupt finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                corrupt_bytes_one + corrupt_bytes_two
            );
            assert_eq!(ledger.state().get_last_reader_record_id(), 6);
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn same_file_checkpoint_inside_writer_replays_prefix_before_corrupt_unread() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window = prepare_same_file_sized_window(
                data_dir.clone(),
                &[(1, 8), (2, 9), (3, 10), (4, 11)],
                &[2],
                2,
            )
            .await;
            let corrupt_bytes = window.record_bytes[2];
            let valid_bytes = window.record_bytes[3];
            let writer_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("same-file writer metadata should load")
                .len();

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("in-writer checkpoint recovery must not hang")
            .expect("in-writer checkpoint recovery should succeed");

            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
            assert_eq!(
                ledger.get_total_buffer_size(),
                corrupt_bytes + valid_bytes,
                "acknowledged prefix records must be excluded from unread occupancy"
            );
            assert_eq!(
                tokio::fs::metadata(&window.data_file_path)
                    .await
                    .expect("same-file writer metadata should load")
                    .len(),
                writer_len_before
            );

            writer.close();
            let mut corrupt_errors = 0u32;
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("in-writer checkpoint read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                        corrupt_errors += 1;
                        assert_eq!(ledger.get_total_buffer_size(), valid_bytes);
                        assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
                        assert_eq!(ledger.state().get_last_reader_record_id(), 2);
                    }
                    Err(error) => panic!("unexpected in-writer checkpoint error: {error}"),
                }
            }

            assert_eq!(
                corrupt_errors, 1,
                "the corrupt frame after the in-writer checkpoint must surface exactly once"
            );
            assert_eq!(valid_records, vec![SizedRecord::new(11)]);
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes,
                "only the post-checkpoint valid record should remain unread"
            );
            // The corrupt record ID 3 is processed as a synthetic one-event gap marker before the
            // following valid record is acknowledged.
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                3,
                "the corrupt one-event gap must advance the durable checkpoint once before acknowledgement"
            );

            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("in-writer checkpoint finalization must not hang")
                .expect("in-writer checkpoint finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
        }
    })
    .await;
}

#[tokio::test]
async fn same_file_checkpoint_inside_multi_event_record_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window =
                prepare_same_file_multi_event_window(data_dir.clone(), &[(1, 4)], 2).await;
            let file_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("multi-event data file metadata should load")
                .len();
            let result = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("overlapping checkpoint recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((mut writer, mut reader, ledger)) => {
                    let checkpoint = ledger.state().get_last_reader_record_id();
                    let total_buffer_size = ledger.get_total_buffer_size();
                    writer.close();
                    let outcome = timeout(Duration::from_secs(5), reader.next()).await;
                    let detail = match outcome {
                        Ok(Ok(Some(record))) => {
                            let events = record.event_count();
                            acknowledge(record).await;
                            let after_ack = timeout(Duration::from_secs(5), reader.next()).await;
                            let after_ack_detail = match after_ack {
                                Ok(Ok(Some(extra))) => {
                                    format!("another record with {} event(s)", extra.event_count())
                                }
                                Ok(Ok(None)) => "reader returned EOF".to_string(),
                                Ok(Err(read_error)) => format!("read failed: {read_error}"),
                                Err(_) => "read timed out".to_string(),
                            };
                            format!(
                                "delivered record with {events} event(s); after acknowledgement: {after_ack_detail}, checkpoint={}, total_buffer_size={}",
                                ledger.state().get_last_reader_record_id(),
                                ledger.get_total_buffer_size()
                            )
                        }
                        Ok(Ok(None)) => "reader returned EOF".to_string(),
                        Ok(Err(read_error)) => format!("read failed: {read_error}"),
                        Err(_) => "read timed out".to_string(),
                    };
                    panic!(
                        "startup unexpectedly succeeded with reader checkpoint {checkpoint} and total_buffer_size {total_buffer_size}; {detail}"
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("reader record checkpoint falls inside record 1..=4"),
                "{message}"
            );
            assert!(message.contains("reader file 1"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert!(message.contains("reader record checkpoint 2"), "{message}");
            assert_eq!(
                tokio::fs::metadata(&window.data_file_path)
                    .await
                    .expect("multi-event data file metadata should load")
                    .len(),
                file_len_before,
                "rejecting an overlapping checkpoint must not truncate the writer file"
            );

            let config = exact_buffer_config(data_dir);
            let ledger = Arc::new(
                Ledger::load_or_create(config, BufferUsageHandle::noop())
                    .await
                    .expect("ledger should reload after rejected recovery"),
            );
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
        }
    })
    .await;
}

#[tokio::test]
async fn same_file_checkpoint_inside_prefixed_multi_event_record_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window =
                prepare_same_file_multi_event_window(data_dir.clone(), &[(1, 1), (2, 3)], 3).await;
            let file_len_before = tokio::fs::metadata(&window.data_file_path)
                .await
                .expect("multi-event data file metadata should load")
                .len();
            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("overlapping checkpoint recovery must not hang")
            else {
                panic!("checkpoint inside prefixed multi-event record must fail explicitly");
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("reader record checkpoint falls inside record 2..=4"),
                "{message}"
            );
            assert_eq!(
                tokio::fs::metadata(&window.data_file_path)
                    .await
                    .expect("multi-event data file metadata should load")
                    .len(),
                file_len_before,
                "rejecting an overlapping checkpoint must not truncate the writer file"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn same_file_checkpoint_at_exact_multi_event_record_boundary_recovers_unread_records() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window =
                prepare_same_file_multi_event_window(data_dir.clone(), &[(1, 4), (5, 2)], 4).await;
            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("same-file multi-event recovery must not hang")
                    .expect("checkpoint at exact record boundary must recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.get_total_buffer_size(), window.record_bytes[1]);
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                7,
                "fixture should include the trailing unread record"
            );

            writer.close();
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("multi-event boundary read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(error) => panic!("unexpected multi-event boundary error: {error}"),
                }
            }
            assert_eq!(
                valid_records,
                vec![MultiEventRecord::new(2)],
                "only the post-boundary record should be delivered"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                4,
                "startup replay must not acknowledge the unread record"
            );
            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("multi-event boundary finalization must not hang")
                .expect("multi-event boundary finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 6);
        }
    })
    .await;
}

#[tokio::test]
async fn same_file_checkpoint_before_first_multi_event_record_delivers_all_unread_records() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window =
                prepare_same_file_multi_event_window(data_dir.clone(), &[(3, 2), (5, 1)], 2).await;
            let expected_unread_bytes = window.record_bytes.iter().sum::<u64>();
            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("same-file zero-prefix recovery must not hang")
                    .expect("checkpoint before first physical record must recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            assert_eq!(ledger.get_total_buffer_size(), expected_unread_bytes);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);

            writer.close();
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("zero-prefix multi-event read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(error) => panic!("unexpected zero-prefix multi-event error: {error}"),
                }
            }
            assert_eq!(
                valid_records,
                vec![MultiEventRecord::new(2), MultiEventRecord::new(1)],
                "all unread records must be delivered in order"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                2,
                "startup bypass must not acknowledge unread records"
            );
            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("zero-prefix multi-event finalization must not hang")
                .expect("zero-prefix multi-event finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
        }
    })
    .await;
}

#[tokio::test]
async fn same_file_checkpoint_after_final_multi_event_record_does_not_redeliver() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            prepare_same_file_multi_event_window(data_dir.clone(), &[(1, 4)], 4).await;
            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("same-file post-final boundary recovery must not hang")
                    .expect("checkpoint after final record must recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.get_total_buffer_size(), 0);

            writer.close();
            let next = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("post-final reader must not hang")
                .expect("post-final reader should not fail");
            assert_eq!(
                next, None,
                "fully acknowledged record must not be redelivered"
            );
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("post-final finalization must not hang")
                .expect("post-final finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_torn_only_writer_file_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, torn_len) =
                prepare_torn_writer_exact_state(data_dir.clone()).await;
            assert!(torn_len > 0);
            let result = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("torn-only reader-ahead recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, ledger)) => {
                    let writer_len_after = tokio::fs::metadata(&writer_path)
                        .await
                        .expect("torn writer metadata should load")
                        .len();
                    panic!(
                        "torn-only reader-ahead writer file unexpectedly recovered silently: reader_file={} writer_file={} total_buffer_size={} last_reader={} writer_next={} torn_len_before={} writer_len_after={writer_len_after}",
                        ledger.get_current_reader_file_id(),
                        ledger.get_current_writer_file_id(),
                        ledger.get_total_buffer_size(),
                        ledger.state().get_last_reader_record_id(),
                        ledger.state().get_next_writer_record_id(),
                        torn_len,
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("contained no recoverable unread records after writer validation"),
                "{message}"
            );
            assert!(
                message.contains("required writer data file"),
                "{message}"
            );
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert!(
                message.contains(&format!(
                    "reader record checkpoint {EXACT_READER_LAST_RECORD_ID}"
                )),
                "{message}"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("worker writer metadata should load")
                    .len(),
                0,
                "writer validation should truncate the torn-only writer file"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail"),
                "rejected recovery must not advance into the reader-ahead file"
            );
            let config = exact_buffer_config(data_dir);
            let ledger = Arc::new(
                Ledger::load_or_create(config, BufferUsageHandle::noop())
                    .await
                    .expect("ledger should reload after rejected torn-only recovery"),
            );
            assert_eq!(ledger.get_current_reader_file_id(), 2);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID
            );
            assert_eq!(
                ledger.state().get_next_writer_record_id(),
                EXACT_WRITER_NEXT_RECORD_ID
            );
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_acked_prefix_torn_tail_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, prefix_bytes, torn_len) =
                prepare_acked_prefix_torn_tail_exact_state(data_dir.clone()).await;
            assert!(prefix_bytes < torn_len);
            let result = timeout(
                Duration::from_secs(5),
                try_create_exact_buffer(data_dir.clone()),
            )
            .await
            .expect("acked-prefix torn-tail recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, ledger)) => {
                    panic!(
                        "acked-prefix torn-tail reader-ahead state unexpectedly recovered silently: reader_file={} writer_file={} total_buffer_size={} last_reader={} writer_next={} prefix_bytes={} torn_len_before={}",
                        ledger.get_current_reader_file_id(),
                        ledger.get_current_writer_file_id(),
                        ledger.get_total_buffer_size(),
                        ledger.state().get_last_reader_record_id(),
                        ledger.state().get_next_writer_record_id(),
                        prefix_bytes,
                        torn_len,
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(
                message.contains("contained no recoverable unread records after writer validation"),
                "{message}"
            );
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("acked-prefix writer metadata should load")
                    .len(),
                prefix_bytes,
                "validation should truncate only the torn tail and preserve the acknowledged prefix"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking reader data file should not fail"),
                "rejected recovery must not advance into the reader-ahead file"
            );
            let config = exact_buffer_config(data_dir);
            let ledger = Arc::new(
                Ledger::load_or_create(config, BufferUsageHandle::noop())
                    .await
                    .expect("ledger should reload after rejected acked-prefix torn-tail recovery"),
            );
            assert_eq!(ledger.get_current_reader_file_id(), 2);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_empty_writer_file_unread_records_fails_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path) =
                prepare_empty_writer_reader_ahead_state(data_dir.clone(), 0, 2).await;
            let Err(error) = timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                .await
                .expect("empty-writer reader-ahead recovery must not hang")
            else {
                panic!(
                    "originally empty writer file with expected unread records must fail explicitly"
                );
            };
            let message = error.to_string();
            assert!(
                message.contains("required writer data file is missing"),
                "{message}"
            );
            assert!(message.contains("reader file 2"), "{message}");
            assert!(message.contains("writer file 1"), "{message}");
            assert!(message.contains("reader record checkpoint 0"), "{message}");
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("empty writer metadata should load")
                    .len(),
                0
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
async fn reader_ahead_with_empty_writer_file_no_unread_records_aligns_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            prepare_empty_writer_reader_ahead_state(data_dir.clone(), 0, 1).await;
            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("empty reader-ahead recovery window must not hang")
                    .expect("legitimately empty writer file with no unread records must align");
            assert_eq!(ledger.get_current_reader_file_id(), 2);
            assert_eq!(ledger.get_current_writer_file_id(), 2);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 0);

            writer.close();
            let next = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("empty reader-ahead buffer read must not hang")
                .expect("empty reader-ahead buffer read should not fail");
            assert_eq!(next, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("empty reader-ahead finalization must not hang")
                .expect("empty reader-ahead finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_with_valid_unread_writer_file_recovers_in_production_startup() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let record_bytes = prepare_valid_unread_writer_file_state(data_dir.clone()).await;
            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("valid unread writer file recovery must not hang")
                    .expect("valid unread writer file must recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 0);
            assert_eq!(ledger.get_total_buffer_size(), record_bytes);

            writer.close();
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("valid unread writer read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(error) => panic!("unexpected valid unread writer error: {error}"),
                }
            }
            assert_eq!(valid_records, vec![MultiEventRecord::new(1)]);
            assert_eq!(ledger.state().get_last_reader_record_id(), 0);
            for record in valid_records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("valid unread writer finalization must not hang")
                .expect("valid unread writer finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);
        }
    })
    .await;
}

/// Builds a test-only stale cross-file checkpoint: file 0 holds acknowledged records 1-2, file 1
/// holds acknowledged record 3 and unread record 4, while the persisted reader file checkpoint
/// still points at file 0. This is an invariant fixture for the other stale-file-checkpoint
/// direction, not a claimed natural crash sequence.
async fn prepare_stale_cross_file_reader_checkpoint_state(data_dir: PathBuf) -> u64 {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(4096)
        .max_record_size(4096)
        .build()
        .expect("creating stale cross-file checkpoint config should not fail");
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("ledger should load"),
    );
    let mut record4_bytes = 0u64;

    for (file_id, records) in [
        (0u16, [(1u64, 32u32), (2u64, 33u32)]),
        (1u16, [(3u64, 34u32), (4u64, 35u32)]),
    ] {
        let data_file_path = ledger.get_data_file_path(file_id);
        let data_file = ledger
            .filesystem()
            .open_file_writable_atomic(&data_file_path)
            .await
            .expect("stale checkpoint data file should be created");
        let mut writer = RecordWriter::new(
            data_file,
            0,
            ledger.config().write_buffer_size,
            ledger.config().max_data_file_size,
            ledger.config().max_record_size,
        );
        for (record_id, payload_size) in records {
            let (bytes_written, flush_result) = writer
                .write_record(record_id, SizedRecord::new(payload_size))
                .await
                .expect("stale checkpoint record should write");
            assert_eq!(flush_result, None);
            if record_id == 4 {
                record4_bytes =
                    u64::try_from(bytes_written).expect("record size should fit in u64");
            }
        }
        writer
            .flush()
            .await
            .expect("stale checkpoint writer flush should succeed");
        writer
            .sync_all()
            .await
            .expect("stale checkpoint writer sync should succeed");
    }

    ledger.state().increment_writer_file_id();
    // SAFETY: This test-only fixture writes contiguous record IDs 1..=4 directly and sets the
    // writer checkpoint to the next ID, matching the existing test fixtures.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(5);
    }
    ledger.state().increment_last_reader_record_id(3);
    ledger.flush().expect("ledger flush should succeed");

    assert_eq!(ledger.get_current_reader_file_id(), 0);
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.state().get_last_reader_record_id(), 3);
    assert_eq!(ledger.state().get_next_writer_record_id(), 5);
    assert!(
        tokio::fs::try_exists(ledger.get_data_file_path(0))
            .await
            .expect("checking file 0 should not fail")
    );
    assert!(
        tokio::fs::try_exists(ledger.get_data_file_path(1))
            .await
            .expect("checking file 1 should not fail")
    );

    record4_bytes
}

#[tokio::test]
async fn stale_reader_file_checkpoint_behind_record_checkpoint_recovers_unread_tail() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let record4_bytes =
                prepare_stale_cross_file_reader_checkpoint_state(data_dir.clone()).await;

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 4096),
            )
            .await
            .expect("stale cross-file checkpoint reopen must not hang")
            .expect("stale cross-file checkpoint should recover");

            assert_eq!(
                ledger.get_current_reader_file_id(),
                1,
                "startup should advance the stale reader file checkpoint to the writer file"
            );
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                3,
                "startup must preserve the durable record checkpoint"
            );
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
            assert_eq!(
                ledger.get_total_buffer_size(),
                record4_bytes,
                "only record 4 should be counted as unread"
            );

            let record = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("stale cross-file checkpoint read must not hang")
                .expect("stale cross-file checkpoint read should not fail")
                .expect("record 4 should remain available");
            assert_eq!(
                record,
                SizedRecord::new(35),
                "acknowledged prefix records must not be redelivered"
            );
            acknowledge(record).await;
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("stale cross-file checkpoint EOF must not hang")
                .expect("stale cross-file checkpoint EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("stale cross-file checkpoint finalization must not hang")
                .expect("stale cross-file checkpoint finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

#[tokio::test]
async fn reader_ahead_recovery_early_close_persists_acknowledged_prefix() {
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
            .expect("reader-ahead recovery must not hang")
            .expect("reader-ahead recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);

            let second = reader
                .next()
                .await
                .expect("second read should not fail")
                .expect("second record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_FIRST_UNREAD_EVENTS), second);
            let third = reader
                .next()
                .await
                .expect("third read should not fail")
                .expect("third record should be present");
            assert_eq!(MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS), third);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID,
                "unacknowledged reads must not advance the durable record checkpoint"
            );

            acknowledge(second).await;
            timeout(
                Duration::from_secs(5),
                reader.close(u64::from(EXACT_SECOND_UNREAD_EVENTS)),
            )
            .await
            .expect("early close after recovery must not hang")
            .expect("early close after recovery should persist returned acknowledgements");

            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID + u64::from(EXACT_FIRST_UNREAD_EVENTS),
                "early close must persist only the returned record's acknowledgement"
            );
            assert_eq!(
                ledger.get_current_reader_file_id(),
                EXACT_WRITER_FILE_ID,
                "early close must leave the reader file checkpoint on the rewound writer file"
            );

            drop(third);
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) =
                timeout(Duration::from_secs(5), try_create_exact_buffer(data_dir))
                    .await
                    .expect("reopen after early close must not hang")
                    .expect("reopen after early close should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), EXACT_WRITER_FILE_ID);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_READER_LAST_RECORD_ID + u64::from(EXACT_FIRST_UNREAD_EVENTS)
            );
            let third_again = reader
                .next()
                .await
                .expect("reopen read should not fail")
                .expect("unreturned record should replay after early close");
            assert_eq!(
                third_again,
                MultiEventRecord::new(EXACT_SECOND_UNREAD_EVENTS),
                "only the unreturned record should remain unread"
            );
            acknowledge(third_again).await;
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("early-close EOF must not hang")
                .expect("early-close EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("early-close finalization must not hang")
                .expect("early-close finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                EXACT_WRITER_NEXT_RECORD_ID - 1
            );
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn same_file_corrupt_gap_checkpoint_survives_restart_without_reaccounting() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let window = prepare_same_file_sized_window(
                data_dir.clone(),
                &[(3, 8), (4, 9), (5, 10)],
                &[0],
                2,
            )
            .await;
            let corrupt_bytes = window.record_bytes[0];
            let valid_bytes_two = window.record_bytes[1];
            let valid_bytes_three = window.record_bytes[2];

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
            )
            .await
            .expect("corrupt-gap restart fixture recovery must not hang")
            .expect("corrupt-gap restart fixture recovery should succeed");

            writer.close();
            let error = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("corrupt-gap read must not hang")
                .expect_err("corrupt frame should surface");
            assert!(matches!(
                error,
                crate::variants::disk_v2::ReaderError::Checksum { .. }
            ));
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);

            let fourth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("record 4 read must not hang")
                .expect("record 4 read should not fail")
                .expect("record 4 should be delivered");
            assert_eq!(fourth, SizedRecord::new(9));
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);

            let fifth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("record 5 read must not hang")
                .expect("record 5 read should not fail")
                .expect("record 5 should be delivered");
            assert_eq!(fifth, SizedRecord::new(10));
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                3,
                "the synthetic corrupt-frame gap marker should advance the durable checkpoint"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three,
                "gap-marker processing must not remove unread valid bytes"
            );
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                corrupt_bytes,
                "corrupt bytes must be accounted exactly once before restart"
            );

            ledger.flush().expect("ledger flush should succeed");
            drop(fourth);
            drop(fifth);
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger, reopened_usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("corrupt-gap restart must not hang")
            .expect("persisted corrupt-gap checkpoint should recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three,
                "restart must not count the corrupt frame bytes again"
            );
            assert_eq!(
                reopened_usage.snapshot().dropped_event_byte_size,
                0,
                "restart must not re-account the corrupt frame"
            );
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                corrupt_bytes,
                "the original process's corrupt-frame accounting must remain unchanged"
            );

            writer.close();
            let fourth_again = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("restart record 4 read must not hang")
                .expect("restart record 4 read should not fail")
                .expect("record 4 should be recovered");
            assert_eq!(fourth_again, SizedRecord::new(9));
            let fifth_again = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("restart record 5 read must not hang")
                .expect("restart record 5 read should not fail")
                .expect("record 5 should be recovered");
            assert_eq!(fifth_again, SizedRecord::new(10));
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                3,
                "restart replay must not advance the checkpoint past the corrupt prefix"
            );
            acknowledge(fourth_again).await;
            acknowledge(fifth_again).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("corrupt-gap restart EOF must not hang")
                .expect("corrupt-gap restart EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("corrupt-gap restart finalization must not hang")
                .expect("corrupt-gap restart finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

#[tokio::test]
async fn wrapped_reader_ahead_partial_ack_recovery_skips_acknowledged_prefix() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let ConditionalWrappedWindow {
                ledger,
                writer_bytes,
                ..
            } = prepare_conditional_wrapped_window(
                data_dir.clone(),
                &[(5, 1), (6, 1), (7, 1)],
                &[(8, 1), (9, 2), (10, 3)],
                8,
            )
            .await;
            let unread_bytes = writer_bytes[1] + writer_bytes[2];
            drop(ledger);

            let (writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_conditional_buffer(data_dir.clone()),
            )
            .await
            .expect("wrapped partial-ack recovery must not hang")
            .expect("wrapped partial-ack recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 8);
            assert_eq!(ledger.get_total_buffer_size(), unread_bytes);

            let second = reader
                .next()
                .await
                .expect("wrapped first unread read should not fail")
                .expect("wrapped first unread record should be present");
            assert_eq!(second, ConditionalRecord::new(2));
            acknowledge(second).await;
            tokio::task::yield_now().await;

            let third = reader
                .next()
                .await
                .expect("wrapped second unread read should not fail")
                .expect("wrapped second unread record should be present");
            assert_eq!(third, ConditionalRecord::new(3));
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                9,
                "record 9 acknowledgement should advance the durable checkpoint"
            );
            assert_eq!(
                ledger.get_current_reader_file_id(),
                0,
                "reader file checkpoint must remain on the rewound writer file"
            );

            ledger.flush().expect("ledger flush should succeed");
            drop(reader);
            drop(writer);
            drop(ledger);

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_conditional_buffer(data_dir),
            )
            .await
            .expect("wrapped partial-ack restart must not hang")
            .expect("wrapped partial-ack checkpoint should recover");
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 9);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[2]);

            let third_again = reader
                .next()
                .await
                .expect("wrapped restart read should not fail")
                .expect("wrapped unread record should remain available");
            assert_eq!(
                third_again,
                ConditionalRecord::new(3),
                "acknowledged wrapped prefix must not be redelivered"
            );
            acknowledge(third_again).await;
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped partial-ack EOF must not hang")
                .expect("wrapped partial-ack EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("wrapped partial-ack finalization must not hang")
                .expect("wrapped partial-ack finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 10);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

async fn write_sized_records_direct(
    ledger: &Arc<Ledger<ProductionFilesystem>>,
    data_file_id: u16,
    records: &[(u64, u32)],
) -> Vec<u64> {
    let data_file_path = ledger.get_data_file_path(data_file_id);
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&data_file_path)
        .await
        .expect("direct data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    let mut record_bytes = Vec::with_capacity(records.len());
    for &(record_id, payload_size) in records {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, SizedRecord::new(payload_size))
            .await
            .expect("direct record should write");
        assert_eq!(flush_result, None);
        record_bytes.push(u64::try_from(bytes_written).expect("record size should fit into u64"));
    }
    writer
        .flush()
        .await
        .expect("direct writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("direct writer sync should succeed");
    record_bytes
}

async fn corrupt_record_length_delimiter(
    data_file_path: &Path,
    record_start: usize,
    replacement: u64,
) {
    let mut data_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data_file_path)
        .await
        .expect("open should not fail");
    data_file
        .seek(std::io::SeekFrom::Start(
            u64::try_from(record_start).expect("record offset should fit into u64"),
        ))
        .await
        .expect("seek should not fail");
    data_file
        .write_all(&replacement.to_be_bytes())
        .await
        .expect("delimiter write should not fail");
    data_file.sync_all().await.expect("sync should not fail");
}

async fn prepare_reader_ahead_corrupt_delimiter_fixture(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf, Vec<u8>, Vec<u8>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("b01 ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 2);

    let record_bytes =
        write_sized_records_direct(&ledger, 1, &[(1, 8), (2, 9), (3, 10), (4, 11)]).await;
    // SAFETY: This fixture constructs the durable writer checkpoint explicitly.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(5);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger.flush().expect("b01 ledger flush should succeed");

    let writer_path = ledger.get_data_file_path(1);
    let reader_path = ledger.get_data_file_path(2);
    assert!(
        !tokio::fs::try_exists(&reader_path)
            .await
            .expect("checking b01 reader file should not fail")
    );
    let file_len = tokio::fs::metadata(&writer_path)
        .await
        .expect("b01 writer metadata should load")
        .len();
    assert_eq!(file_len, record_bytes.iter().sum::<u64>());
    drop(ledger);

    let corrupt_start = record_bytes[0] + record_bytes[1];
    let corrupt_start_usize =
        usize::try_from(corrupt_start).expect("corrupt offset should fit into usize");
    let replacement = file_len - corrupt_start;
    corrupt_record_length_delimiter(&writer_path, corrupt_start_usize, replacement).await;
    let bytes_before = tokio::fs::read(&writer_path)
        .await
        .expect("b01 writer bytes should read");
    let ledger_before = tokio::fs::read(data_dir_path(&writer_path))
        .await
        .expect("b01 ledger bytes should read");

    (writer_path, reader_path, bytes_before, ledger_before)
}

fn data_dir_path(writer_path: &Path) -> PathBuf {
    writer_path
        .parent()
        .expect("data file should have a parent")
        .join("buffer.db")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reader_ahead_corrupt_delimiter_does_not_discard_intact_suffix() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, reader_path, bytes_before, ledger_before) =
                prepare_reader_ahead_corrupt_delimiter_fixture(data_dir.clone()).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("b01 recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, ledger)) => {
                    let file_len_after = tokio::fs::metadata(&writer_path)
                        .await
                        .expect("b01 writer metadata should load")
                        .len();
                    panic!(
                        "corrupt delimiter before intact record 4 was accepted: reader_file={} writer_file={} total_buffer_size={} last_reader={} writer_next={} bytes_before={} bytes_after={file_len_after}",
                        ledger.get_current_reader_file_id(),
                        ledger.get_current_writer_file_id(),
                        ledger.get_total_buffer_size(),
                        ledger.state().get_last_reader_record_id(),
                        ledger.state().get_next_writer_record_id(),
                        bytes_before.len(),
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("cannot recover disk buffer checkpoint"),
                "{message}"
            );
            assert!(message.contains("refusing to truncate"), "{message}");
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("b01 writer bytes should read"),
                bytes_before,
                "failed recovery must leave the file byte-for-byte unchanged"
            );
            assert_eq!(
                tokio::fs::read(data_dir.join("buffer.db"))
                    .await
                    .expect("b01 ledger bytes should read"),
                ledger_before,
                "failed recovery must leave the ledger unchanged"
            );
            assert!(
                !tokio::fs::try_exists(&reader_path)
                    .await
                    .expect("checking b01 reader file should not fail")
            );
        }
    })
    .await;
}

async fn prepare_older_reader_corrupt_frame_fixture(data_dir: PathBuf) -> [u64; 3] {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("b02 ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 2);
    assert_eq!(ledger.get_current_reader_file_id(), 1);
    assert!(
        !tokio::fs::try_exists(ledger.get_data_file_path(0))
            .await
            .expect("checking b02 file 0 should not fail")
    );

    let file1_bytes = write_sized_records_direct(&ledger, 1, &[(3, 8), (4, 9)]).await;
    let file2_bytes = write_sized_records_direct(&ledger, 2, &[(5, 10)]).await;
    // SAFETY: This fixture constructs the durable writer checkpoint explicitly.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(6);
    }
    ledger.state().increment_last_reader_record_id(2);
    ledger.flush().expect("b02 ledger flush should succeed");
    assert_eq!(ledger.state().get_last_reader_record_id(), 2);
    assert_eq!(ledger.state().get_next_writer_record_id(), 6);

    let file1_path = ledger.get_data_file_path(1);
    let [b3, b4] = [file1_bytes[0], file1_bytes[1]];
    let b5 = file2_bytes[0];
    drop(ledger);

    corrupt_record_checksum(
        &file1_path,
        0,
        usize::try_from(b3).expect("b02 first record size should fit into usize"),
    )
    .await;

    [b3, b4, b5]
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn older_reader_file_leading_corrupt_frame_has_no_phantom_bytes() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let [corrupt_bytes, valid_bytes_two, valid_bytes_three] =
                prepare_older_reader_corrupt_frame_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
            )
            .await
            .expect("b02 recovery must not hang")
            .expect("b02 recovery should succeed");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 2);
            assert_eq!(
                ledger.get_total_buffer_size(),
                corrupt_bytes + valid_bytes_two + valid_bytes_three,
                "startup must account for the corrupt leading frame and all valid unread records"
            );

            writer.close();
            let error = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b02 first read must not hang")
                .expect_err(
                    "leading corrupt unread frame must surface through the normal read path",
                );
            assert!(
                matches!(
                    error,
                    crate::variants::disk_v2::ReaderError::Checksum { .. }
                ),
                "unexpected b02 error: {error}"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three,
                "corrupt frame bytes must be removed exactly once"
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);

            let record_two = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b02 second read must not hang")
                .expect("b02 second read should not fail")
                .expect("b02 first valid unread record must remain available");
            assert_eq!(record_two, SizedRecord::new(9));
            let record_three = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b02 third read must not hang")
                .expect("b02 third read should not fail")
                .expect("b02 second valid unread record must remain available");
            assert_eq!(record_three, SizedRecord::new(10));
            assert_eq!(
                ledger.get_total_buffer_size(),
                valid_bytes_two + valid_bytes_three
            );

            acknowledge(record_two).await;
            acknowledge(record_three).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b02 EOF must not hang")
                .expect("b02 EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("b02 finalization must not hang")
                .expect("b02 finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(usage.snapshot().dropped_event_byte_size, corrupt_bytes);

            drop(reader);
            drop(writer);
            drop(ledger);
            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 4096),
            )
            .await
            .expect("b02 restart must not hang")
            .expect("b02 restart should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(
                ledger.get_total_buffer_size(),
                0,
                "restart after full acknowledgement must not re-account the corrupt frame"
            );
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b02 restart EOF must not hang")
                .expect("b02 restart EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("b02 restart finalization must not hang")
                .expect("b02 restart finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

async fn prepare_stale_writer_corrupt_then_intact_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("b03 ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 2);

    let file1_path = ledger.get_data_file_path(1);
    let record_bytes =
        write_sized_records_direct(&ledger, 1, &[(1, 8), (2, 9), (3, 10), (4, 11), (5, 12)]).await;
    let full_len = record_bytes.iter().sum::<u64>();
    let torn_len = full_len - 8;
    set_file_length(&file1_path, full_len, torn_len)
        .await
        .expect("b03 torn tail truncation should succeed");

    // SAFETY: This fixture constructs the stale durable writer checkpoint explicitly.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(3);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger.flush().expect("b03 ledger flush should succeed");
    assert_eq!(ledger.state().get_last_reader_record_id(), 1);
    assert_eq!(ledger.state().get_next_writer_record_id(), 3);
    drop(ledger);

    let corrupt_start = record_bytes[0] + record_bytes[1];
    let corrupt_end = corrupt_start + record_bytes[2];
    corrupt_record_checksum(
        &file1_path,
        usize::try_from(corrupt_start).expect("b03 corrupt start should fit into usize"),
        usize::try_from(corrupt_end).expect("b03 corrupt end should fit into usize"),
    )
    .await;

    (file1_path, record_bytes)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reader_ahead_stale_writer_corrupt_then_intact_suffix() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, record_bytes) =
                prepare_stale_writer_corrupt_then_intact_fixture(data_dir.clone()).await;
            let expected_unread = record_bytes[1] + record_bytes[2] + record_bytes[3];
            let expected_file_len = record_bytes[0] + expected_unread;

            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("b03 recovery must not hang")
            .expect("b03 recovery should preserve the intact suffix");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
            assert_eq!(
                ledger.get_total_buffer_size(),
                expected_unread,
                "recovery must count the corrupt frame and both remaining valid unread records"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("b03 writer metadata should load")
                    .len(),
                expected_file_len,
                "writer validation must preserve the corrupt frame and the intact later record"
            );

            writer.close();
            let mut corrupt_errors = 0u32;
            let mut valid_records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("b03 read must not hang")
                {
                    Ok(Some(record)) => valid_records.push(record),
                    Ok(None) => break,
                    Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                        corrupt_errors += 1;
                        assert_eq!(
                            ledger.get_total_buffer_size(),
                            record_bytes[1] + record_bytes[3],
                            "the corrupt frame bytes must be removed exactly once"
                        );
                    }
                    Err(error) => panic!("unexpected b03 read error: {error}"),
                }
            }
            assert_eq!(corrupt_errors, 1);
            assert_eq!(
                valid_records,
                vec![SizedRecord::new(9), SizedRecord::new(11)],
                "records 2 and 4 must both survive recovery"
            );
            for record in valid_records {
                acknowledge(record).await;
            }
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b03 EOF must not hang")
                .expect("b03 EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("b03 finalization must not hang")
                .expect("b03 finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);

            drop(reader);
            drop(writer);
            drop(ledger);
            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 4096),
            )
            .await
            .expect("b03 restart must not hang")
            .expect("b03 restart should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
            assert_eq!(
                ledger.get_total_buffer_size(),
                0,
                "restart after acknowledgement must not re-account the corrupt interior frame"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("b03 restarted writer metadata should load")
                    .len(),
                expected_file_len
            );
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("b03 restart EOF must not hang")
                .expect("b03 restart EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("b03 restart finalization must not hang")
                .expect("b03 restart finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

async fn prepare_reader_ahead_corrupt_delimiter_torn_tail_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u8>, Vec<u8>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("b01 torn-tail ledger should load"),
    );
    ledger.state().increment_writer_file_id();
    ledger.increment_acked_reader_file_id();
    ledger.increment_acked_reader_file_id();

    let writer_path = ledger.get_data_file_path(1);
    let record_bytes =
        write_sized_records_direct(&ledger, 1, &[(1, 8), (2, 9), (3, 10), (4, 11), (5, 12)]).await;
    let full_len = record_bytes.iter().sum::<u64>();
    let torn_len = full_len - 8;
    set_file_length(&writer_path, full_len, torn_len)
        .await
        .expect("b01 torn-tail truncation should succeed");

    // SAFETY: This fixture constructs the durable writer checkpoint explicitly.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(5);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("b01 torn-tail ledger flush should succeed");
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(ledger.get_current_reader_file_id(), 2);
    drop(ledger);

    let corrupt_start = record_bytes[0] + record_bytes[1];
    let corrupt_start_usize =
        usize::try_from(corrupt_start).expect("corrupt offset should fit into usize");
    let replacement = torn_len - corrupt_start;
    corrupt_record_length_delimiter(&writer_path, corrupt_start_usize, replacement).await;
    let bytes_before = tokio::fs::read(&writer_path)
        .await
        .expect("b01 torn-tail writer bytes should read");
    let ledger_before = tokio::fs::read(data_dir_path(&writer_path))
        .await
        .expect("b01 torn-tail ledger bytes should read");

    (writer_path, bytes_before, ledger_before)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn writer_validation_corrupt_delimiter_does_not_discard_intact_suffix() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, bytes_before, ledger_before) =
                prepare_reader_ahead_corrupt_delimiter_torn_tail_fixture(data_dir.clone()).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("b01 torn-tail validation must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, ledger)) => {
                    let file_len_after = tokio::fs::metadata(&writer_path)
                        .await
                        .expect("b01 torn-tail writer metadata should load")
                        .len();
                    panic!(
                        "writer validation accepted/truncated corrupt delimiter before intact record 4: reader_file={} writer_file={} total_buffer_size={} last_reader={} writer_next={} bytes_before={} bytes_after={file_len_after}",
                        ledger.get_current_reader_file_id(),
                        ledger.get_current_writer_file_id(),
                        ledger.get_total_buffer_size(),
                        ledger.state().get_last_reader_record_id(),
                        ledger.state().get_next_writer_record_id(),
                        bytes_before.len(),
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("failed to validate the last written record"),
                "{message}"
            );
            assert!(message.contains("refusing to truncate"), "{message}");
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("b01 torn-tail writer bytes should read"),
                bytes_before,
                "failed writer validation must leave the file byte-for-byte unchanged"
            );
            assert_eq!(
                tokio::fs::read(data_dir.join("buffer.db"))
                    .await
                    .expect("b01 torn-tail ledger bytes should read"),
                ledger_before,
                "failed writer validation must leave the ledger unchanged"
            );
        }
    })
    .await;
}

async fn prepare_writer_size_after_reader_truncation_fixture(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf) {
    let config = DiskBufferConfigBuilder::from_path(data_dir)
        .max_data_file_size(224)
        .max_record_size(224)
        .build()
        .expect("writer-size fixture config should build");
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("writer-size fixture ledger should load"),
    );
    let writer_path = ledger.get_current_writer_data_file_path();
    let next_writer_path = ledger.get_next_writer_data_file_path();
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("writer-size fixture data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    for record_id in [1_u64, 2] {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, SizedRecord::new(64))
            .await
            .expect("writer-size fixture record should write");
        assert_eq!(flush_result, None);
        assert_eq!(bytes_written, 112);
    }
    writer
        .flush()
        .await
        .expect("writer-size fixture writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("writer-size fixture writer sync should succeed");
    drop(writer);

    // SAFETY: This fixture sets the durable writer checkpoint to cover only record 1.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(2);
    }
    ledger
        .flush()
        .expect("writer-size fixture ledger flush should succeed");
    assert_eq!(ledger.state().get_last_reader_record_id(), 0);
    assert_eq!(ledger.state().get_next_writer_record_id(), 2);
    drop(ledger);

    corrupt_record_checksum(&writer_path, 112, 224).await;
    assert_eq!(
        tokio::fs::metadata(&writer_path)
            .await
            .expect("writer-size fixture metadata should load")
            .len(),
        224
    );
    (writer_path, next_writer_path)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reader_truncation_refreshes_writer_size_counters() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, next_writer_path) =
                prepare_writer_size_after_reader_truncation_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 224),
            )
            .await
            .expect("writer-size recovery must not hang")
            .expect("writer-size recovery should preserve record 1");
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_total_buffer_size(), 112);
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer-size recovered metadata should load")
                    .len(),
                112,
                "reader boundary scan should truncate the corrupt post-checkpoint record"
            );

            writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("first recovered write should succeed");
            writer
                .flush()
                .await
                .expect("first recovered flush should succeed");
            assert_eq!(
                ledger.get_current_writer_file_id(),
                0,
                "the first write fits in the truncated current data file and must not roll over"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("writer-size metadata after first write should load")
                    .len(),
                224
            );
            assert!(
                !tokio::fs::try_exists(&next_writer_path)
                    .await
                    .expect("checking next writer file should not fail"),
                "unnecessary rollover must not create the next data file"
            );
            assert_eq!(ledger.get_total_buffer_size(), 224);

            writer
                .write_record(SizedRecord::new(64))
                .await
                .expect("second recovered write should succeed");
            writer
                .flush()
                .await
                .expect("second recovered flush should succeed");
            assert_eq!(
                ledger.get_current_writer_file_id(),
                1,
                "a write that genuinely exceeds the data-file limit must still roll over"
            );
            assert_eq!(
                tokio::fs::metadata(&writer_path)
                    .await
                    .expect("full writer file metadata should load")
                    .len(),
                224
            );
            assert_eq!(
                tokio::fs::metadata(&next_writer_path)
                    .await
                    .expect("next writer file metadata should load")
                    .len(),
                112
            );
            assert_eq!(ledger.get_total_buffer_size(), 336);

            writer.close();
            let mut records = Vec::new();
            loop {
                match timeout(Duration::from_secs(5), reader.next())
                    .await
                    .expect("writer-size read must not hang")
                {
                    Ok(Some(record)) => records.push(record),
                    Ok(None) => break,
                    Err(error) => panic!("unexpected writer-size read error: {error}"),
                }
            }
            assert_eq!(
                records,
                vec![
                    SizedRecord::new(64),
                    SizedRecord::new(64),
                    SizedRecord::new(64)
                ]
            );
            for record in records {
                acknowledge(record).await;
            }
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("writer-size finalization must not hang")
                .expect("writer-size finalization should succeed");
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.state().get_next_writer_record_id(), 4);
        }
    })
    .await;
}

async fn prepare_corrupt_only_predecessor_reader_file_fixture(
    data_dir: PathBuf,
    writer_records: &[(u64, u32)],
    reader_last_record_id: u64,
) -> (PathBuf, Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("corrupt-predecessor fixture ledger should load"),
    );

    let predecessor_bytes = write_sized_records_direct(&ledger, 0, &[(1, 8), (2, 9)]).await;
    ledger.state().increment_writer_file_id();
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    let writer_bytes = write_sized_records_direct(&ledger, 1, writer_records).await;
    let writer_next_record_id = writer_records
        .last()
        .map(|&(record_id, _)| record_id + 1)
        .expect("writer records should not be empty");

    // SAFETY: This fixture constructs contiguous record IDs and a durable reader checkpoint
    // while the reader file checkpoint stays on the corrupt-only predecessor file.
    unsafe {
        ledger
            .state()
            .unsafe_set_writer_next_record_id(writer_next_record_id);
    }
    ledger
        .state()
        .increment_last_reader_record_id(reader_last_record_id);
    ledger
        .flush()
        .expect("corrupt-predecessor fixture ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), 0);
    assert_eq!(ledger.get_current_writer_file_id(), 1);
    assert_eq!(
        ledger.state().get_last_reader_record_id(),
        reader_last_record_id
    );
    assert_eq!(
        ledger.state().get_next_writer_record_id(),
        writer_next_record_id
    );

    let predecessor_path = ledger.get_data_file_path(0);
    drop(ledger);

    let first_end = usize::try_from(predecessor_bytes[0])
        .expect("first corrupt record size should fit into usize");
    let second_end = usize::try_from(predecessor_bytes[0] + predecessor_bytes[1])
        .expect("second corrupt record end should fit into usize");
    corrupt_record_checksum(&predecessor_path, 0, first_end).await;
    corrupt_record_checksum(&predecessor_path, first_end, second_end).await;

    (predecessor_path, predecessor_bytes, writer_bytes)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn corrupt_only_reader_predecessor_file_requires_record_boundary_evidence() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (predecessor_path, _predecessor_bytes, writer_bytes) =
                prepare_corrupt_only_predecessor_reader_file_fixture(
                    data_dir.clone(),
                    &[(3, 10), (4, 11), (5, 12)],
                    4,
                )
                .await;

            let (writer, reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
            )
            .await
            .expect("corrupt-predecessor recovery must not hang")
            .expect("corrupt-only acknowledged predecessor should be skipped safely");

            assert_eq!(
                ledger.get_current_reader_file_id(),
                1,
                "recovery must not retain the corrupt-only acknowledged predecessor file"
            );
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                4,
                "recovery must preserve the durable reader checkpoint"
            );
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(
                ledger.get_total_buffer_size(),
                writer_bytes[2],
                "only unread record 5 should be counted after skipping acknowledged records 1-4"
            );
            assert_eq!(
                usage.snapshot().dropped_event_byte_size,
                0,
                "acknowledged corrupt predecessor bytes must not be re-accounted as dropped"
            );
            assert!(
                tokio::fs::try_exists(&predecessor_path)
                    .await
                    .expect("checking predecessor path should not fail"),
                "recovery must not delete the predecessor file synchronously"
            );

            // A crash before any recovered record is delivered must derive the same boundary
            // again without mutating the corrupt predecessor or re-counting acknowledged bytes.
            drop(reader);
            drop(writer);
            drop(ledger);
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
            )
            .await
            .expect("second corrupt-predecessor recovery must not hang")
            .expect("corrupt-only acknowledged predecessor should remain skippable");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[2]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let fifth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("first recovered read must not hang")
                .expect("first recovered read should not fail")
                .expect("record 5 should be delivered");
            assert_eq!(
                fifth,
                SizedRecord::new(12),
                "durably acknowledged records 3 and 4 must not be redelivered"
            );
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                4,
                "reading record 5 must not acknowledge it before finalization"
            );

            acknowledge(fifth).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("recovered EOF must not hang")
                .expect("recovered EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("corrupt-predecessor finalization must not hang")
                .expect("corrupt-predecessor finalization should succeed");

            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            drop(reader);
            drop(writer);
            drop(ledger);
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("post-finalization reopen must not hang")
            .expect("fully acknowledged buffer should reopen");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);
            writer.close();
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("post-finalization EOF must not hang")
                .expect("post-finalization EOF should not fail");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("post-finalization finish must not hang")
                .expect("post-finalization finish should succeed");
        }
    })
    .await;
}

#[derive(Clone, Copy)]
struct CorruptPredecessorCheckpointCase {
    checkpoint: u64,
    expect_error: bool,
    expected_reader_file_id: u16,
    expected_unread_bytes: u64,
    expected_records: &'static [u32],
    expected_corrupt_reads: usize,
    expected_dropped_bytes: u64,
}

const CORRUPT_PREDECESSOR_CHECKPOINT_CASES: &[CorruptPredecessorCheckpointCase] = &[
    CorruptPredecessorCheckpointCase {
        checkpoint: 0,
        expect_error: false,
        expected_reader_file_id: 0,
        expected_unread_bytes: 280,
        expected_records: &[10, 11, 12],
        expected_corrupt_reads: 2,
        expected_dropped_bytes: 112,
    },
    CorruptPredecessorCheckpointCase {
        checkpoint: 1,
        expect_error: true,
        expected_reader_file_id: 0,
        expected_unread_bytes: 0,
        expected_records: &[],
        expected_corrupt_reads: 0,
        expected_dropped_bytes: 0,
    },
    CorruptPredecessorCheckpointCase {
        checkpoint: 2,
        expect_error: false,
        expected_reader_file_id: 1,
        expected_unread_bytes: 168,
        expected_records: &[10, 11, 12],
        expected_corrupt_reads: 0,
        expected_dropped_bytes: 0,
    },
    CorruptPredecessorCheckpointCase {
        checkpoint: 3,
        expect_error: false,
        expected_reader_file_id: 1,
        expected_unread_bytes: 112,
        expected_records: &[11, 12],
        expected_corrupt_reads: 0,
        expected_dropped_bytes: 0,
    },
    CorruptPredecessorCheckpointCase {
        checkpoint: 4,
        expect_error: false,
        expected_reader_file_id: 1,
        expected_unread_bytes: 56,
        expected_records: &[12],
        expected_corrupt_reads: 0,
        expected_dropped_bytes: 0,
    },
    CorruptPredecessorCheckpointCase {
        checkpoint: 5,
        expect_error: false,
        expected_reader_file_id: 1,
        expected_unread_bytes: 0,
        expected_records: &[],
        expected_corrupt_reads: 0,
        expected_dropped_bytes: 0,
    },
];

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn corrupt_only_predecessor_checkpoint_boundary_matrix() {
    let _a = install_tracing_helpers();

    for &case in CORRUPT_PREDECESSOR_CHECKPOINT_CASES {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let (predecessor_path, _predecessor_bytes, _writer_bytes) =
                    prepare_corrupt_only_predecessor_reader_file_fixture(
                        data_dir.clone(),
                        &[(3, 10), (4, 11), (5, 12)],
                        case.checkpoint,
                    )
                    .await;
                let writer_path = predecessor_path.with_file_name("buffer-data-1.dat");
                let ledger_path = data_dir.join("buffer.db");
                let predecessor_before = tokio::fs::read(&predecessor_path)
                    .await
                    .expect("predecessor bytes should read");
                let writer_before = tokio::fs::read(&writer_path)
                    .await
                    .expect("writer bytes should read");
                let ledger_before = tokio::fs::read(&ledger_path)
                    .await
                    .expect("ledger bytes should read");

                let result = timeout(
                    Duration::from_secs(5),
                    try_create_sized_buffer_with_usage(data_dir, 4096),
                )
                .await
                .expect("corrupt-predecessor matrix startup must not hang");

                if case.expect_error {
                    let Err(error) = result else {
                        panic!(
                            "checkpoint {} should fail closed instead of guessing a corrupt-only boundary",
                            case.checkpoint
                        );
                    };
                    let message = error.to_string();
                    assert!(
                        message
                            .contains("corrupt-only predecessor data file has no decoded record boundary"),
                        "{message}"
                    );
                    assert!(message.contains("begins with record 3"), "{message}");
                    assert!(message.contains("refusing to guess"), "{message}");
                    assert_eq!(
                        tokio::fs::read(&predecessor_path)
                            .await
                            .expect("predecessor reread should succeed"),
                        predecessor_before,
                        "failed recovery must not mutate the corrupt predecessor"
                    );
                    assert_eq!(
                        tokio::fs::read(&writer_path)
                            .await
                            .expect("writer reread should succeed"),
                        writer_before,
                        "failed recovery must not mutate the writer file"
                    );
                    assert_eq!(
                        tokio::fs::read(&ledger_path)
                            .await
                            .expect("ledger reread should succeed"),
                        ledger_before,
                        "failed recovery must not mutate the ledger"
                    );
                    return;
                }

                let (mut writer, mut reader, ledger, usage) = result.unwrap_or_else(|error| {
                    panic!(
                        "checkpoint {} should recover safely, got: {error}",
                        case.checkpoint
                    )
                });
                assert_eq!(
                    ledger.get_current_reader_file_id(),
                    case.expected_reader_file_id,
                    "checkpoint {} reader file mismatch",
                    case.checkpoint
                );
                assert_eq!(ledger.get_current_writer_file_id(), 1);
                assert_eq!(
                    ledger.state().get_last_reader_record_id(),
                    case.checkpoint
                );
                assert_eq!(ledger.state().get_next_writer_record_id(), 6);
                assert_eq!(
                    ledger.get_total_buffer_size(),
                    case.expected_unread_bytes,
                    "checkpoint {} unread byte count mismatch",
                    case.checkpoint
                );
                assert_eq!(
                    usage.snapshot().dropped_event_byte_size,
                    0,
                    "startup must not account predecessor bytes as dropped"
                );

                writer.close();
                let mut records = Vec::new();
                let mut corrupt_reads = 0usize;
                loop {
                    match timeout(Duration::from_secs(5), reader.next())
                        .await
                        .expect("matrix read must not hang")
                    {
                        Ok(Some(record)) => records.push(record),
                        Ok(None) => break,
                        Err(crate::variants::disk_v2::ReaderError::Checksum { .. }) => {
                            corrupt_reads += 1;
                        }
                        Err(error) => {
                            panic!(
                                "unexpected read error for checkpoint {}: {error}",
                                case.checkpoint
                            );
                        }
                    }
                }

                assert_eq!(
                    corrupt_reads, case.expected_corrupt_reads,
                    "checkpoint {} corrupt frame read count mismatch",
                    case.checkpoint
                );
                assert_eq!(records.len(), case.expected_records.len());
                for (record, &payload_size) in records.iter().zip(case.expected_records) {
                    assert_eq!(record, &SizedRecord::new(payload_size));
                }
                assert_eq!(
                    usage.snapshot().dropped_event_byte_size,
                    case.expected_dropped_bytes,
                    "checkpoint {} dropped-byte accounting mismatch",
                    case.checkpoint
                );
                for record in records {
                    acknowledge(record).await;
                }
                timeout(Duration::from_secs(5), reader.finish())
                    .await
                    .expect("matrix finalization must not hang")
                    .expect("matrix finalization should succeed");
                assert_eq!(ledger.get_total_buffer_size(), 0);
                assert_eq!(ledger.state().get_last_reader_record_id(), 5);
                assert_eq!(ledger.state().get_next_writer_record_id(), 6);
                assert_eq!(
                    usage.snapshot().dropped_event_byte_size,
                    case.expected_dropped_bytes
                );
            }
        })
        .await;
    }
}

async fn prepare_corrupt_only_predecessor_beyond_checkpoint_fixture(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf, Vec<u8>, Vec<u8>, Vec<u8>) {
    let config = conditional_buffer_config(data_dir.clone(), 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("ambiguous-predecessor fixture ledger should load"),
    );
    let predecessor_bytes =
        write_sized_records_direct(&ledger, 0, &[(1, 8), (2, 9), (3, 10), (4, 11)]).await;
    ledger.state().increment_writer_file_id();
    write_sized_records_direct(&ledger, 1, &[(5, 12), (6, 13)]).await;

    // SAFETY: This fixture deliberately leaves unread record 4 in the corrupt-only predecessor
    // while the writer's first known record is 5, beyond checkpoint 3.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(7);
    }
    ledger.state().increment_last_reader_record_id(3);
    ledger
        .flush()
        .expect("ambiguous-predecessor ledger flush should succeed");
    let predecessor_path = ledger.get_data_file_path(0);
    let writer_path = ledger.get_data_file_path(1);
    drop(ledger);

    let mut offset = 0u64;
    for record_bytes in predecessor_bytes {
        let end = offset + record_bytes;
        corrupt_record_checksum(
            &predecessor_path,
            usize::try_from(offset).expect("corrupt start should fit into usize"),
            usize::try_from(end).expect("corrupt end should fit into usize"),
        )
        .await;
        offset = end;
    }
    let predecessor_before = tokio::fs::read(&predecessor_path)
        .await
        .expect("predecessor bytes should read");
    let writer_before = tokio::fs::read(&writer_path)
        .await
        .expect("writer bytes should read");
    let ledger_before = tokio::fs::read(data_dir.join("buffer.db"))
        .await
        .expect("ledger bytes should read");
    (
        predecessor_path,
        writer_path,
        predecessor_before,
        writer_before,
        ledger_before,
    )
}

#[tokio::test]
async fn corrupt_only_predecessor_beyond_checkpoint_fails_closed_without_mutation() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (predecessor_path, writer_path, predecessor_before, writer_before, ledger_before) =
                prepare_corrupt_only_predecessor_beyond_checkpoint_fixture(data_dir.clone()).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("ambiguous corrupt predecessor recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, _ledger)) => {
                    panic!("ambiguous corrupt-only predecessor must fail closed")
                }
            };
            let message = error.to_string();
            assert!(
                message
                    .contains("corrupt-only predecessor data file has no decoded record boundary"),
                "{message}"
            );
            assert!(message.contains("begins with record 5"), "{message}");
            assert!(message.contains("refusing to guess"), "{message}");
            assert_eq!(
                tokio::fs::read(&predecessor_path)
                    .await
                    .expect("predecessor reread should succeed"),
                predecessor_before,
                "failed recovery must leave the predecessor byte-for-byte unchanged"
            );
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("writer reread should succeed"),
                writer_before,
                "failed recovery must leave the writer file byte-for-byte unchanged"
            );
            assert_eq!(
                tokio::fs::read(data_dir.join("buffer.db"))
                    .await
                    .expect("ledger reread should succeed"),
                ledger_before,
                "failed recovery must leave the ledger byte-for-byte unchanged"
            );
        }
    })
    .await;
}

async fn prepare_mixed_predecessor_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u64>, Vec<u64>, Vec<u8>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("mixed-predecessor fixture ledger should load"),
    );
    let predecessor_bytes =
        write_sized_records_direct(&ledger, 0, &[(1, 8), (2, 9), (3, 10), (4, 11)]).await;
    ledger.state().increment_writer_file_id();
    let writer_bytes = write_sized_records_direct(&ledger, 1, &[(5, 12)]).await;

    // SAFETY: This fixture writes contiguous records 1..=5, acknowledges 1..=4, and keeps the
    // durable reader file checkpoint on file 0 while file 1 is the writer's current file.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(6);
    }
    ledger.state().increment_last_reader_record_id(4);
    ledger
        .flush()
        .expect("mixed-predecessor ledger flush should succeed");
    let predecessor_path = ledger.get_data_file_path(0);
    drop(ledger);

    let corrupt_start = predecessor_bytes[0] + predecessor_bytes[1];
    let third_end = corrupt_start + predecessor_bytes[2];
    let fourth_end = third_end + predecessor_bytes[3];
    corrupt_record_checksum(
        &predecessor_path,
        usize::try_from(corrupt_start).expect("third record start should fit into usize"),
        usize::try_from(third_end).expect("third record end should fit into usize"),
    )
    .await;
    corrupt_record_checksum(
        &predecessor_path,
        usize::try_from(third_end).expect("fourth record start should fit into usize"),
        usize::try_from(fourth_end).expect("fourth record end should fit into usize"),
    )
    .await;
    let predecessor_file_before = tokio::fs::read(&predecessor_path)
        .await
        .expect("mixed predecessor bytes should read");
    (
        predecessor_path,
        predecessor_bytes,
        writer_bytes,
        predecessor_file_before,
    )
}

#[tokio::test]
async fn mixed_valid_and_corrupt_acknowledged_predecessor_is_skipped() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (predecessor_path, _predecessor_bytes, writer_bytes, predecessor_before) =
                prepare_mixed_predecessor_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("mixed-predecessor recovery must not hang")
            .expect("fully acknowledged mixed predecessor should be skipped");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[0]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let fifth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("mixed-predecessor read must not hang")
                .expect("mixed-predecessor read should succeed")
                .expect("record 5 should be delivered");
            assert_eq!(fifth, SizedRecord::new(12));
            acknowledge(fifth).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("mixed-predecessor EOF must not hang")
                .expect("mixed-predecessor EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("mixed-predecessor finalization must not hang")
                .expect("mixed-predecessor finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);
            assert_eq!(
                tokio::fs::read(&predecessor_path)
                    .await
                    .expect("mixed predecessor reread should succeed"),
                predecessor_before,
                "skipping an acknowledged predecessor must not mutate its bytes"
            );
        }
    })
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn corrupt_only_predecessor_partial_ack_restart_skips_acknowledged_prefix() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (_predecessor_path, _predecessor_bytes, writer_bytes) =
                prepare_corrupt_only_predecessor_reader_file_fixture(
                    data_dir.clone(),
                    &[(3, 10), (4, 11), (5, 12), (6, 13)],
                    4,
                )
                .await;

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir.clone(), 4096),
            )
            .await
            .expect("partial-ack recovery must not hang")
            .expect("corrupt-only acknowledged predecessor should be skipped");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[2] + writer_bytes[3]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let fifth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("partial-ack first read must not hang")
                .expect("partial-ack first read should succeed")
                .expect("record 5 should be delivered");
            assert_eq!(fifth, SizedRecord::new(12));
            acknowledge(fifth).await;

            let sixth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("partial-ack second read must not hang")
                .expect("partial-ack second read should succeed")
                .expect("record 6 should be delivered");
            assert_eq!(sixth, SizedRecord::new(13));
            assert_eq!(
                ledger.state().get_last_reader_record_id(),
                5,
                "acknowledging record 5 should advance the durable checkpoint before reading record 6"
            );
            drop(sixth);
            ledger
                .flush()
                .expect("partial-ack ledger flush should succeed");

            drop(reader);
            drop(writer);
            drop(ledger);
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("partial-ack restart must not hang")
            .expect("partial-ack checkpoint should recover");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.state().get_next_writer_record_id(), 7);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[3]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let sixth_again = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("partial-ack restart read must not hang")
                .expect("partial-ack restart read should succeed")
                .expect("only unacknowledged record 6 should remain");
            assert_eq!(sixth_again, SizedRecord::new(13));
            acknowledge(sixth_again).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("partial-ack restart EOF must not hang")
                .expect("partial-ack restart EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("partial-ack restart finalization must not hang")
                .expect("partial-ack restart finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

async fn prepare_wrapped_corrupt_only_predecessor_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("wrapped corrupt-predecessor fixture ledger should load"),
    );
    for _ in 0..(MAX_FILE_ID - 1) {
        ledger.increment_acked_reader_file_id();
    }
    assert_eq!(ledger.get_current_reader_file_id(), MAX_FILE_ID - 1);
    assert_eq!(ledger.get_current_writer_file_id(), 0);

    let predecessor_file_id = MAX_FILE_ID - 1;
    let predecessor_path = ledger.get_data_file_path(predecessor_file_id);
    let predecessor_bytes =
        write_sized_records_direct(&ledger, predecessor_file_id, &[(1, 8), (2, 9)]).await;
    let writer_bytes = write_sized_records_direct(&ledger, 0, &[(3, 10), (4, 11), (5, 12)]).await;

    // SAFETY: This fixture models the same stale reader file checkpoint as the primary scenario
    // with file IDs wrapped across MAX_FILE_ID.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(6);
    }
    ledger.state().increment_last_reader_record_id(4);
    ledger
        .flush()
        .expect("wrapped corrupt-predecessor ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), predecessor_file_id);
    assert_eq!(ledger.get_current_writer_file_id(), 0);
    drop(ledger);

    let first_end = usize::try_from(predecessor_bytes[0])
        .expect("first wrapped corrupt record size should fit into usize");
    let second_end = usize::try_from(predecessor_bytes[0] + predecessor_bytes[1])
        .expect("second wrapped corrupt record end should fit into usize");
    corrupt_record_checksum(&predecessor_path, 0, first_end).await;
    corrupt_record_checksum(&predecessor_path, first_end, second_end).await;
    (predecessor_path, predecessor_bytes, writer_bytes)
}

#[tokio::test]
async fn wrapped_corrupt_only_predecessor_file_requires_record_boundary_evidence() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (_predecessor_path, _predecessor_bytes, writer_bytes) =
                prepare_wrapped_corrupt_only_predecessor_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("wrapped corrupt-predecessor recovery must not hang")
            .expect("wrapped corrupt-only acknowledged predecessor should be skipped");
            assert_eq!(ledger.get_current_reader_file_id(), 0);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.state().get_next_writer_record_id(), 6);
            assert_eq!(ledger.get_total_buffer_size(), writer_bytes[2]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let fifth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped corrupt-predecessor read must not hang")
                .expect("wrapped corrupt-predecessor read should succeed")
                .expect("record 5 should be delivered");
            assert_eq!(fifth, SizedRecord::new(12));
            acknowledge(fifth).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped corrupt-predecessor EOF must not hang")
                .expect("wrapped corrupt-predecessor EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("wrapped corrupt-predecessor finalization must not hang")
                .expect("wrapped corrupt-predecessor finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 5);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);
        }
    })
    .await;
}

async fn prepare_wrapped_next_writer_reader_file_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("wrapped-next-writer fixture ledger should load"),
    );
    ledger.increment_acked_reader_file_id();
    assert_eq!(ledger.get_current_reader_file_id(), 1);
    assert_eq!(ledger.get_current_writer_file_id(), 0);

    let reader_path = ledger.get_data_file_path(1);
    let reader_bytes = write_sized_records_direct(&ledger, 1, &[(1, 8), (2, 9), (3, 10)]).await;
    for data_file_id in 2..MAX_FILE_ID {
        let data_file_path = ledger.get_data_file_path(data_file_id);
        let data_file = ledger
            .filesystem()
            .open_file_writable_atomic(&data_file_path)
            .await
            .expect("empty wrapped-window data file should be created");
        data_file
            .sync_all()
            .await
            .expect("empty wrapped-window data file sync should succeed");
    }
    let writer_bytes = write_sized_records_direct(&ledger, 0, &[(4, 11)]).await;

    // SAFETY: This fixture wraps file IDs so the reader file (1) equals the writer's next file
    // ID (1), while acknowledged records 1-2 and unread record 3 remain in file 1.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(5);
    }
    ledger.state().increment_last_reader_record_id(2);
    ledger
        .flush()
        .expect("wrapped-next-writer ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), 1);
    assert_eq!(ledger.get_current_writer_file_id(), 0);
    drop(ledger);

    let first_end =
        usize::try_from(reader_bytes[0]).expect("first wrapped record size should fit into usize");
    corrupt_record_checksum(&reader_path, 0, first_end).await;
    (reader_path, reader_bytes, writer_bytes)
}

#[tokio::test]
async fn wrapped_reader_file_equal_to_next_writer_does_not_break_startup_replay() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (_reader_path, _reader_bytes, writer_bytes) =
                prepare_wrapped_next_writer_reader_file_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("wrapped-next-writer recovery must not hang")
            .expect("wrapped corrupt acknowledged prefix should replay cleanly");
            assert_eq!(ledger.get_current_reader_file_id(), 1);
            assert_eq!(ledger.get_current_writer_file_id(), 0);
            assert_eq!(ledger.state().get_last_reader_record_id(), 2);
            assert_eq!(ledger.state().get_next_writer_record_id(), 5);
            assert_eq!(
                ledger.get_total_buffer_size(),
                56 + writer_bytes[0],
                "unread record 3 in the reader file and record 4 in the writer file should be counted"
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let third = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped-next-writer first read must not hang")
                .expect("wrapped-next-writer first read should succeed")
                .expect("record 3 should be delivered");
            assert_eq!(
                third,
                SizedRecord::new(10),
                "acknowledged record 2 must not be replayed or redelivered"
            );
            let fourth = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped-next-writer second read must not hang")
                .expect("wrapped-next-writer second read should succeed")
                .expect("record 4 should be delivered");
            assert_eq!(fourth, SizedRecord::new(11));
            acknowledge(third).await;
            acknowledge(fourth).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped-next-writer EOF must not hang")
                .expect("wrapped-next-writer EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("wrapped-next-writer finalization must not hang")
                .expect("wrapped-next-writer finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 4);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);
        }
    })
    .await;
}

async fn prepare_exact_checkpoint_boundary_then_corrupt_file_fixture(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf, PathBuf, Vec<u64>, Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("exact-boundary fixture ledger should load"),
    );

    let file0_bytes = write_sized_records_direct(&ledger, 0, &[(1, 8)]).await;
    ledger.state().increment_writer_file_id();
    let file1_bytes = write_sized_records_direct(&ledger, 1, &[(2, 9)]).await;
    ledger.state().increment_writer_file_id();
    let file2_bytes = write_sized_records_direct(&ledger, 2, &[(3, 10)]).await;
    assert_eq!(ledger.get_current_writer_file_id(), 2);

    // SAFETY: This fixture builds contiguous records 1..=3 across files 0..=2; file 0 ends
    // exactly at durable reader checkpoint 1 while files 1 and 2 are unread.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(4);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("exact-boundary fixture ledger flush should succeed");
    assert_eq!(ledger.get_current_reader_file_id(), 0);
    assert_eq!(ledger.get_current_writer_file_id(), 2);
    assert_eq!(ledger.state().get_last_reader_record_id(), 1);
    assert_eq!(ledger.state().get_next_writer_record_id(), 4);

    let file0_path = ledger.get_data_file_path(0);
    let file1_path = ledger.get_data_file_path(1);
    let file2_path = ledger.get_data_file_path(2);
    drop(ledger);

    let corrupt_end =
        usize::try_from(file1_bytes[0]).expect("corrupt frame size should fit into usize");
    corrupt_record_checksum(&file1_path, 0, corrupt_end).await;
    (
        file0_path,
        file1_path,
        file2_path,
        file0_bytes,
        file1_bytes,
        file2_bytes,
    )
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn exact_checkpoint_boundary_is_retained_for_following_corrupt_file() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (_file0_path, _file1_path, _file2_path, _file0_bytes, file1_bytes, file2_bytes) =
                prepare_exact_checkpoint_boundary_then_corrupt_file_fixture(data_dir.clone()).await;

            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("exact-boundary recovery must not hang")
            .expect("exact checkpoint-ending boundary should make following corrupt file unread");

            assert_eq!(ledger.get_current_writer_file_id(), 2);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);
            assert_eq!(ledger.state().get_next_writer_record_id(), 4);
            assert_eq!(
                ledger.get_total_buffer_size(),
                file1_bytes[0] + file2_bytes[0],
                "following corrupt file and valid unread record must both be counted"
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let corrupt = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("corrupt unread read must not hang")
                .expect_err("corrupt record 2 should surface through normal read accounting");
            assert!(matches!(
                corrupt,
                crate::variants::disk_v2::ReaderError::Checksum { .. }
            ));
            assert_eq!(
                ledger.get_total_buffer_size(),
                file2_bytes[0],
                "dropping the corrupt frame must remove only its own bytes"
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, file1_bytes[0]);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);

            let third = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("valid record read must not hang")
                .expect("valid record read should succeed")
                .expect("record 3 should be delivered");
            assert_eq!(third, SizedRecord::new(10));
            acknowledge(third).await;

            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("exact-boundary EOF must not hang")
                .expect("exact-boundary EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("exact-boundary finalization must not hang")
                .expect("exact-boundary finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, file1_bytes[0]);
        }
    })
    .await;
}

async fn prepare_wrapped_exact_boundary_then_corrupt_file_fixture(
    data_dir: PathBuf,
) -> (Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("wrapped exact-boundary fixture ledger should load"),
    );
    for _ in 0..(MAX_FILE_ID - 1) {
        ledger.increment_acked_reader_file_id();
    }
    ledger.state().increment_writer_file_id();
    assert_eq!(ledger.get_current_reader_file_id(), MAX_FILE_ID - 1);
    assert_eq!(ledger.get_current_writer_file_id(), 1);

    write_sized_records_direct(&ledger, 5, &[(1, 8)]).await;
    let file0_path = ledger.get_data_file_path(0);
    let file0_bytes = write_sized_records_direct(&ledger, 0, &[(2, 9)]).await;
    let file1_bytes = write_sized_records_direct(&ledger, 1, &[(3, 10)]).await;

    // SAFETY: Contiguous records 1..=3 cross the wrapped window file5 -> file0 -> file1;
    // checkpoint 1 ends exactly at file 5.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(4);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("wrapped exact-boundary ledger flush should succeed");
    drop(ledger);

    let corrupt_end =
        usize::try_from(file0_bytes[0]).expect("wrapped corrupt frame size should fit into usize");
    corrupt_record_checksum(&file0_path, 0, corrupt_end).await;
    (file0_bytes, file1_bytes)
}

#[tokio::test]
async fn wrapped_exact_checkpoint_boundary_is_retained_for_following_corrupt_file() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (file0_bytes, file1_bytes) =
                prepare_wrapped_exact_boundary_then_corrupt_file_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("wrapped exact-boundary recovery must not hang")
            .expect("wrapped exact checkpoint boundary should recover following corrupt file");
            assert_eq!(ledger.get_current_writer_file_id(), 1);
            assert_eq!(ledger.state().get_last_reader_record_id(), 1);
            assert_eq!(ledger.state().get_next_writer_record_id(), 4);
            assert_eq!(
                ledger.get_total_buffer_size(),
                file0_bytes[0] + file1_bytes[0]
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let corrupt = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped corrupt read must not hang")
                .expect_err("corrupt record 2 should surface");
            assert!(matches!(
                corrupt,
                crate::variants::disk_v2::ReaderError::Checksum { .. }
            ));
            assert_eq!(ledger.get_total_buffer_size(), file1_bytes[0]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, file0_bytes[0]);
            let third = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped valid read must not hang")
                .expect("wrapped valid read should succeed")
                .expect("record 3 should be delivered");
            assert_eq!(third, SizedRecord::new(10));
            acknowledge(third).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("wrapped EOF must not hang")
                .expect("wrapped EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("wrapped finalization must not hang")
                .expect("wrapped finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.get_total_buffer_size(), 0);
            assert_eq!(usage.snapshot().dropped_event_byte_size, file0_bytes[0]);
        }
    })
    .await;
}

async fn prepare_torn_trimmed_exact_boundary_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<u64>, Vec<u64>, Vec<u64>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("torn exact-boundary fixture ledger should load"),
    );
    let file0_bytes = write_sized_records_direct(&ledger, 0, &[(1, 8)]).await;
    let file0_path = ledger.get_data_file_path(0);
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&file0_path)
            .await
            .expect("torn fixture file should open");
        file.write_all(&[0x01, 0x02, 0x03])
            .await
            .expect("torn fixture tail should write");
        file.sync_all()
            .await
            .expect("torn fixture tail sync should succeed");
    }
    ledger.state().increment_writer_file_id();
    let file1_path = ledger.get_data_file_path(1);
    let file1_bytes = write_sized_records_direct(&ledger, 1, &[(2, 9)]).await;
    ledger.state().increment_writer_file_id();
    let file2_bytes = write_sized_records_direct(&ledger, 2, &[(3, 10)]).await;
    // SAFETY: The fixture writes contiguous records 1..=3 across files 0..=2, so the next writer
    // record ID is 4 and the durable reader checkpoint 1 ends exactly at file 0.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(4);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("torn exact-boundary ledger flush should succeed");
    drop(ledger);
    let corrupt_end = usize::try_from(file1_bytes[0])
        .expect("torn fixture corrupt frame size should fit into usize");
    corrupt_record_checksum(&file1_path, 0, corrupt_end).await;
    (file0_path, file0_bytes, file1_bytes, file2_bytes)
}

#[tokio::test]
async fn torn_trimmed_exact_checkpoint_boundary_is_retained_for_following_corrupt_file() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (file0_path, file0_bytes, file1_bytes, file2_bytes) =
                prepare_torn_trimmed_exact_boundary_fixture(data_dir.clone()).await;
            let (mut writer, mut reader, ledger, usage) = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer_with_usage(data_dir, 4096),
            )
            .await
            .expect("torn exact-boundary recovery must not hang")
            .expect("torn-trimmed exact checkpoint boundary should recover following corrupt file");
            assert_eq!(
                tokio::fs::metadata(&file0_path)
                    .await
                    .expect("trimmed file metadata should load")
                    .len(),
                file0_bytes[0],
                "torn tail must be trimmed to the exact boundary record"
            );
            assert_eq!(
                ledger.get_total_buffer_size(),
                file1_bytes[0] + file2_bytes[0]
            );
            assert_eq!(usage.snapshot().dropped_event_byte_size, 0);

            writer.close();
            let corrupt = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("torn-boundary corrupt read must not hang")
                .expect_err("corrupt record 2 should surface");
            assert!(matches!(
                corrupt,
                crate::variants::disk_v2::ReaderError::Checksum { .. }
            ));
            assert_eq!(ledger.get_total_buffer_size(), file2_bytes[0]);
            assert_eq!(usage.snapshot().dropped_event_byte_size, file1_bytes[0]);
            let third = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("torn-boundary valid read must not hang")
                .expect("torn-boundary valid read should succeed")
                .expect("record 3 should be delivered");
            assert_eq!(third, SizedRecord::new(10));
            acknowledge(third).await;
            let eof = timeout(Duration::from_secs(5), reader.next())
                .await
                .expect("torn-boundary EOF must not hang")
                .expect("torn-boundary EOF should succeed");
            assert_eq!(eof, None);
            timeout(Duration::from_secs(5), reader.finish())
                .await
                .expect("torn-boundary finalization must not hang")
                .expect("torn-boundary finalization should succeed");
            assert_eq!(ledger.state().get_last_reader_record_id(), 3);
            assert_eq!(ledger.get_total_buffer_size(), 0);
        }
    })
    .await;
}

async fn prepare_contradictory_exact_boundary_fixture(
    data_dir: PathBuf,
) -> (PathBuf, PathBuf, Vec<u8>, Vec<u8>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("contradictory fixture ledger should load"),
    );
    write_sized_records_direct(&ledger, 0, &[(1, 8)]).await;
    ledger.state().increment_writer_file_id();
    let writer_path = ledger.get_data_file_path(1);
    write_sized_records_direct(&ledger, 1, &[(1, 9)]).await;
    // SAFETY: This fixture deliberately builds a contradictory later file reusing record ID 1
    // after an exact checkpoint boundary at record 1; the persisted writer position is synthetic.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(2);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("contradictory fixture ledger flush should succeed");
    let reader_path = ledger.get_data_file_path(0);
    drop(ledger);
    let reader_bytes = tokio::fs::read(&reader_path)
        .await
        .expect("contradictory reader bytes should read");
    let writer_bytes = tokio::fs::read(&writer_path)
        .await
        .expect("contradictory writer bytes should read");
    (reader_path, writer_path, reader_bytes, writer_bytes)
}

async fn prepare_contradictory_exact_after_corrupt_only_fixture(
    data_dir: PathBuf,
) -> (PathBuf, Vec<(PathBuf, Vec<u8>)>) {
    let config = conditional_buffer_config(data_dir.clone(), 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("contradictory corrupt-prefix fixture ledger should load"),
    );
    let file0_path = ledger.get_data_file_path(0);
    write_sized_records_direct(&ledger, 0, &[(1, 8)]).await;
    ledger.state().increment_writer_file_id();
    let file1_path = ledger.get_data_file_path(1);
    let file1_bytes = write_sized_records_direct(&ledger, 1, &[(2, 9)]).await;
    ledger.state().increment_writer_file_id();
    let file2_path = ledger.get_data_file_path(2);
    let _file2_bytes = write_sized_records_direct(&ledger, 2, &[(1, 9), (2, 10)]).await;
    // SAFETY: This fixture deliberately places duplicate record ID 1 after an exact checkpoint
    // boundary and a corrupt-only intervening file; the persisted writer position is synthetic.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(3);
    }
    ledger.state().increment_last_reader_record_id(1);
    ledger
        .flush()
        .expect("contradictory corrupt-prefix fixture ledger flush should succeed");
    drop(ledger);

    let corrupt_end = usize::try_from(file1_bytes[0])
        .expect("contradictory corrupt-prefix frame size should fit into usize");
    corrupt_record_checksum(&file1_path, 0, corrupt_end).await;
    let mut snapshots = Vec::new();
    for path in [
        data_dir.join("buffer.db"),
        file0_path,
        file1_path,
        file2_path,
    ] {
        let bytes = tokio::fs::read(&path)
            .await
            .expect("contradictory corrupt-prefix snapshot should read");
        snapshots.push((path, bytes));
    }
    (data_dir, snapshots)
}

#[tokio::test]
async fn exact_checkpoint_boundary_conflicting_after_corrupt_only_fails_closed() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (data_dir, snapshots) =
                prepare_contradictory_exact_after_corrupt_only_fixture(data_dir).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir, 4096),
            )
            .await
            .expect("contradictory corrupt-prefix recovery must not hang");
            let Err(error) = result else {
                panic!("contradictory record ordering after a corrupt-only file must fail closed");
            };
            let message = error.to_string();
            assert!(
                message.contains("previously established exact checkpoint boundary"),
                "{message}"
            );
            for (path, expected) in snapshots {
                assert_eq!(
                    tokio::fs::read(&path)
                        .await
                        .expect("contradictory corrupt-prefix reread should succeed"),
                    expected,
                    "contradictory corrupt-prefix failure must not mutate {path:?}"
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn exact_checkpoint_boundary_conflicting_with_later_record_fails_closed() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (reader_path, writer_path, reader_before, writer_before) =
                prepare_contradictory_exact_boundary_fixture(data_dir.clone()).await;
            let ledger_path = data_dir.join("buffer.db");
            let ledger_before = tokio::fs::read(&ledger_path)
                .await
                .expect("contradictory ledger bytes should read");
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("contradictory recovery must not hang");
            let Err(error) = result else {
                panic!("contradictory record ordering after an exact boundary must fail closed");
            };
            let message = error.to_string();
            assert!(
                message.contains("previously established exact checkpoint boundary"),
                "{message}"
            );
            assert_eq!(
                tokio::fs::read(&reader_path)
                    .await
                    .expect("contradictory reader reread should succeed"),
                reader_before,
                "contradictory failed recovery must not mutate the reader file"
            );
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("contradictory writer reread should succeed"),
                writer_before,
                "contradictory failed recovery must not mutate the writer file"
            );
            assert_eq!(
                tokio::fs::read(&ledger_path)
                    .await
                    .expect("contradictory ledger reread should succeed"),
                ledger_before,
                "contradictory failed recovery must not mutate the ledger"
            );
        }
    })
    .await;
}

async fn prepare_ambiguous_corrupt_only_writer_fixture(data_dir: PathBuf) -> (PathBuf, Vec<u8>) {
    let config = conditional_buffer_config(data_dir, 4096);
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("ambiguous-writer fixture ledger should load"),
    );
    write_sized_records_direct(&ledger, 0, &[(1, 8)]).await;
    ledger.state().increment_writer_file_id();
    let writer_path = ledger.get_data_file_path(1);
    let writer_bytes = write_sized_records_direct(&ledger, 1, &[(2, 9)]).await;
    // SAFETY: The fixture writes contiguous records 1 and 2 across files 0 and 1; the durable
    // reader checkpoint 2 makes the corrupt-only writer file ambiguous without boundary evidence.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(3);
    }
    ledger.state().increment_last_reader_record_id(2);
    ledger
        .flush()
        .expect("ambiguous-writer fixture ledger flush should succeed");
    drop(ledger);
    let corrupt_end = usize::try_from(writer_bytes[0])
        .expect("ambiguous writer corrupt frame size should fit into usize");
    corrupt_record_checksum(&writer_path, 0, corrupt_end).await;
    let before = tokio::fs::read(&writer_path)
        .await
        .expect("ambiguous writer bytes should read");
    (writer_path, before)
}

#[tokio::test]
async fn ambiguous_corrupt_only_writer_without_boundary_evidence_fails_closed() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, writer_before) =
                prepare_ambiguous_corrupt_only_writer_fixture(data_dir.clone()).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 4096),
            )
            .await
            .expect("ambiguous writer recovery must not hang");
            let Err(error) = result else {
                panic!(
                    "unclassifiable corrupt-only writer without boundary evidence must fail closed"
                );
            };
            let message = error.to_string();
            assert!(
                message.contains("reader boundary file contains only unclassifiable records"),
                "{message}"
            );
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("ambiguous writer reread should succeed"),
                writer_before
            );
        }
    })
    .await;
}

async fn prepare_ambiguous_torn_suffix_fixture(data_dir: PathBuf) -> (PathBuf, Vec<u8>, Vec<u8>) {
    const FILE_SIZE: usize = 16 * 1024;
    const CHUNK_LEN: u64 = 2048;

    let config = DiskBufferConfigBuilder::from_path(data_dir.clone())
        .max_data_file_size(u64::try_from(FILE_SIZE).expect("file size should fit into u64"))
        .max_record_size(FILE_SIZE)
        .build()
        .expect("suffix-scan fixture config should build");
    let ledger = Arc::new(
        Ledger::load_or_create(config, BufferUsageHandle::noop())
            .await
            .expect("suffix-scan fixture ledger should load"),
    );
    let writer_path = ledger.get_current_writer_data_file_path();
    let data_file = ledger
        .filesystem()
        .open_file_writable_atomic(&writer_path)
        .await
        .expect("suffix-scan fixture data file should be created");
    let mut writer = RecordWriter::new(
        data_file,
        0,
        ledger.config().write_buffer_size,
        ledger.config().max_data_file_size,
        ledger.config().max_record_size,
    );
    for record_id in [1_u64, 2] {
        let (bytes_written, flush_result) = writer
            .write_record(record_id, SizedRecord::new(64))
            .await
            .expect("suffix-scan fixture record should write");
        assert_eq!(flush_result, None);
        assert_eq!(bytes_written, 112);
    }
    writer
        .flush()
        .await
        .expect("suffix-scan fixture writer flush should succeed");
    writer
        .sync_all()
        .await
        .expect("suffix-scan fixture writer sync should succeed");
    drop(writer);

    // SAFETY: This fixture constructs acknowledged records 1 and 2 with the writer
    // checkpoint at next-record 3 and an incomplete torn record thereafter.
    unsafe {
        ledger.state().unsafe_set_writer_next_record_id(3);
    }
    ledger.state().increment_last_reader_record_id(2);
    ledger
        .flush()
        .expect("suffix-scan fixture ledger flush should succeed");
    drop(ledger);

    let base_len = usize::try_from(
        tokio::fs::metadata(&writer_path)
            .await
            .expect("suffix-scan fixture metadata should load")
            .len(),
    )
    .expect("fixture base length should fit into usize");
    assert_eq!(base_len, 224);
    let append_len = FILE_SIZE - base_len;
    let mut tail = Vec::with_capacity(append_len);
    tail.extend_from_slice(
        &u64::try_from(append_len)
            .expect("append length should fit into u64")
            .to_be_bytes(),
    );
    let pattern = CHUNK_LEN.to_be_bytes();
    while tail.len() < append_len {
        let remaining = append_len - tail.len();
        let take = remaining.min(pattern.len());
        tail.extend_from_slice(&pattern[..take]);
    }

    let mut data_file = OpenOptions::new()
        .append(true)
        .open(&writer_path)
        .await
        .expect("suffix-scan fixture file should open for append");
    data_file
        .write_all(&tail)
        .await
        .expect("suffix-scan fixture tail should write");
    data_file
        .sync_all()
        .await
        .expect("suffix-scan fixture tail sync should succeed");

    let bytes_before = tokio::fs::read(&writer_path)
        .await
        .expect("suffix-scan fixture bytes should read");
    let ledger_before = tokio::fs::read(data_dir.join("buffer.db"))
        .await
        .expect("suffix-scan fixture ledger bytes should read");
    (writer_path, bytes_before, ledger_before)
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn suffix_scan_budget_exhaustion_fails_closed_without_truncation() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer_path, bytes_before, ledger_before) =
                prepare_ambiguous_torn_suffix_fixture(data_dir.clone()).await;
            let result = timeout(
                Duration::from_secs(5),
                try_create_sized_buffer(data_dir.clone(), 16 * 1024),
            )
            .await
            .expect("suffix-scan recovery must not hang");
            let error = match result {
                Err(error) => error,
                Ok((_writer, _reader, ledger)) => {
                    let file_len_after = tokio::fs::metadata(&writer_path)
                        .await
                        .expect("suffix-scan metadata should load")
                        .len();
                    panic!(
                        "ambiguous torn suffix was silently accepted/truncated: reader_file={} writer_file={} total_buffer_size={} last_reader={} writer_next={} bytes_before={} bytes_after={file_len_after}",
                        ledger.get_current_reader_file_id(),
                        ledger.get_current_writer_file_id(),
                        ledger.get_total_buffer_size(),
                        ledger.state().get_last_reader_record_id(),
                        ledger.state().get_next_writer_record_id(),
                        bytes_before.len(),
                    );
                }
            };
            let message = error.to_string();
            assert!(
                message.contains("suffix scan work budget exhausted"),
                "{message}"
            );
            assert!(message.contains("refusing to truncate"), "{message}");
            assert_eq!(
                tokio::fs::read(&writer_path)
                    .await
                    .expect("suffix-scan fixture bytes should reread"),
                bytes_before,
                "budget exhaustion must leave the data file byte-for-byte unchanged"
            );
            assert_eq!(
                tokio::fs::read(data_dir.join("buffer.db"))
                    .await
                    .expect("suffix-scan fixture ledger bytes should reread"),
                ledger_before,
                "budget exhaustion must leave the ledger unchanged"
            );
        }
    })
    .await;
}
