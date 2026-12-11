use std::{
    collections::HashMap,
    num::NonZeroU64,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures::StreamExt;
use roaring::RoaringTreemap;
use serde::{Deserialize, Serialize};
use tokio::time::interval;
use vector_lib::{
    configurable::configurable_component, finalization::BatchStatusReceiver,
    finalizer::UnorderedFinalizer,
};
use warp::Rejection;

use super::ApiError;
use crate::{event::BatchStatus, shutdown::ShutdownSignal};

/// Acknowledgement configuration for the `splunk_hec` source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(default)]
pub(super) struct HecAcknowledgementsConfig {
    /// Enables end-to-end acknowledgements.
    pub enabled: Option<bool>,

    /// The maximum number of acknowledgement statuses pending query across all channels.
    ///
    /// Equivalent to the `max_number_of_acked_requests_pending_query` Splunk HEC setting.
    ///
    /// Minimum of `1`.
    #[configurable(metadata(docs::human_name = "Max Number of Pending Acknowledgements"))]
    pub max_pending_acks: NonZeroU64,

    /// The maximum number of Splunk HEC channels clients can use with this source.
    ///
    /// Minimum of `1`.
    #[configurable(metadata(docs::human_name = "Max Number of Acknowledgement Channels"))]
    pub max_number_of_ack_channels: NonZeroU64,

    /// The maximum number of acknowledgement statuses pending query for a single channel.
    ///
    /// Equivalent to the `max_number_of_acked_requests_pending_query_per_ack_channel` Splunk HEC setting.
    ///
    /// Minimum of `1`.
    #[configurable(metadata(
        docs::human_name = "Max Number of Pending Acknowledgements Per Channel"
    ))]
    pub max_pending_acks_per_channel: NonZeroU64,

    /// Whether or not to remove channels after idling for `max_idle_time` seconds.
    ///
    /// A channel is idling if it is not used for sending data or querying acknowledgement statuses.
    #[configurable(metadata(docs::human_name = "Acknowledgement Idle Cleanup"))]
    pub ack_idle_cleanup: bool,

    /// The amount of time, in seconds, a channel is allowed to idle before removal.
    ///
    /// Channels can potentially idle for longer than this setting but clients should not rely on such behavior.
    ///
    /// Minimum of `1`.
    pub max_idle_time: NonZeroU64,
}

impl Default for HecAcknowledgementsConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            max_pending_acks: NonZeroU64::new(10_000_000).unwrap(),
            max_number_of_ack_channels: NonZeroU64::new(1_000_000).unwrap(),
            max_pending_acks_per_channel: NonZeroU64::new(1_000_000).unwrap(),
            ack_idle_cleanup: false,
            max_idle_time: NonZeroU64::new(300).unwrap(),
        }
    }
}

pub(super) struct IndexerAcknowledgement {
    max_pending_acks: u64,
    max_pending_acks_per_channel: u64,
    max_number_of_ack_channels: u64,
    channels: Arc<tokio::sync::Mutex<HashMap<String, Arc<Channel>>>>,
    shutdown: ShutdownSignal,
    total_pending_acks: AtomicU64,
}

/// Capacity held by a request until it can return an acknowledgement ID.
/// Dropping an uncommitted reservation releases capacity without registering a finalizer.
pub(super) struct AckReservation<'a> {
    channel: Arc<Channel>,
    total_pending_acks: &'a AtomicU64,
    committed: bool,
}

impl AckReservation<'_> {
    pub(super) fn commit(mut self, batch_rx: BatchStatusReceiver) -> u64 {
        let ack_id = self.channel.get_ack_id(batch_rx);
        self.committed = true;
        ack_id
    }
}

