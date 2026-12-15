use std::{num::NonZeroUsize, time::Duration};

use tokio::time::timeout;
use tokio_test::{assert_pending, task::spawn};
use tracing::Instrument;

use super::{
    create_buffer_v2_with_data_file_count_limit, create_buffer_v2_with_max_data_file_size,
    create_buffer_v2_with_max_record_size_and_usage, create_buffer_v2_with_two_data_files,
    read_next, read_next_some,
};
use vector_common::finalization::{AddBatchNotifier, BatchNotifier, BatchStatus};

use crate::{
    EventCount, MemoryBufferSize, WhenFull, assert_buffer_is_empty, assert_buffer_records,
    assert_buffer_size, assert_enough_bytes_written, assert_reader_writer_v2_file_positions,
    test::{MultiEventRecord, SizedRecord, acknowledge, install_tracing_helpers, with_temp_dir},
    topology::channel::{BufferSender, SenderAdapter, limited},
    variants::disk_v2::{
        TryWriteOutcome,
        common::align16,
        tests::{get_corrected_max_record_size, get_minimum_data_file_size_for_record_payload},
    },
};

#[tokio::test]
async fn writer_drops_record_that_is_over_the_limit() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with and arbitrarily low max record size, and two write sizes where
            // the first will fit but the second will not.
            let first_write_size = align16(42).try_into().unwrap();
            let first_record = SizedRecord::new(first_write_size);

            let second_write_size = align16((first_write_size + 1).try_into().unwrap())
                .try_into()
                .unwrap();
            let mut second_record = SizedRecord::new(second_write_size);
            // Attach a finalizer so we can assert the oversized record resolves as `Delivered`
            // (the source acks/checkpoints and moves on) rather than `Rejected` (which nacks
            // acking sources like Pulsar, causing a poison-record retry loop).
            let (batch, mut receiver) = BatchNotifier::new_with_receiver();
            second_record.add_batch_notifier(batch);

            let third_record = SizedRecord::new(first_write_size);

            let max_record_size = get_corrected_max_record_size(&first_record);
            let (mut writer, _reader, ledger, usage) =
                create_buffer_v2_with_max_record_size_and_usage(data_dir, max_record_size).await;

            assert_buffer_is_empty!(ledger);

            // First write should always complete because we explicitly set the maximum record size to
            // match the exact size of the first record when it is serialized.
            let first_bytes_written = writer
                .write_record(first_record)
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(first_bytes_written, SizedRecord, first_write_size);

            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(ledger, 1, first_bytes_written as u64);

            // The second write exceeds the maximum record size. Rather than erroring (which used to
            // tear down the whole buffer/topology), the writer drops just this record and reports
            // success with zero bytes written, leaving the buffer untouched.
            let dropped_bytes_written = writer
                .write_record(second_record)
                .await
                .expect("oversized record should be dropped, not error");
            assert_eq!(
                dropped_bytes_written, 0,
                "an over-limit record should write no bytes",
            );
            let snapshot = usage.snapshot();
            assert_eq!(snapshot.received_event_count, 2);
            assert_eq!(snapshot.sent_event_count, 0);
            assert_eq!(snapshot.dropped_event_count, 1);
            assert_eq!(snapshot.dropped_event_count_intentional, 0);

            // The dropped record's finalizer must resolve to `Delivered` so that acking sources
            // (e.g. Pulsar, file) ack/checkpoint rather than nacking and redelivering a record
            // that can never be written.
            tokio::task::yield_now().await;
            assert_eq!(
                receiver.try_recv(),
                Ok(BatchStatus::Delivered),
                "over-limit record should resolve as Delivered so acking sources do not redeliver it",
            );

            // The buffer is unchanged: the oversized record never entered it.
            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(ledger, 1, first_bytes_written as u64);

            // And the writer is not wedged: a subsequent in-limit write still succeeds.
            let third_bytes_written = writer
                .write_record(third_record)
                .await
                .expect("write after a dropped record should not fail");
            assert_enough_bytes_written!(third_bytes_written, SizedRecord, first_write_size);

            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(
                ledger,
                2,
                first_bytes_written as u64 + third_bytes_written as u64
            );
        }
    })
    .await;
}

