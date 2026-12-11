use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hash},
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use futures::stream::{Fuse, Stream, StreamExt};
use pin_project::pin_project;
use tokio_util::time::{DelayQueue, delay_queue::Key};
use twox_hash::XxHash64;
use vector_common::{
    byte_size_of::ByteSizeOf,
    internal_event::{
        BatchFlushReason, BatchFlushed, InternalEventHandle as _, Registered, register,
    },
};
use vector_core::{
    event::Finalizable,
    partition::{PartitionDecision, Partitioner},
    time::KeyedTimer,
};

use crate::batcher::{
    BatchConfig,
    config::BatchConfigParts,
    data::BatchData,
    limiter::{ByteSizeOfItemSize, ItemBatchSize, SizeLimit},
};

/// A `KeyedTimer` based on `DelayQueue`.
pub struct ExpirationQueue<K> {
    /// The timeout to give each new key entry
    timeout: Duration,
    /// The queue of expirations
    expirations: DelayQueue<K>,
    /// The Key -> K mapping, allows for resets
    expiration_map: HashMap<K, Key>,
}

impl<K> ExpirationQueue<K> {
    /// Creates a new `ExpirationQueue`.
    ///
    /// `timeout` is used for all insertions and resets.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            expirations: DelayQueue::new(),
            expiration_map: HashMap::default(),
        }
    }

    /// The number of current subtimers in the queue.
    ///
    /// Includes subtimers which have expired but have not yet been removed via
    /// calls to `poll_expired`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.expirations.len()
    }

    /// Returns `true` if the queue has a length of 0.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<K> KeyedTimer<K> for ExpirationQueue<K>
where
    K: Eq + Hash + Clone,
{
    fn clear(&mut self) {
        self.expirations.clear();
        self.expiration_map.clear();
    }

    fn insert(&mut self, item_key: K) {
        if let Some(expiration_key) = self.expiration_map.get(&item_key) {
            // We already have an expiration entry for this item key, so
            // just reset the expiration.
            self.expirations.reset(expiration_key, self.timeout);
        } else {
            // This is a yet-unseen item key, so create a new expiration
            // entry.
            let expiration_key = self.expirations.insert(item_key.clone(), self.timeout);
            assert!(
                self.expiration_map
                    .insert(item_key, expiration_key)
                    .is_none()
            );
        }
    }

    fn remove(&mut self, item_key: &K) {
        if let Some(expiration_key) = self.expiration_map.remove(item_key) {
            self.expirations.remove(&expiration_key);
        }
    }

    fn poll_expired(&mut self, cx: &mut Context) -> Poll<Option<K>> {
        match ready!(self.expirations.poll_expired(cx)) {
            // No expirations yet.
            None => Poll::Ready(None),
            Some(expiration) => {
                // An item has expired, so remove it from the map and return
                // it.
                assert!(self.expiration_map.remove(expiration.get_ref()).is_some());
                Poll::Ready(Some(expiration.into_inner()))
            }
        }
    }
}

/// Controls the behavior of the batcher in terms of batch size and flush interval.
///
/// This is a temporary solution for pushing in a fixed settings structure so we don't have to worry
/// about misordering parameters and what not.  At some point, we will pull
/// `BatchConfig`/`BatchSettings`/`BatchSize` out of `vector` and move them into `vector_core`, and
/// make it more generalized. We can't do that yet, though, until we've converted all of the sinks
/// with their various specialized batch buffers.
#[derive(Copy, Clone, Debug)]
pub struct BatcherSettings {
    pub timeout: Duration,
    pub size_limit: usize,
    pub item_limit: usize,
}

impl BatcherSettings {
    #[must_use]
    pub const fn new(
        timeout: Duration,
        size_limit: NonZeroUsize,
        item_limit: NonZeroUsize,
    ) -> Self {
        BatcherSettings {
            timeout,
            size_limit: size_limit.get(),
            item_limit: item_limit.get(),
        }
    }