impl Drop for AckReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.total_pending_acks.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl IndexerAcknowledgement {
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Changing this source helper signature is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    pub(super) fn new(config: HecAcknowledgementsConfig, shutdown: ShutdownSignal) -> Self {
        let channels: Arc<tokio::sync::Mutex<HashMap<String, Arc<Channel>>>> =
            Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let max_idle_time = u64::from(config.max_idle_time);
        let idle_task_channels = Arc::clone(&channels);

        if config.ack_idle_cleanup {
            crate::spawn_in_current_span(async move {
                let mut interval = interval(Duration::from_secs(max_idle_time));
                loop {
                    interval.tick().await;
                    let mut channels = idle_task_channels.lock().await;
                    let now = Instant::now();

                    channels.retain(|_, channel| {
                        // A request holding a reservation must be able to commit to this channel.
                        Arc::strong_count(channel) > 1
                            || now.duration_since(channel.get_last_used()).as_secs()
                                <= max_idle_time
                    });
                }
            });
        }

        Self {
            max_pending_acks: u64::from(config.max_pending_acks),
            max_pending_acks_per_channel: u64::from(config.max_pending_acks_per_channel),
            max_number_of_ack_channels: u64::from(config.max_number_of_ack_channels),
            channels,
            shutdown,
            total_pending_acks: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(super) fn pending_ack_count(&self) -> u64 {
        self.total_pending_acks.load(Ordering::Relaxed)
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    /// Creates a channel with the specified id if it does not exist.
    async fn create_or_get_channel(&self, id: String) -> Result<Arc<Channel>, Rejection> {
        let mut channels = self.channels.lock().await;
        if let Some(channel) = channels.get(&id) {
            return Ok(Arc::clone(channel));
        }

        if channels.len() < self.max_number_of_ack_channels as usize {
            // Create the channel if it does not exist
            let channel = Arc::new(Channel::new(
                self.max_pending_acks_per_channel,
                self.shutdown.clone(),
            ));
            channels.insert(id, Arc::clone(&channel));
            Ok(channel)
        } else {
            Err(Rejection::from(ApiError::ServiceUnavailable))
        }
    }

    /// Gets the next available ack id from a specified channel, creating the channel if it does not exist
    pub(super) async fn get_ack_id_from_channel(
        &self,
        channel_id: String,
        batch_rx: BatchStatusReceiver,
    ) -> Result<u64, Rejection> {
        Ok(self.reserve(channel_id).await?.commit(batch_rx))
    }

    /// Checks capacity before parsing, without publishing an ACK for a possibly invalid request.
    pub(super) async fn reserve(
        &self,
        channel_id: String,
    ) -> Result<AckReservation<'_>, Rejection> {
        let channel = self.create_or_get_channel(channel_id).await?;
        let previous_pending_acks = self.total_pending_acks.fetch_add(1, Ordering::Relaxed);
        let reservation = AckReservation {
            channel,
            total_pending_acks: &self.total_pending_acks,
            committed: false,
        };
        if previous_pending_acks >= self.max_pending_acks && !self.reclaim_ack_capacity().await {
            return Err(Rejection::from(ApiError::ServiceUnavailable));
        }

        reservation.channel.touch();
        Ok(reservation)
    }

    /// Gets the requested ack id statuses from a specified channel, creating the channel if it does not exist
    pub(super) async fn get_acks_status_from_channel(
        &self,
        channel_id: String,
        ack_ids: &[u64],
    ) -> Result<HashMap<u64, bool>, Rejection> {
        let channel = self.create_or_get_channel(channel_id).await?;
        let acks_status = channel.get_acks_status(ack_ids);
        let dropped_ack_count = acks_status.values().filter(|status| **status).count();
        self.total_pending_acks
            .fetch_sub(dropped_ack_count as u64, Ordering::Relaxed);
        Ok(acks_status)
    }

    /// Reclaims capacity from a ready ACK unless another request already freed a slot.
    async fn reclaim_ack_capacity(&self) -> bool {
        let channels = self.channels.lock().await;
        let mut ordered_channels = channels.values().collect::<Vec<_>>();
        ordered_channels.sort_by_cached_key(|channel| channel.get_last_used());
        ordered_channels.iter().any(|channel| {
            channel.reclaim_ack_capacity(&self.total_pending_acks, self.max_pending_acks)
        }) || self.total_pending_acks.load(Ordering::Relaxed) <= self.max_pending_acks
    }
}

pub(super) struct Channel {
    last_used_timestamp: RwLock<Instant>,
    currently_available_ack_id: AtomicU64,
    ack_ids_status: Arc<Mutex<RoaringTreemap>>,
    ack_event_finalizer: UnorderedFinalizer<u64>,
}

impl Channel {
    fn new(max_pending_acks_per_channel: u64, shutdown: ShutdownSignal) -> Self {
        let ack_ids_status = Arc::new(Mutex::new(RoaringTreemap::new()));
        let finalizer_ack_ids_status = Arc::clone(&ack_ids_status);
        let (ack_event_finalizer, mut ack_stream) = UnorderedFinalizer::new(Some(shutdown));
        crate::spawn_in_current_span(async move {
            while let Some((status, ack_id)) = ack_stream.next().await {
                if status == BatchStatus::Delivered {
                    let mut ack_ids_status = finalizer_ack_ids_status.lock().unwrap();
                    ack_ids_status.insert(ack_id);
                    if ack_ids_status.len() > max_pending_acks_per_channel {
                        match ack_ids_status.min() {
                            Some(min) => ack_ids_status.remove(min),
                            // max pending acks per channel is guaranteed to be >= 1,
                            // thus there must be at least one ack id available to remove
                            None => unreachable!(
                                "Indexer acknowledgements channel must allow at least one pending ack"
                            ),
                        };
                    }
                }
            }
        });

        Self {
            last_used_timestamp: RwLock::new(Instant::now()),
            currently_available_ack_id: AtomicU64::new(0),
            ack_ids_status,
            ack_event_finalizer,
        }
    }

    fn get_ack_id(&self, batch_rx: BatchStatusReceiver) -> u64 {
        self.touch();
        let ack_id = self
            .currently_available_ack_id
            .fetch_add(1, Ordering::Relaxed);
        self.ack_event_finalizer.add(ack_id, batch_rx);
        ack_id
    }

    fn get_acks_status(&self, acks: &[u64]) -> HashMap<u64, bool> {
        self.touch();
        let mut ack_ids_status = self.ack_ids_status.lock().unwrap();
        acks.iter()
            .map(|ack_id| (*ack_id, ack_ids_status.remove(*ack_id)))
            .collect()
    }

    fn get_last_used(&self) -> Instant {
        let last_used_timestamp = self.last_used_timestamp.read().unwrap();
        *last_used_timestamp
    }

    fn touch(&self) {
        // Sample after locking so concurrent touches cannot store an older timestamp last.
        let mut last_used_timestamp = self.last_used_timestamp.write().unwrap();
        *last_used_timestamp = Instant::now();
    }

    fn reclaim_ack_capacity(&self, total_pending_acks: &AtomicU64, max_pending_acks: u64) -> bool {
        let mut ack_ids_status = self.ack_ids_status.lock().unwrap();
        let Some(ack_id) = ack_ids_status.min() else {
            return total_pending_acks.load(Ordering::Relaxed) <= max_pending_acks;
        };
        // Claim the eviction atomically with respect to reservation releases. If a
        // rejected request already made room, preserve this client's ready ACK.
        if total_pending_acks
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |pending| {
                (pending > max_pending_acks).then(|| pending - 1)
            })
            .is_ok()
        {
            ack_ids_status.remove(ack_id);
        }
        true
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub(super) struct HecAckStatusRequest {
    pub acks: Vec<u64>,
}

#[derive(Deserialize, Serialize, Debug)]
pub(super) struct HecAckStatusResponse {
    pub acks: HashMap<u64, bool>,
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        panic::{AssertUnwindSafe, catch_unwind},
        time::Instant,
    };

    use futures::FutureExt as _;

    use tokio::{time, time::sleep};
    use vector_lib::event::{BatchNotifier, EventFinalizer, EventStatus};

    use super::{Channel, HecAcknowledgementsConfig, IndexerAcknowledgement};
    use crate::shutdown::ShutdownSignal;

    async fn ready_ack(idx_ack: &IndexerAcknowledgement, channel_id: &str) -> u64 {
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let ack_id = idx_ack
            .get_ack_id_from_channel(channel_id.into(), receiver)
            .await
            .unwrap();
        drop(batch);
        let channel = idx_ack
            .create_or_get_channel(channel_id.into())
            .await
            .unwrap();
        time::timeout(time::Duration::from_secs(5), async {
            while !channel.ack_ids_status.lock().unwrap().contains(ack_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        ack_id
    }

    #[tokio::test]
    async fn test_reservation_refreshes_eviction_order_before_commit() {
        let idx_ack = IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                max_pending_acks: NonZeroU64::new(3).unwrap(),
                ..Default::default()
            },
            ShutdownSignal::noop(),
        );
        let active_id = ready_ack(&idx_ack, "active").await;
        let idle_id = ready_ack(&idx_ack, "idle").await;
        for (id, age) in [("active", 30), ("idle", 20)] {
            let channel = idx_ack.create_or_get_channel(id.into()).await.unwrap();
            *channel.last_used_timestamp.write().unwrap() = Instant::now()
                .checked_sub(time::Duration::from_secs(age))
                .unwrap();
        }
        // Admission keeps this channel active even while its downstream send is blocked.
        let active = idx_ack.reserve("active".into()).await.unwrap();
        let incoming = idx_ack.reserve("incoming".into()).await.unwrap();
        assert!(
            idx_ack
                .get_acks_status_from_channel("active".into(), &[active_id])
                .await
                .unwrap()[&active_id]
        );
        assert!(
            !idx_ack
                .get_acks_status_from_channel("idle".into(), &[idle_id])
                .await
                .unwrap()[&idle_id]
        );
        drop((active, incoming));
        assert_eq!(idx_ack.pending_ack_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_released_reservation_preserves_ready_ack_during_eviction() {
        let idx_ack = std::sync::Arc::new(IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                max_pending_acks: NonZeroU64::new(2).unwrap(),
                ..Default::default()
            },
            ShutdownSignal::noop(),
        ));
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let delivered_id = idx_ack
            .get_ack_id_from_channel("delivered".into(), receiver)
            .await
            .unwrap();
        drop(batch);
        let delivered = idx_ack
            .create_or_get_channel("delivered".into())
            .await
            .unwrap();
        time::timeout(time::Duration::from_secs(5), async {
            while !delivered
                .ack_ids_status
                .lock()
                .unwrap()
                .contains(delivered_id)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let rejected = idx_ack.reserve("rejected".into()).await.unwrap();

        // Pause eviction while it samples a channel's timestamp, after admission
        // has observed a full tracker but before it can remove a delivered ACK.
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let blocker = std::thread::spawn(move || {
            let _timestamp = delivered.last_used_timestamp.write().unwrap();
            locked_tx.send(()).unwrap();
            release_rx
                .recv_timeout(time::Duration::from_secs(5))
                .unwrap();
        });
        locked_rx
            .recv_timeout(time::Duration::from_secs(5))
            .unwrap();
        let incoming_idx = std::sync::Arc::clone(&idx_ack);
        let (_incoming_batch, receiver) = BatchNotifier::new_with_receiver();
        let incoming = tokio::spawn(async move {
            incoming_idx
                .get_ack_id_from_channel("incoming".into(), receiver)
                .await
        });
        time::timeout(time::Duration::from_secs(5), async {
            while idx_ack.pending_ack_count() != 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(rejected);
        assert_eq!(idx_ack.pending_ack_count(), 2);
        release_tx.send(()).unwrap();
        incoming.await.unwrap().unwrap();
        blocker.join().unwrap();
        let statuses = idx_ack
            .get_acks_status_from_channel("delivered".into(), &[delivered_id])
            .await
            .unwrap();
        assert!(
            statuses[&delivered_id],
            "a released reservation made room without evicting this ACK"
        );
        assert_eq!(idx_ack.pending_ack_count(), 1);
    }

    #[tokio::test]
    async fn test_reservation_releases_capacity_without_issuing_ack() {
        let idx_ack = IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                max_pending_acks: NonZeroU64::new(1).unwrap(),
                ..Default::default()
            },
            ShutdownSignal::noop(),
        );
        let reservation = idx_ack.reserve("channel".to_owned()).await.unwrap();
        assert_eq!(idx_ack.pending_ack_count(), 1);
        assert!(idx_ack.reserve("channel".to_owned()).await.is_err());
        assert_eq!(idx_ack.pending_ack_count(), 1);
        drop(reservation);
        assert_eq!(idx_ack.pending_ack_count(), 0);
        let reservation = idx_ack.reserve("channel".to_owned()).await.unwrap();
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        assert_eq!(reservation.commit(receiver), 0);
        assert_eq!(idx_ack.pending_ack_count(), 1);
        drop(batch);
    }

    #[tokio::test]
    async fn test_reservation_releases_capacity_if_eviction_panics() {
        let idx_ack = IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                max_pending_acks: NonZeroU64::new(2).unwrap(),
                ack_idle_cleanup: false,
                ..Default::default()
            },
            ShutdownSignal::noop(),
        );
        let first = idx_ack.reserve("first".to_owned()).await.unwrap();
        let second = idx_ack.reserve("second".to_owned()).await.unwrap();
        let timestamp = &first.channel.last_used_timestamp;
        assert!(
            catch_unwind(|| {
                let _guard = timestamp.write().unwrap();
                panic!("poison the eviction sort key");
            })
            .is_err()
        );

        let result = AssertUnwindSafe(idx_ack.reserve("third".to_owned()))
            .catch_unwind()
            .await;
        assert!(result.is_err());
        assert_eq!(idx_ack.pending_ack_count(), 2);
        drop((first, second));
        assert_eq!(idx_ack.pending_ack_count(), 0);
    }

    #[tokio::test]
    async fn test_reservation_keeps_channel_alive_until_commit() {
        let idx_ack = IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                ack_idle_cleanup: true,
                max_idle_time: NonZeroU64::new(1).unwrap(),
                ..Default::default()
            },
            ShutdownSignal::noop(),
        );
        let reservation = idx_ack.reserve("channel".to_owned()).await.unwrap();
        sleep(time::Duration::from_secs(3)).await;
        let channel = idx_ack
            .create_or_get_channel("channel".to_owned())
            .await
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&channel, &reservation.channel));
        let (batch, receiver) = BatchNotifier::new_with_receiver();
        let ack_id = reservation.commit(receiver);
        drop(batch);
        time::timeout(time::Duration::from_secs(5), async {
            loop {
                let statuses = idx_ack
                    .get_acks_status_from_channel("channel".to_owned(), &[ack_id])
                    .await
                    .unwrap();
                if statuses[&ack_id] {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(idx_ack.pending_ack_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn test_dropped_reservation_refreshes_channel_idle_time() {
        let idx_ack = IndexerAcknowledgement::new(
            HecAcknowledgementsConfig {
                ack_idle_cleanup: true,
                max_idle_time: NonZeroU64::new(1).unwrap(),
                ..Default::default()
            },
            ShutdownSignal::noop(),
        );
        let ack_id = ready_ack(&idx_ack, "active").await;
        let expired_at = Instant::now()
            .checked_sub(time::Duration::from_secs(3))
            .unwrap();
        for id in ["active", "idle"] {
            let channel = idx_ack.create_or_get_channel(id.to_owned()).await.unwrap();
            *channel.last_used_timestamp.write().unwrap() = expired_at;
        }
        drop(idx_ack.reserve("active".to_owned()).await.unwrap());
        sleep(time::Duration::from_secs(2)).await;
        assert!(!idx_ack.channels.lock().await.contains_key("idle"));
        assert!(
            idx_ack
                .get_acks_status_from_channel("active".to_owned(), &[ack_id])
                .await
                .unwrap()[&ack_id]
        );
    }

    #[tokio::test]
    async fn test_channel_get_ack_id_and_acks_status() {
        channel_get_ack_id_and_status(EventStatus::Delivered, true).await;
    }

    #[tokio::test]
    async fn test_channel_get_ack_id_and_nacks_status() {
        channel_get_ack_id_and_status(EventStatus::Rejected, false).await;
    }

    async fn channel_get_ack_id_and_status(status: EventStatus, result: bool) {
        let shutdown = ShutdownSignal::noop();
        let max_pending_acks_per_channel = 10;
        let channel = Channel::new(max_pending_acks_per_channel, shutdown);
        let expected_ack_ids: Vec<u64> = (0..10).collect();

        for expected_ack_id in &expected_ack_ids {
            let (tx, batch_rx) = BatchNotifier::new_with_receiver();
            assert_eq!(*expected_ack_id, channel.get_ack_id(batch_rx));
            EventFinalizer::new(tx).update_status(status);
        }
        // Let the ack finalizer task run
        sleep(time::Duration::from_secs(1)).await;
        assert!(
            channel
                .get_acks_status(&expected_ack_ids)
                .values()
                .all(|&status| status == result)
        );
    }

    #[tokio::test]
    async fn test_channel_get_acks_status_repeat() {
        let shutdown = ShutdownSignal::noop();
        let max_pending_acks_per_channel = 10;
        let channel = Channel::new(max_pending_acks_per_channel, shutdown);
        let expected_ack_ids: Vec<u64> = (0..10).collect();

        for expected_ack_id in &expected_ack_ids {
            let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
            assert_eq!(*expected_ack_id, channel.get_ack_id(batch_rx));
        }
        // Let the ack finalizer task run
        sleep(time::Duration::from_secs(1)).await;
        assert!(
            channel
                .get_acks_status(&expected_ack_ids)
                .values()
                .all(|status| *status)
        );
        // Subsequent queries for the same ackId's should result in false
        assert!(
            channel
                .get_acks_status(&expected_ack_ids)
                .values()
                .all(|status| !*status)
        );
    }

    #[tokio::test]
    async fn test_channel_get_ack_id_exceed_max_pending_acks_per_channel() {
        let shutdown = ShutdownSignal::noop();
        let max_pending_acks_per_channel = 10;
        let channel = Channel::new(max_pending_acks_per_channel, shutdown);
        let dropped_pending_ack_ids: Vec<u64> = (0..10).collect();
        let expected_ack_ids: Vec<u64> = (10..20).collect();

        for ack_id in dropped_pending_ack_ids
            .iter()
            .chain(expected_ack_ids.iter())
        {
            let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
            assert_eq!(*ack_id, channel.get_ack_id(batch_rx));
        }
        // Let the ack finalizer task run
        sleep(time::Duration::from_secs(1)).await;
        // The first 10 pending ack ids are dropped
        assert!(
            channel
                .get_acks_status(&dropped_pending_ack_ids)
                .values()
                .all(|status| !*status)
        );
        // The second 10 pending ack ids can be queried
        assert!(
            channel
                .get_acks_status(&expected_ack_ids)
                .values()
                .all(|status| *status)
        );
    }

    #[tokio::test]
    async fn test_indexer_ack_exceed_max_pending_acks_drop_acks() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            max_pending_acks: NonZeroU64::new(10).unwrap(),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);
        let channel = String::from("channel-id");

        let dropped_pending_ack_ids: Vec<u64> = (0..10).collect();
        let expected_ack_ids: Vec<u64> = (10..20).collect();

        for ack_id in dropped_pending_ack_ids
            .iter()
            .chain(expected_ack_ids.iter())
        {
            let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
            assert_eq!(
                *ack_id,
                idx_ack
                    .get_ack_id_from_channel(channel.clone(), batch_rx)
                    .await
                    .unwrap()
            );
            sleep(time::Duration::from_millis(100)).await;
        }
        sleep(time::Duration::from_secs(1)).await;
        assert!(
            idx_ack
                .get_acks_status_from_channel(channel.clone(), &dropped_pending_ack_ids)
                .await
                .unwrap()
                .values()
                .all(|status| !*status)
        );
        assert!(
            idx_ack
                .get_acks_status_from_channel(channel, &expected_ack_ids)
                .await
                .unwrap()
                .values()
                .all(|status| *status)
        );
    }

    #[tokio::test]
    async fn test_indexer_ack_exceed_max_pending_acks_server_busy() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            max_pending_acks: NonZeroU64::new(1).unwrap(),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);
        let channel = String::from("channel-id");

        let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
        idx_ack
            .get_ack_id_from_channel(channel.clone(), batch_rx)
            .await
            .unwrap();

        let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
        assert!(
            idx_ack
                .get_ack_id_from_channel(channel.clone(), batch_rx)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_indexer_ack_create_channels() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);

        let channel_one = idx_ack
            .create_or_get_channel(String::from("channel-id-1"))
            .await
            .unwrap();
        let channel_two = idx_ack
            .create_or_get_channel(String::from("channel-id-2"))
            .await
            .unwrap();

        let (batch_notifier, batch_rx) = BatchNotifier::new_with_receiver();
        let channel_one_ack_id = channel_one.get_ack_id(batch_rx);
        drop(batch_notifier);
        let (batch_notifier, batch_rx) = BatchNotifier::new_with_receiver();
        let channel_two_ack_id = channel_two.get_ack_id(batch_rx);
        drop(batch_notifier);

        assert_eq!(0, channel_one_ack_id);
        assert_eq!(0, channel_two_ack_id);
    }

    #[tokio::test]
    async fn test_indexer_ack_create_channels_exceed_max_number_of_ack_channels() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            max_number_of_ack_channels: NonZeroU64::new(1).unwrap(),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);