#[tokio::test]
async fn sender_splits_item_over_the_record_limit() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_record_size = 1024;
            let (writer, mut reader, ledger, _usage) =
                create_buffer_v2_with_max_record_size_and_usage(data_dir, max_record_size).await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            // Each event encodes to one byte, so the item is four times the record limit.
            let event_count = 4 * max_record_size;
            sender
                .send(MultiEventRecord::new(event_count.try_into().unwrap()), None)
                .await
                .expect("send should not fail");
            sender.flush().await.expect("flush should not fail");
            assert_buffer_records!(ledger, event_count);

            let mut read_events = 0;
            while read_events < event_count {
                read_events += read_next_some(&mut reader).await.event_count();
            }
            assert_eq!(read_events, event_count);
        }
    })
    .await;
}

#[tokio::test]
async fn sender_errors_parts_left_after_a_failed_part() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let max_data_file_size = 1024;
            let (writer, _reader, _ledger) =
                create_buffer_v2_with_data_file_count_limit(data_dir, max_data_file_size, 2).await;
            // The first part the full disk stage hands to this closed overflow stage fails.
            let (overflow_tx, overflow_rx) = limited(
                MemoryBufferSize::MaxEvents(NonZeroUsize::new(100).unwrap()),
                None,
                None,
            );
            drop(overflow_rx);
            let mut sender = BufferSender::with_overflow(
                SenderAdapter::from(writer),
                BufferSender::new(SenderAdapter::from(overflow_tx), WhenFull::Block),
            );

            let (batch, mut batch_rx) = BatchNotifier::new_with_receiver();
            let mut record = MultiEventRecord::new((8 * max_data_file_size).try_into().unwrap());
            record.add_batch_notifier(batch);
            sender
                .send(record, None)
                .await
                .expect_err("send should fail on the closed overflow stage");

            tokio::task::yield_now().await;
            assert_eq!(batch_rx.try_recv(), Ok(BatchStatus::Errored));
        }
    })
    .await;
}