    /// A batcher config using the `ByteSizeOf` trait to determine batch sizes.
    /// The output is a  `Vec<T>`.
    #[must_use]
    pub fn as_byte_size_config<T: ByteSizeOf>(
        &self,
    ) -> BatchConfigParts<SizeLimit<ByteSizeOfItemSize>, Vec<T>> {
        self.as_item_size_config(ByteSizeOfItemSize)
    }

    /// A batcher config using the `ItemBatchSize` trait to determine batch sizes.
    /// The output is a `Vec<T>`.
    pub fn as_item_size_config<T, I>(&self, item_size: I) -> BatchConfigParts<SizeLimit<I>, Vec<T>>
    where
        I: ItemBatchSize<T>,
    {
        BatchConfigParts {
            batch_limiter: SizeLimit {
                batch_size_limit: self.size_limit,
                batch_item_limit: self.item_limit,
                current_size: 0,
                item_size_calculator: item_size,
            },
            batch_data: vec![],
            timeout: self.timeout,
        }
    }

    /// A batcher config using the `ItemBatchSize` trait to determine batch sizes.
    /// The output is built with the supplied object implementing [`BatchData`].
    pub fn as_reducer_config<I, T, B>(
        &self,
        item_size: I,
        reducer: B,
    ) -> BatchConfigParts<SizeLimit<I>, B>
    where
        I: ItemBatchSize<T>,
        B: BatchData<T>,
    {
        BatchConfigParts {
            batch_limiter: SizeLimit {
                batch_size_limit: self.size_limit,
                batch_item_limit: self.item_limit,
                current_size: 0,
                item_size_calculator: item_size,
            },
            batch_data: reducer,
            timeout: self.timeout,
        }
    }
}

#[pin_project]
pub struct PartitionedBatcher<St, Prt, KT, C, F, B>
where
    Prt: Partitioner,
{
    /// A closure that retrieves a new [`BatchConfig`] when needed to batch a
    /// new partition.
    state: F,
    /// The store of live batches. Note that the key here is an option type,
    /// on account of the interface of `Prt`.
    batches: HashMap<Prt::Key, C, BuildHasherDefault<XxHash64>>,
    /// The store of 'closed' batches. When this is not empty it will be
    /// preferentially flushed prior to consuming any new items from the
    /// underlying stream.
    closed_batches: Vec<(Prt::Key, B)>,
    /// The queue of pending batch expirations
    timer: KT,
    /// The partitioner for this `Batcher`
    partitioner: Prt,
    #[pin]
    /// The stream this `Batcher` wraps
    stream: Fuse<St>,
    flushed: Registered<BatchFlushed>,
}

impl<St, Prt, C, F, B> PartitionedBatcher<St, Prt, ExpirationQueue<Prt::Key>, C, F, B>
where
    St: Stream<Item = Prt::Item>,
    Prt: Partitioner + Unpin,
    Prt::Key: Eq + Hash + Clone,
    C: BatchConfig<Prt::Item>,
    F: Fn(&Prt::Key) -> C + Send,
{
    pub fn new(stream: St, partitioner: Prt, timeout: Duration, settings: F) -> Self {
        Self {
            state: settings,
            batches: HashMap::default(),
            closed_batches: Vec::default(),
            timer: ExpirationQueue::new(timeout),
            partitioner,
            stream: stream.fuse(),
            flushed: register(BatchFlushed),
        }
    }
}

#[cfg(test)]
impl<St, Prt, KT, C, F, B> PartitionedBatcher<St, Prt, KT, C, F, B>
where
    St: Stream<Item = Prt::Item>,
    Prt: Partitioner + Unpin,
    Prt::Key: Eq + Hash + Clone,
    C: BatchConfig<Prt::Item, Batch = B>,
    F: Fn(&Prt::Key) -> C + Send,
{
    pub fn with_timer(stream: St, partitioner: Prt, timer: KT, settings: F) -> Self {
        Self {
            state: settings,
            batches: HashMap::default(),
            closed_batches: Vec::default(),
            timer,
            partitioner,
            stream: stream.fuse(),
            flushed: register(BatchFlushed),
        }
    }
}

