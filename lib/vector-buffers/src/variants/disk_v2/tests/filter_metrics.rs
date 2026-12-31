//! Buffer-usage accounting around `Bufferable::filter_unencodable`.
//!
//! When the disk-v2 sender drops sub-items because they exceed protobuf nesting
//! limits, those drops must show up as unintentional buffer drops so that
//! `buffer_size_*` (received minus left) stays consistent with what is actually
//! queued on disk. Without that, a single rejected event makes the buffer report
//! one queued event forever.

use super::create_default_buffer_v2_with_usage;
use crate::{
    WhenFull,
    test::{FilterableBatch, install_tracing_helpers, with_temp_dir},
    topology::channel::{BufferSender, SenderAdapter},
};

/// A partial-filter drop on a disk-v2 send must show up as an unintentional buffer
/// drop, so `buffer_size_*` stays consistent with what actually landed on disk.
///
/// The disk buffer accounts for accepted writes and filtering through its ledger.
/// The sender must not count them again.
#[tokio::test]
async fn filter_drops_are_reported_as_unintentional_buffer_drops() {
    let _a = install_tracing_helpers();

    with_temp_dir(|dir| {
        let data_dir = dir.to_path_buf();

        async move {
            let (writer, _reader, _ledger, usage) =
                create_default_buffer_v2_with_usage::<_, FilterableBatch>(data_dir).await;
            let mut sender = BufferSender::new(SenderAdapter::from(writer), WhenFull::Block);

            // 10 events arrive, filter keeps 3. Flush after each send so the
            // ledger's `track_write` actually reaches the usage handle (it only
            // fires when buffered writes are flushed to disk).
            sender
                .send(
                    FilterableBatch {
                        events: 10,
                        post_filter: 3,
                    },
                    None,
                )
                .await
                .expect("send should succeed");
            sender.flush().await.expect("flush should succeed");

            let snapshot = usage.snapshot();
            assert_eq!(
                snapshot.received_event_count, 10,
                "received counts both the 7 filter-dropped events (via track_dropped) \
                 and the 3 events flushed to disk (via track_write)",
            );
            assert_eq!(
                snapshot.dropped_event_count, 7,
                "filter drops show up under the disk-v2 stage's unintentional dropped count \
                 so buffer_size stays consistent (received - sent - dropped = 3 queued)",
            );
            assert_eq!(
                snapshot.dropped_event_count_intentional, 0,
                "no buffer-fullness drops here",
            );

            // 5 events arrive, filter drops them all (nothing reaches disk).
            sender
                .send(
                    FilterableBatch {
                        events: 5,
                        post_filter: 0,
                    },
                    None,
                )
                .await
                .expect("send should succeed");

            let snapshot = usage.snapshot();
            assert_eq!(
                snapshot.received_event_count, 15,
                "fully-filtered item still bumps received via track_dropped",
            );
            assert_eq!(
                snapshot.dropped_event_count, 12,
                "all 5 events from the fully-filtered item are reported as unintentional drops",
            );
        }
    })
    .await;
}