#[tokio::test]
async fn sender_errors_part_cancelled_while_waiting_for_space() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // The buffer takes two parts, so the third and last one waits for space.
            let max_record_size = 1024;
            let (writer, _reader, ledger) =
                create_buffer_v2_with_two_data_files(data_dir, max_record_size, 2048).await;
            let writer = SenderAdapter::from(writer);
            // Each event encodes to one byte, after the event count.
            let part_events = writer.max_item_size().unwrap() - 4;
            let mut sender = BufferSender::new(writer, WhenFull::Block);

            let (batch, mut batch_rx) = BatchNotifier::new_with_receiver();
            let mut record = MultiEventRecord::new((3 * part_events).try_into().unwrap());
            record.add_batch_notifier(batch);
            timeout(Duration::from_millis(500), sender.send(record, None))
                .await
                .expect_err("send should wait for space");

            sender.flush().await.expect("flush should not fail");
            assert_buffer_records!(ledger, 2 * part_events);
            tokio::task::yield_now().await;
            assert_eq!(batch_rx.try_recv(), Ok(BatchStatus::Errored));
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "Needs investigation"]
async fn writer_waits_when_buffer_is_full() {
    let assertion_registry = install_tracing_helpers();
    let fut = with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with and arbitrarily low max buffer size, and two write sizes that
            // will both fit just under the limit but will provide no chance for another write to
            // fit.
            //
            // The sizes are different so that we can assert that we got back the expected record at
            // each read we perform.
            let first_write_size = 92;
            let first_record = SizedRecord::new(first_write_size);

            let second_write_size = 96;
            let second_record = SizedRecord::new(second_write_size);

            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&second_record);
            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_data_file_count_limit(data_dir, max_data_file_size, 2).await;

            assert_buffer_is_empty!(ledger);

            // First write should always complete because we haven't written anything yet, so we
            // haven't exceed our total buffer size limit yet, or the size limit of the data file
            // itself.  We do need this write to be big enough to exceed the total buffer size
            // limit, though.
            let first_bytes_written = writer
                .write_record(first_record.clone())
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(first_bytes_written, SizedRecord, first_write_size);

            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(ledger, 1, first_bytes_written);

            // This write should block because will have exceeded our 100 byte total buffer size
            // limit handily with the first write we did.
            let mut second_record_write = spawn(async {
                writer
                    .write_record(second_record.clone())
                    .await
                    .expect("write should not fail")
            });

            let called_wait_for_reader = assertion_registry
                .build()
                .with_name("wait_for_reader")
                .with_parent_name("writer_waits_when_buffer_is_full")
                .was_entered()
                .finalize();
            let got_past_wait_for_reader = assertion_registry
                .build()
                .with_name("wait_for_reader")
                .with_parent_name("writer_waits_when_buffer_is_full")
                .was_closed()
                .finalize();
            assert!(!called_wait_for_reader.try_assert());
            assert!(!got_past_wait_for_reader.try_assert());

            assert_pending!(second_record_write.poll());
            called_wait_for_reader.assert();
            assert!(!got_past_wait_for_reader.try_assert());

            // Now do a read, which would theoretically make enough space available, but wait! We
            // actually have to acknowledge the read, too, to update the buffer size.  This read
            // will complete but the second write should still be blocked/not woken up:
            let first_record_read = read_next_some(&mut reader).await;
            assert_eq!(first_record_read, first_record);

            // We haven't yet acknowledged the record, so nothing has changed yet:
            assert_pending!(second_record_write.poll());
            assert!(!got_past_wait_for_reader.try_assert());
            assert_buffer_size!(ledger, 1, first_bytes_written);

            // Trigger our second read, which is necessary to actually run the acknowledgement logic
            // that consumes pending acks, potentially deletes data files, etc.  We trigger it
            // before so that we can also validate that when a read is blocking on more data,
            // acknowledging a record will wake it up so it can run the logic.
            let got_past_wait_for_waiter = assertion_registry
                .build()
                .with_name("wait_for_writer")
                .with_parent_name("writer_waits_when_buffer_is_full")
                .was_closed()
                .finalize();

            let notified_waiting_writers = assertion_registry
                .build()
                .with_name("notify_reader_waiters")
                .with_parent_name("writer_waits_when_buffer_is_full")
                .was_closed()
                .finalize();

            let mut second_record_read = spawn(read_next(&mut reader));

            assert!(!got_past_wait_for_waiter.try_assert());
            assert!(!notified_waiting_writers.try_assert());
            assert_pending!(second_record_read.poll());

            // Now acknowledge the first record we read.  This will wake up our second read, so it
            // can at least handle the pending acknowledgements logic, but it won't actually be ready,
            // because the second write hasn't completed yet:
            acknowledge(first_record_read).await;
            while !(got_past_wait_for_waiter.try_assert() && notified_waiting_writers.try_assert())
            {
                assert_pending!(second_record_read.poll());
            }

            // And now the writer should be woken up since the acknowledgement was processed, and
            // the blocked write should be able to complete:
            assert_buffer_is_empty!(ledger);

            let second_bytes_written = second_record_write.await;
            assert_enough_bytes_written!(second_bytes_written, SizedRecord, second_write_size);

            writer.flush().await.expect("flush should not fail");

            // Close the writer which closes everything so that our final read indicates that we've
            // reached the end, which is what we want and expect.
            writer.close();

            assert_buffer_size!(ledger, 1, second_bytes_written);

            // And now our second read, after having been woken up to drive the pending
            // acknowledgement, should now be woken up again and be able to read the second write,
            // but again, we haven't acknowledged it yet, so the ledger is not yet updated:
            let second_record_read_result =
                second_record_read.await.expect("read task should not fail");
            assert_eq!(second_record_read_result, second_record);
            assert_buffer_size!(ledger, 1, second_bytes_written);

            // Now acknowledge the record, and do our final read:
            acknowledge(second_record_read_result).await;

            let final_record_read = read_next(&mut reader).await;
            assert_eq!(final_record_read, None);
            assert_buffer_is_empty!(ledger);
        }
    });

    let parent = trace_span!("writer_waits_when_buffer_is_full");
    fut.instrument(parent.or_current()).await;
}