impl<St, Prt, KT, C, F, B> Stream for PartitionedBatcher<St, Prt, KT, C, F, B>
where
    St: Stream<Item = Prt::Item>,
    Prt: Partitioner + Unpin,
    Prt::Key: Eq + Hash + Clone,
    Prt::Item: Finalizable,
    KT: KeyedTimer<Prt::Key>,
    C: BatchConfig<Prt::Item, Batch = B>,
    F: Fn(&Prt::Key) -> C + Send,
{
    type Item = Result<(Prt::Key, B), Prt::Error>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        let upper = self
            .stream
            .size_hint()
            .1
            .and_then(|remaining| remaining.checked_add(self.batches.len()))
            .and_then(|remaining| remaining.checked_add(self.closed_batches.len()));
        (0, upper)
    }

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        // Check the timers each time a batch completes, so a hot key can't keep a quiet key's batch
        // from ever expiring.
        if let Poll::Ready(Some(item_key)) = this.timer.poll_expired(cx) {
            let mut batch = this
                .batches
                .remove(&item_key)
                .expect("batch should exist if it is set to expire");
            this.flushed.emit(BatchFlushReason::Timeout);
            return Poll::Ready(Some(Ok((item_key, batch.take_batch()))));
        }
        loop {
            if !this.closed_batches.is_empty() {
                return Poll::Ready(this.closed_batches.pop().map(Ok));
            }
            match this.stream.as_mut().poll_next(cx) {
                Poll::Pending => match this.timer.poll_expired(cx) {
                    // Unlike normal streams, `DelayQueue` can return `None`
                    // here but still be usable later if more entries are added.
                    Poll::Pending | Poll::Ready(None) => return Poll::Pending,
                    Poll::Ready(Some(item_key)) => {
                        let mut batch = this
                            .batches
                            .remove(&item_key)
                            .expect("batch should exist if it is set to expire");
                        this.flushed.emit(BatchFlushReason::Timeout);
                        this.closed_batches.push((item_key, batch.take_batch()));
                    }
                },
                Poll::Ready(None) => {
                    // Now that the underlying stream is closed, we need to
                    // clear out our batches, including all expiration
                    // entries. If we had any batches to hand over, we have to
                    // continue looping so the caller can drain them all before
                    // we finish.
                    if !this.batches.is_empty() {
                        this.timer.clear();
                        let flushed = &*this.flushed;
                        this.closed_batches
                            .extend(this.batches.drain().map(|(key, mut batch)| {
                                flushed.emit(BatchFlushReason::Shutdown);
                                (key, batch.take_batch())
                            }));
                        continue;
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(mut item)) => {
                    let item_key = match this.partitioner.partition(&item) {
                        Ok(PartitionDecision::Route(key)) => key,
                        Ok(PartitionDecision::Discard) => {
                            // Discarding a ready input may produce no output indefinitely.
                            if let Poll::Ready(budget) = tokio::task::coop::poll_proceed(cx) {
                                budget.made_progress();
                                continue;
                            }
                            return Poll::Pending;
                        }
                        Err(error) => {
                            return Poll::Ready(Some(Err(
                                error.record_failure(&item.take_finalizers())
                            )));
                        }
                    };

                    // Get the batch for this partition, or create a new one.
                    let batch = if let Some(batch) = this.batches.get_mut(&item_key) {
                        batch
                    } else {
                        let batch = (this.state)(&item_key);
                        this.batches.insert(item_key.clone(), batch);
                        this.timer.insert(item_key.clone());
                        this.batches
                            .get_mut(&item_key)
                            .expect("batch has just been inserted so should exist")
                    };

                    let (fits, metadata) = batch.item_fits_in_batch(&item);
                    if !fits {
                        this.flushed.emit(BatchFlushReason::Size);
                        // This batch is too full to accept a new item, so we move the contents of
                        // the batch into `closed_batches` to be push out of this stream on the
                        // next iteration.
                        this.closed_batches
                            .push((item_key.clone(), batch.take_batch()));

                        // The batch for this partition key was set to
                        // expire, but now it's overflowed and must be
                        // pushed out, so now we reset the batch timeout.
                        this.timer.insert(item_key.clone());
                    }

                    // Insert the item into the batch.
                    batch.push(item, metadata);
                    if batch.is_batch_full() {
                        this.flushed.emit(BatchFlushReason::Size);
                        // If the insertion means the batch is now full, we clear out the batch and
                        // remove it from the list.
                        this.closed_batches
                            .push((item_key.clone(), batch.take_batch()));
                        this.batches.remove(&item_key);
                        this.timer.remove(&item_key);
                    }
                }
            }
        }
    }
}