        let _channel_one = idx_ack
            .create_or_get_channel(String::from("channel-id-1"))
            .await
            .unwrap();

        assert!(
            idx_ack
                .create_or_get_channel(String::from("channel-id-2"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_indexer_ack_channel_idle_expiration() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            max_number_of_ack_channels: NonZeroU64::new(1).unwrap(),
            ack_idle_cleanup: true,
            max_idle_time: NonZeroU64::new(1).unwrap(),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);
        let channel = idx_ack
            .create_or_get_channel(String::from("channel-id-1"))
            .await
            .unwrap();
        drop(channel);
        // Allow channel to expire and free up the max channel limit of 1
        sleep(time::Duration::from_secs(3)).await;
        assert!(
            idx_ack
                .create_or_get_channel(String::from("channel-id-2"))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_indexer_ack_channel_active_does_not_expire() {
        let shutdown = ShutdownSignal::noop();
        let config = HecAcknowledgementsConfig {
            enabled: Some(true),
            ack_idle_cleanup: true,
            max_idle_time: NonZeroU64::new(2).unwrap(),
            ..Default::default()
        };
        let idx_ack = IndexerAcknowledgement::new(config, shutdown);
        let channel = String::from("channel-id");
        let expected_ack_ids: Vec<u64> = (0..10).collect();

        for expected_ack_id in &expected_ack_ids {
            let (_tx, batch_rx) = BatchNotifier::new_with_receiver();
            assert_eq!(
                *expected_ack_id,
                idx_ack
                    .get_ack_id_from_channel(channel.clone(), batch_rx)
                    .await
                    .unwrap()
            );
        }
        sleep(time::Duration::from_secs(2)).await;
        assert!(
            idx_ack
                .get_acks_status_from_channel(channel.clone(), &expected_ack_ids)
                .await
                .unwrap()
                .values()
                .all(|status| *status)
        );
    }
}