#[tokio::test]
async fn writer_rolls_data_files_when_the_limit_is_exceeded() {
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with and arbitrarily low max buffer size, and two write sizes that
            // will both fit just under the limit but will provide no chance for another write to
            // fit.  This will trigger data file rollover when we attempt the second write.
            //
            // The sizes are different so that we can assert that we got back the expected record at
            // each read we perform.
            let first_write_size = 92;
            let first_record = SizedRecord::new(first_write_size);

            let second_write_size = 96;
            let second_record = SizedRecord::new(second_write_size);

            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&second_record);
            let (mut writer, mut reader, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir, max_data_file_size).await;

            assert_buffer_is_empty!(ledger);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // First write should always complete because we haven't written anything yet, so we
            // haven't exceed our total buffer size limit yet, or the size limit of the data file
            // itself.  We do need this write to be big enough to exceed the max data file limit,
            // though.
            let first_bytes_written = writer
                .write_record(first_record.clone())
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(first_bytes_written, SizedRecord, first_write_size);

            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(ledger, 1, first_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // Second write should also always complete, but at this point, we should have rolled
            // over to the next data file.
            let second_bytes_written = writer
                .write_record(second_record.clone())
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(second_bytes_written, SizedRecord, second_write_size);

            writer.flush().await.expect("flush should not fail");
            writer.close();

            assert_buffer_size!(ledger, 2, first_bytes_written + second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            // Now read both records, make sure they are what we expect, etc.
            let first_record_read = read_next_some(&mut reader).await;
            assert_eq!(first_record_read, first_record);
            acknowledge(first_record_read).await;

            assert_buffer_size!(ledger, 2, first_bytes_written + second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            let second_record_read = read_next_some(&mut reader).await;
            assert_eq!(second_record_read, second_record);
            acknowledge(second_record_read).await;

            assert_buffer_size!(ledger, 1, second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);

            let final_empty_read = read_next(&mut reader).await;
            assert_eq!(final_empty_read, None);

            assert_buffer_is_empty!(ledger);
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);
        }
    })
    .await;
}

#[tokio::test]
async fn writer_rolls_data_files_when_the_limit_is_exceeded_after_reload() {
    let _a = install_tracing_helpers();
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with an arbitrarily low max buffer size, and two write sizes that
            // will both fit just under the limit but will provide no chance for another write to
            // fit.  This will trigger data file rollover when we attempt the second write.
            //
            // The sizes are different so that we can assert that we got back the expected record at
            // each read we perform.
            let first_write_size = 92;
            let first_record = SizedRecord::new(first_write_size);

            let second_write_size = 96;
            let second_record = SizedRecord::new(second_write_size);

            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&second_record);
            let (mut writer, _, ledger) =
                create_buffer_v2_with_max_data_file_size(data_dir.clone(), max_data_file_size)
                    .await;

            assert_buffer_is_empty!(ledger);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // First write should always complete because we haven't written anything yet, so we
            // haven't exceed our total buffer size limit yet, or the size limit of the data file
            // itself.  We do need this write to be big enough to exceed the max data file limit,
            // though.
            let first_bytes_written = writer
                .write_record(first_record.clone())
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(first_bytes_written, SizedRecord, first_write_size);

            writer.flush().await.expect("flush should not fail");
            assert_buffer_size!(ledger, 1, first_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // Now drop the original reader/writer and reload it.  We want to make sure that when
            // the current writer data file is at or over the limit, the writer can correctly
            // determine whether or not it should simply move to the next file ID or if it actually
            // needs to wait for the reader.
            drop(writer);
            drop(ledger);

            let open_wait = Duration::from_secs(5);
            let second_buffer_open =
                create_buffer_v2_with_max_data_file_size(data_dir, max_data_file_size);
            let (mut writer, mut reader, ledger) = timeout(open_wait, second_buffer_open)
                .await
                .expect("failed to open buffer a second time in the expected timeframe");
            assert_buffer_size!(ledger, 1, first_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 0);

            // Second write should also always complete, but at this point, we should have rolled
            // over to the next data file.
            let second_bytes_written = writer
                .write_record(second_record.clone())
                .await
                .expect("write should not fail");
            assert_enough_bytes_written!(second_bytes_written, SizedRecord, second_write_size);

            writer.flush().await.expect("flush should not fail");
            writer.close();

            assert_buffer_size!(ledger, 2, first_bytes_written + second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            // Now read both records, make sure they are what we expect, etc.
            let first_record_read = read_next_some(&mut reader).await;
            assert_eq!(first_record_read, first_record);
            acknowledge(first_record_read).await;

            assert_buffer_size!(ledger, 2, first_bytes_written + second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 0, 1);

            let second_record_read = read_next_some(&mut reader).await;
            assert_eq!(second_record_read, second_record);
            acknowledge(second_record_read).await;

            assert_buffer_size!(ledger, 1, second_bytes_written);
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);

            let final_empty_read = read_next(&mut reader).await;
            assert_eq!(final_empty_read, None);

            assert_buffer_is_empty!(ledger);
            assert_reader_writer_v2_file_positions!(ledger, 1, 1);
        }
    })
    .await;
}