#[allow(clippy::cast_sign_loss)]
#[cfg(test)]
mod test {
    use std::{
        collections::{HashMap, HashSet},
        convert::Infallible,
        io,
        num::{NonZeroU8, NonZeroUsize},
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use futures::{Stream, StreamExt, stream};
    use pin_project::pin_project;
    use proptest::prelude::*;
    use tokio::time::advance;
    use vector_common::byte_size_of::ByteSizeOf;
    use vector_core::{
        event::{BatchNotifier, BatchStatus, Event, EventFinalizers, Finalizable, LogEvent, Value},
        partition::{PartitionDecision, Partitioner},
        sink::PreparationError,
        time::KeyedTimer,
    };

    use crate::{
        BatcherSettings,
        partitioned_batcher::{ExpirationQueue, PartitionedBatcher},
    };

    #[derive(Debug)]
    /// A test keyed timer
    ///
    /// This timer implements `KeyedTimer` and is rigged up in such a way that
    /// it doesn't _actually_ tell time but instead uses a set of canned
    /// responses for whether deadlines have elapsed or not. This allows us to
    /// include the notion of time in our property tests below.
    struct TestTimer {
        responses: Vec<Poll<Option<u8>>>,
        valid_keys: HashSet<u8>,
    }

    impl TestTimer {
        fn new(responses: Vec<Poll<Option<u8>>>) -> Self {
            Self {
                responses,
                valid_keys: HashSet::new(),
            }
        }
    }

    impl KeyedTimer<u8> for TestTimer {
        fn clear(&mut self) {
            self.valid_keys.clear();
        }

        fn insert(&mut self, item_key: u8) {
            self.valid_keys.insert(item_key);
        }

        fn remove(&mut self, item_key: &u8) {
            self.valid_keys.remove(item_key);
        }

        fn poll_expired(&mut self, _cx: &mut Context) -> Poll<Option<u8>> {
            match self.responses.pop() {
                Some(Poll::Pending) => unreachable!(),
                None | Some(Poll::Ready(None)) => Poll::Ready(None),
                Some(Poll::Ready(Some(k))) => {
                    if self.valid_keys.remove(&k) {
                        Poll::Ready(Some(k))
                    } else {
                        Poll::Ready(None)
                    }
                }
            }
        }
    }

    fn arb_timer() -> impl Strategy<Value = TestTimer> {
        // The timer always returns a `Poll::Ready` and never a `Poll::Pending`.
        Vec::<(bool, u8)>::arbitrary()
            .prop_map(|v| {
                v.into_iter()
                    .map(|(b, k)| {
                        if b {
                            Poll::Ready(Some(k))
                        } else {
                            Poll::Ready(None)
                        }
                    })
                    .collect()
            })
            .prop_map(TestTimer::new)
    }

    /// A test partitioner
    ///
    /// This partitioner is nothing special. It has a large-ish key space but
    /// not so large that we'll never see batches accumulate properly.
    #[pin_project]
    #[derive(Debug)]
    struct TestPartitioner {
        key_space: NonZeroU8,
    }

    #[derive(Debug, Eq, PartialEq)]
    struct TestItem(u64);

    impl ByteSizeOf for TestItem {
        fn allocated_bytes(&self) -> usize {
            0
        }
    }

    impl Finalizable for TestItem {
        fn take_finalizers(&mut self) -> EventFinalizers {
            EventFinalizers::default()
        }
    }

    impl Partitioner for TestPartitioner {
        type Item = TestItem;
        type Key = u8;
        type Error = Infallible;

        #[allow(clippy::cast_possible_truncation)]
        fn partition(
            &self,
            item: &Self::Item,
        ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
            let key = item.0 % u64::from(self.key_space.get());
            Ok(PartitionDecision::Route(key as Self::Key))
        }
    }

    fn arb_partitioner() -> impl Strategy<Value = TestPartitioner> {
        (1..u8::MAX,).prop_map(|(ks,)| TestPartitioner {
            key_space: NonZeroU8::new(ks).unwrap(),
        })
    }

    proptest! {
        #[test]
        fn initial_size_hint(stream: Vec<u64>,
                        item_limit in 1..u16::MAX,
                        allocation_limit in 8..128,
                        partitioner in arb_partitioner(),
                        timer in arb_timer()) {
            // The input length bounds the number of outputs before batching starts.
            // Batching and intentional discards can reduce that count.
            let mut stream = stream::iter(stream.into_iter().map(TestItem));
            let stream_size_hint = stream.size_hint();
            let item_limit = NonZeroUsize::new(item_limit as usize).unwrap();
            let allocation_limit = NonZeroUsize::new(allocation_limit as usize).unwrap();
            let batch_settings = BatcherSettings::new(Duration::from_secs(1), allocation_limit, item_limit);

            let batcher = PartitionedBatcher::with_timer(&mut stream, partitioner, timer,
                                              move |_: &u8| batch_settings.as_byte_size_config::<TestItem>());
            let batcher_size_hint = batcher.size_hint();

            assert_eq!(batcher_size_hint, (0, stream_size_hint.1));
        }
    }

    proptest! {
        #[test]
        fn batch_item_size_leq_limit(stream: Vec<u64>,
                                     item_limit in 1..u16::MAX,
                                     allocation_limit in 8..128,
                                     partitioner in arb_partitioner(),
                                     timer in arb_timer()) {
            // Asserts that for every received batch the size is always less
            // than the expected limit.
            let noop_waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&noop_waker);

            let mut stream = stream::iter(stream.into_iter().map(TestItem));
            let item_limit = NonZeroUsize::new(item_limit as usize).unwrap();
            let allocation_limit = NonZeroUsize::new(allocation_limit as usize).unwrap();
            let batch_settings = BatcherSettings::new(Duration::from_secs(1), allocation_limit, item_limit);
            let mut batcher = PartitionedBatcher::with_timer(&mut stream, partitioner,
                                                  timer, move |_: &u8| batch_settings.as_byte_size_config::<TestItem>());
            let mut batcher = Pin::new(&mut batcher);

            loop {
                match batcher.as_mut().poll_next(&mut cx) {
                    Poll::Pending => {}
                    Poll::Ready(None) => {
                        break;
                    }
                    Poll::Ready(Some(Err(error))) => match error {},
                    Poll::Ready(Some(Ok((_, batch)))) => {
                        debug_assert!(
                            batch.len() <= item_limit.get(),
                            "{} < {}",
                            batch.len(),
                            item_limit.get()
                        );
                    }
                }
            }
        }
    }

