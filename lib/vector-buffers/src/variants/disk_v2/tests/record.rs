use std::io::Cursor;

use tokio::io::AsyncWriteExt as _;
use tokio_test::{assert_pending, task::spawn};

use crate::{
    test::SizedRecord,
    variants::disk_v2::{reader::RecordReader, writer::RecordWriter},
};

#[tokio::test]
async fn roundtrip_through_record_writer_and_record_reader() {
    // Create a duplex stream that's more than big enough to ship a record through.
    let (writer_io, reader_io) = tokio::io::duplex(4096);

    let mut record_writer = RecordWriter::new(writer_io, 0, 16_384, u64::MAX, 2048);
    let mut record_reader = RecordReader::new(reader_io);

    let record = SizedRecord::new(73);

    let (bytes_written, flush_result) = record_writer
        .write_record(314, record.clone())
        .await
        .expect("write should not fail");
    record_writer.flush().await.expect("flush should not fail");

    let read_token = record_reader
        .try_next_record(false)
        .await
        .expect("read should not fail");
    assert!(read_token.is_some());

    let read_token = read_token.unwrap();
    assert_eq!(bytes_written, read_token.record_bytes());
    assert_eq!(flush_result, None);
    assert_eq!(314, read_token.record_id());

    let roundtrip_record = record_reader
        .read_record(read_token)
        .expect("read should not fail");
    assert_eq!(record, roundtrip_record);
}

#[tokio::test]
async fn record_reader_always_returns_none_when_no_data() {
    let reader_io = Cursor::new(Vec::new());

    let mut record_reader = RecordReader::<_, SizedRecord>::new(reader_io);
    let read_token = record_reader
        .try_next_record(false)
        .await
        .expect("read should not fail");
    assert!(read_token.is_none());
}

#[tokio::test]
async fn cancelled_read_resumes_inside_the_same_record() {
    let mut writer = RecordWriter::new(Cursor::new(Vec::new()), 0, 16_384, u64::MAX, 2048);
    let record = SizedRecord::new(73);
    writer.write_record(314, record.clone()).await.unwrap();
    writer
        .write_record(315, SizedRecord::new(42))
        .await
        .unwrap();
    writer.flush().await.unwrap();
    let bytes = writer.get_ref().get_ref();
    let (mut input, output) = tokio::io::duplex(bytes.len());
    let mut reader = RecordReader::<_, SizedRecord>::new(output);

    // A memory read can win the overflow race after disk consumed the length and
    // part of the payload. Repeat to check that progress survives multiple polls.
    for chunk in bytes[..32].chunks(16) {
        input.write_all(chunk).await.unwrap();
        assert_pending!(spawn(reader.try_next_record(true)).poll());
    }

    input.write_all(&bytes[32..]).await.unwrap();
    drop(input);
    let token = reader.try_next_record(true).await.unwrap().unwrap();
    assert_eq!(token.record_id(), 314);
    assert_eq!(reader.read_record(token).unwrap(), record);
    let token = reader.try_next_record(true).await.unwrap().unwrap();
    assert_eq!(token.record_id(), 315);
    assert_eq!(reader.read_record(token).unwrap(), SizedRecord::new(42));
    assert!(reader.try_next_record(true).await.unwrap().is_none());
}