#[tokio::test]
async fn writer_try_write_returns_when_buffer_is_full() {
    let _a = install_tracing_helpers();
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with an arbitrarily low max buffer size, such that we can construct
            // two writes that would otherwise fit by themselves but will end up with the second not
            // being able to fit as the buffer is exactly full.
            let write_size = 96;
            let first_record = SizedRecord::new(write_size);
            let second_record = SizedRecord::new(write_size);

            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&second_record);
            let (mut writer, _, ledger) =
                create_buffer_v2_with_data_file_count_limit(data_dir, max_data_file_size, 2).await;

            assert_buffer_is_empty!(ledger);

            // First write should succeed because it is exactly the maximum size of a data file.
            let first_write_result = writer
                .try_write_record(first_record)
                .await
                .expect("write should not fail");
            assert!(matches!(first_write_result, TryWriteOutcome::Written));
            writer.flush().await.expect("flush should not fail");

            // This write should return immediately because the buffer should be exactly full at this point:
            let second_write_result = writer
                .try_write_record(second_record.clone())
                .await
                .expect("write should not fail");
            assert!(matches!(second_write_result, TryWriteOutcome::Full(_)));
        }
    })
    .await;
}

#[tokio::test]
async fn writer_can_validate_last_write_when_buffer_is_full() {
    let _a = install_tracing_helpers();
    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            // Create our buffer with an arbitrarily low max buffer size, such that we can construct
            // two writes that would otherwise fit by themselves but will end up with the second not
            // being able to fit as the buffer is exactly full.
            let write_size = 96;
            let first_record = SizedRecord::new(write_size);
            let second_record = SizedRecord::new(write_size);

            let max_data_file_size = get_minimum_data_file_size_for_record_payload(&second_record);
            let (mut writer, _, ledger) = create_buffer_v2_with_data_file_count_limit(
                data_dir.clone(),
                max_data_file_size,
                2,
            )
            .await;

            assert_buffer_is_empty!(ledger);

            // First write should succeed because it is exactly the maximum size of a data file.
            let first_write_result = writer
                .try_write_record(first_record)
                .await
                .expect("write should not fail");
            assert!(matches!(first_write_result, TryWriteOutcome::Written));
            writer.flush().await.expect("flush should not fail");

            // This write should return immediately because the buffer should be exactly full at this point:
            let second_write_result = writer
                .try_write_record(second_record.clone())
                .await
                .expect("write should not fail");
            assert!(matches!(second_write_result, TryWriteOutcome::Full(_)));

            // Now that we know that the buffer is truly full, close it and reopen it. Even though
            // it's full, this should succeed because being full should not block things like
            // reading/validating the last write, etc.
            drop(writer);
            drop(ledger);

            let (_, _, ledger) = create_buffer_v2_with_data_file_count_limit::<_, SizedRecord>(
                data_dir,
                max_data_file_size,
                2,
            )
            .await;
            assert_buffer_records!(ledger, 1);
        }
    })
    .await;
}