    /// Separates a stream into partitions
    ///
    /// This function separates a stream into partitions, preserving the order
    /// of the items in reverse. This allows for efficient popping to compare
    /// ordering of receipt.
    fn separate_partitions(
        stream: Vec<u64>,
        partitioner: &TestPartitioner,
    ) -> HashMap<u8, Vec<u64>> {
        let mut map = stream
            .into_iter()
            .map(|item| {
                let PartitionDecision::Route(key) = partitioner.partition(&TestItem(item)).unwrap()
                else {
                    unreachable!("the test partitioner always routes")
                };
                (key, item)
            })
            .fold(
                HashMap::default(),
                |mut acc: HashMap<u8, Vec<u64>>, (key, item)| {
                    let arr: &mut Vec<u64> = acc.entry(key).or_default();
                    arr.push(item);
                    acc
                },
            );
        for part in map.values_mut() {
            part.reverse();
        }
        map
    }

    proptest! {
        #[test]
        fn batch_does_not_reorder(stream: Vec<u64>,
                                  item_limit in 1..u16::MAX,
                                  allocation_limit in 8..128,
                                  partitioner in arb_partitioner(),
                                  timer in arb_timer()) {
            // Asserts that for every received batch received the elements in
            // the batch are not reordered within a batch. No claim is made on
            // when batches themselves will issue, batch sizes etc.
            let noop_waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&noop_waker);

            let mut partitions = separate_partitions(stream.clone(), &partitioner);

            let mut stream = stream::iter(stream.into_iter().map(TestItem));
            let item_limit = NonZeroUsize::new(item_limit as usize).unwrap();
            let allocation_limit = NonZeroUsize::new(allocation_limit as usize).unwrap();
            let batch_settings = BatcherSettings::new(Duration::from_secs(1), allocation_limit, item_limit);
            let mut batcher = PartitionedBatcher::with_timer(&mut stream, partitioner,
                                                  timer, move |_: &u8| batch_settings.as_byte_size_config::<TestItem>());
            let mut batcher = Pin::new(&mut batcher);

            loop {
                match batcher.as_mut().poll_next(&mut cx) {
                    Poll::Pending => {}
                    Poll::Ready(None) => {
                        break;
                    }
                    Poll::Ready(Some(Err(error))) => match error {},
                    Poll::Ready(Some(Ok((key, actual_batch)))) => {
                        let expected_partition = partitions
                            .get_mut(&key)
                            .expect("impossible situation");

                        for item in actual_batch {
                            assert_eq!(item.0, expected_partition.pop().unwrap());
                        }
                    }
                }
            }
            for v in partitions.values() {
                assert_eq!(v.as_slice(), &[] as &[u64]);
            }
        }
    }

    proptest! {
        #[test]
        fn batch_does_not_lose_items(stream: Vec<u64>,
                                     item_limit in 1..u16::MAX,
                                     allocation_limit in 8..128,
                                     partitioner in arb_partitioner(),
                                     timer in arb_timer()) {
            // Asserts that for every received batch the sum of all batch sizes
            // equals the number of stream elements.
            let noop_waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&noop_waker);

            let total_items = stream.len();
            let mut stream = stream::iter(stream.into_iter().map(TestItem));
            let item_limit = NonZeroUsize::new(item_limit as usize).unwrap();
            let allocation_limit = NonZeroUsize::new(allocation_limit as usize).unwrap();
            let batch_settings = BatcherSettings::new(Duration::from_secs(1), allocation_limit, item_limit);
            let mut batcher = PartitionedBatcher::with_timer(&mut stream, partitioner,
                                                  timer, move |_: &u8| batch_settings.as_byte_size_config::<TestItem>());
            let mut batcher = Pin::new(&mut batcher);

            let mut observed_items = 0;
            loop {
                match batcher.as_mut().poll_next(&mut cx) {
                    Poll::Pending => {}
                    Poll::Ready(None) => {
                        // inner stream has shut down, ensure we passed every
                        // item through the batch
                        assert_eq!(observed_items, total_items);
                        break;
                    }
                    Poll::Ready(Some(Err(error))) => match error {},
                    Poll::Ready(Some(Ok((_, batch)))) => {
                        observed_items += batch.len();
                        assert!(observed_items <= total_items);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn signals_partition_failures_and_continues_routing() {
        struct EventPartitioner;

        impl Partitioner for EventPartitioner {
            type Item = Event;
            type Key = Option<usize>;
            type Error = io::Error;

            fn partition(
                &self,
                event: &Event,
            ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
                match event.as_log().value().to_string_lossy().as_ref() {
                    "reject" => Err(PreparationError::Permanent(io::Error::other("rejected"))),
                    "retry" => Err(PreparationError::Transient(io::Error::other("transient"))),
                    "discard" => Ok(PartitionDecision::Discard),
                    _ => Ok(PartitionDecision::Route(None)),
                }
            }
        }

        let event = |message| {
            let (notifier, receiver) = BatchNotifier::new_with_receiver();
            (
                Event::Log(LogEvent::from(Value::from(message)).with_batch_notifier(&notifier)),
                receiver,
            )
        };
        let (rejected, rejected_status) = event("reject");
        let (transient, transient_status) = event("retry");
        let (discarded, discarded_status) = event("discard");
        let (routed, mut routed_status) = event("route");
        let settings = BatcherSettings {
            timeout: Duration::from_secs(1),
            size_limit: usize::MAX,
            item_limit: 16,
        };
        let input = stream::iter([rejected, transient, discarded, routed]);
        let mut batches =
            PartitionedBatcher::new(input, EventPartitioner, settings.timeout, |_| {
                settings.as_byte_size_config()
            });

        assert_eq!(
            batches.next().await.unwrap().unwrap_err().to_string(),
            "rejected"
        );
        assert_eq!(rejected_status.await, BatchStatus::Rejected);
        assert_eq!(
            batches.next().await.unwrap().unwrap_err().to_string(),
            "transient"
        );
        assert_eq!(transient_status.await, BatchStatus::Errored);
        let (key, events) = batches.next().await.unwrap().unwrap();
        assert_eq!(key, None);
        assert_eq!(events.len(), 1);
        assert_eq!(discarded_status.await, BatchStatus::Delivered);
        assert_eq!(
            routed_status.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        drop(events);
        assert_eq!(routed_status.await, BatchStatus::Delivered);
        assert!(batches.next().await.is_none());
    }

    /// Under sustained input the stream never returns `Pending`: a partition that gets few items
    /// must still have its batch flushed once it expires.
    #[tokio::test(start_paused = true)]
    async fn expires_batches_while_input_stays_ready() {
        let timeout = Duration::from_secs(1);
        let settings = BatcherSettings::new(
            timeout,
            NonZeroUsize::new(usize::MAX).unwrap(),
            NonZeroUsize::new(100).unwrap(),
        );
        // One item for the cold key 1, then items for the hot key 0, all always ready.
        let input = stream::iter(std::iter::once(1).chain(std::iter::repeat(0)).map(TestItem));
        let partitioner = TestPartitioner {
            key_space: NonZeroU8::new(2).unwrap(),
        };
        let mut batcher = PartitionedBatcher::new(input, partitioner, timeout, move |_: &u8| {
            settings.as_byte_size_config()
        });

        let (key, batch) = batcher.next().await.unwrap().unwrap();
        assert_eq!((key, batch.len()), (0, 100));

        // The cold batch comes out once expired, before any more hot batches.
        advance(timeout).await;
        let (key, batch) = batcher.next().await.unwrap().unwrap();
        assert_eq!((key, batch.len()), (1, 1));
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn flush_count(reason: &str) -> u64 {
        vector_core::metrics::Controller::get()
            .unwrap()
            .capture_metrics()
            .into_iter()
            .find(|metric| {
                metric.name() == "component_batch_flushes_total"
                    && metric.tag_value("reason").as_deref() == Some(reason)
            })
            .map_or(0, |metric| match metric.value() {
                vector_core::event::MetricValue::Counter { value } => *value as u64,
                value => panic!("expected a counter, got {value:?}"),
            })
    }

    #[tokio::test(start_paused = true)]
    async fn counts_flush_reasons() {
        vector_core::metrics::init_test();

        let timeout = Duration::from_secs(1);
        let settings = BatcherSettings::new(
            timeout,
            NonZeroUsize::new(5).unwrap(),
            NonZeroUsize::new(10).unwrap(),
        );
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let partitioner = TestPartitioner {
            key_space: NonZeroU8::new(2).unwrap(),
        };
        let mut batcher = PartitionedBatcher::new(rx, partitioner, timeout, move |_: &u8| {
            settings.as_item_size_config(|item: &TestItem| usize::try_from(item.0).unwrap())
        });

        // Overflow (!fits) flushes [2], and pushing 6 fills the new batch (is_batch_full).
        tx.unbounded_send(TestItem(2)).unwrap();
        tx.unbounded_send(TestItem(6)).unwrap();
        let mut got = vec![
            batcher.next().await.unwrap().unwrap(),
            batcher.next().await.unwrap().unwrap(),
        ];
        got.sort_by_key(|(_, b)| b[0].0);
        assert_eq!(got, vec![(0, vec![TestItem(2)]), (0, vec![TestItem(6)])]);
        assert_eq!(flush_count("size"), 2);

        // Early timeout path: key 1 expires while new input for key 0 is ready.
        tx.unbounded_send(TestItem(1)).unwrap();
        assert!(futures::poll!(batcher.next()).is_pending());
        advance(timeout).await;
        tx.unbounded_send(TestItem(2)).unwrap();
        assert_eq!(
            batcher.next().await.unwrap().unwrap(),
            (1, vec![TestItem(1)])
        );
        assert_eq!(flush_count("timeout"), 1);

        // Shutdown path: remaining batch (key 0) flushes when input ends.
        drop(tx);
        assert_eq!(
            batcher.next().await.unwrap().unwrap(),
            (0, vec![TestItem(2)])
        );
        assert!(batcher.next().await.is_none());
        assert_eq!(flush_count("shutdown"), 1);

        // Poll::Pending timeout path: TestTimer pops from the end, so the top-of-poll_next
        // check returns None and the input-Pending check expires key 0.
        let (tx, rx) = futures::channel::mpsc::unbounded();
        tx.unbounded_send(TestItem(2)).unwrap();
        let partitioner = TestPartitioner {
            key_space: NonZeroU8::new(2).unwrap(),
        };
        let timer = TestTimer::new(vec![Poll::Ready(Some(0)), Poll::Ready(None)]);
        let mut batcher = PartitionedBatcher::with_timer(rx, partitioner, timer, move |_: &u8| {
            settings.as_item_size_config(|item: &TestItem| usize::try_from(item.0).unwrap())
        });
        assert_eq!(
            futures::poll!(batcher.next()),
            Poll::Ready(Some(Ok((0, vec![TestItem(2)]))))
        );
        assert_eq!(flush_count("timeout"), 2);
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn expiration_queue_impl_keyed_timer() {
        // Asserts that ExpirationQueue properly implements KeyedTimer. We are
        // primarily concerned with whether expiration is properly observed.
        let timeout = Duration::from_millis(100); // 1/10 of a second, an
        // eternity

        let mut expiration_queue: ExpirationQueue<u8> = ExpirationQueue::new(timeout);

        // If the queue is empty assert that when we poll for expired entries
        // nothing comes back.
        assert_eq!(0, expiration_queue.len());
        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Ready(None));

        // Insert an item key into the queue. Assert that the size of the queue
        // has grown, assert that the queue still does not believe the item has expired, and _then_
        // advance time enough to allow it to expire, and assert that it has.
        expiration_queue.insert(128);
        assert_eq!(1, expiration_queue.len());

        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Pending);

        advance(timeout + Duration::from_nanos(1)).await;
        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Ready(Some(128)));
        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Ready(None));

        // Now we poll assured that the queue has emptied out again.
        assert_eq!(0, expiration_queue.len());
        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Ready(None));

        // Finally, blitz a handful of items into the queue, assert its size,
        // clear the queue and assert it as being empty.
        expiration_queue.insert(128);
        expiration_queue.insert(64);
        expiration_queue.insert(32);
        assert_eq!(3, expiration_queue.len());
        expiration_queue.clear();
        assert_eq!(0, expiration_queue.len());
        let result = single_poll(|cx| expiration_queue.poll_expired(cx));
        assert_eq!(result, Poll::Ready(None));
    }

    fn single_poll<T, F>(mut f: F) -> Poll<T>
    where
        F: FnMut(&mut Context<'_>) -> Poll<T>,
    {
        let noop_waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&noop_waker);

        f(&mut cx)
    }
}
