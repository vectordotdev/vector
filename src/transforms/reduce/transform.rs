use std::{
    collections::{HashMap, hash_map::Entry},
    hash::{BuildHasher, Hash, Hasher, RandomState},
    iter,
    num::NonZeroUsize,
    pin::Pin,
    time::{Duration, Instant},
};
use vector_lib::internal_event::emit;

use futures::{Stream, StreamExt, future, stream};
use indexmap::IndexMap;
use tokio::{sync::mpsc, task::JoinSet};
use tokio_stream::wrappers::ReceiverStream;
use vector_lib::{
    config::{LogNamespace, log_schema},
    cpu_time::SpawnTimedExt,
    partition::{PartitionDecision, Partitioner},
    sink::PreparationError,
    stream::{
        BatcherSettings, PartitionedBatcher,
        expiration_map::{Emitter, map_with_expiration},
    },
};
use vector_vrl_metrics::MetricsStorage;
use vrl::{
    path::{OwnedSegment, OwnedTargetPath, parse_target_path},
    prelude::KeyString,
};

use crate::{
    conditions::Condition,
    event::{Event, EventMetadata, LogEvent, discriminant::Discriminant},
    internal_events::{ReduceAddEventError, ReduceStaleEventFlushed},
    transforms::{
        TaskTransform,
        reduce::{
            config::ReduceConfig,
            merge_strategy::{MergeStrategy, ReduceValueMerger, get_value_merger},
        },
    },
};

#[derive(Clone, Debug)]
struct ReduceState {
    events: usize,
    fields: HashMap<OwnedTargetPath, Box<dyn ReduceValueMerger>>,
    stale_since: Instant,
    creation: Instant,
    metadata: EventMetadata,
}

fn is_covered_by_strategy(
    path: &OwnedTargetPath,
    strategies: &IndexMap<OwnedTargetPath, MergeStrategy>,
) -> bool {
    let mut current = OwnedTargetPath::event_root();
    for component in &path.path.segments {
        current.path.push_segment(component.clone());
        if strategies.contains_key(&current) {
            return true;
        }
    }
    false
}

impl ReduceState {
    fn new() -> Self {
        Self {
            events: 0,
            stale_since: Instant::now(),
            creation: Instant::now(),
            fields: HashMap::new(),
            metadata: EventMetadata::default(),
        }
    }

    fn add_event(&mut self, e: &LogEvent, strategies: &IndexMap<OwnedTargetPath, MergeStrategy>) {
        self.metadata.merge(e.metadata().clone());

        for (path, strategy) in strategies {
            if let Some(value) = e.get(path) {
                match self.fields.entry(path.clone()) {
                    Entry::Vacant(entry) => match get_value_merger(value.clone(), strategy) {
                        Ok(m) => {
                            entry.insert(m);
                        }
                        Err(error) => {
                            warn!(message = "Failed to create value merger.", %error, %path);
                        }
                    },
                    Entry::Occupied(mut entry) => {
                        if let Err(error) = entry.get_mut().add(value.clone()) {
                            warn!(message = "Failed to merge value.", %error);
                        }
                    }
                }
            }
        }

        if let Some(fields_iter) = e.all_event_fields_skip_array_elements() {
            for (path, value) in fields_iter {
                // This should not return an error, unless there is a bug in the event fields iterator.
                let parsed_path = match parse_target_path(&path) {
                    Ok(path) => path,
                    Err(error) => {
                        emit(ReduceAddEventError { error, path });
                        continue;
                    }
                };
                if is_covered_by_strategy(&parsed_path, strategies) {
                    continue;
                }

                match self.fields.entry(parsed_path) {
                    Entry::Vacant(entry) => {
                        entry.insert(value.clone().into());
                    }
                    Entry::Occupied(mut entry) => {
                        if let Err(error) = entry.get_mut().add(value.clone()) {
                            warn!(message = "Failed to merge value.", %error);
                        }
                    }
                }
            }
        }
        // else the event root is not an object (see https://github.com/vectordotdev/vector/issues/18219)

        self.events += 1;
        self.stale_since = Instant::now();
    }

    fn flush(mut self) -> LogEvent {
        let mut event = LogEvent::new_with_metadata(self.metadata);
        for (path, v) in self.fields.drain() {
            if let Err(error) = v.insert_into(&path, &mut event) {
                warn!(message = "Failed to merge values for field.", %error);
            }
        }
        self.events = 0;
        event
    }
}

#[derive(Clone, Debug)]
pub struct Reduce {
    expire_after: Duration,
    flush_period: Duration,
    end_every_period: Option<Duration>,
    group_by: Vec<OwnedTargetPath>,
    merge_strategies: IndexMap<OwnedTargetPath, MergeStrategy>,
    merge_states: HashMap<Discriminant, ReduceState>,
    ends_when: Option<Condition>,
    starts_when: Option<Condition>,
    max_events: Option<usize>,
}

fn parse_merge_strategies(
    strategies: &IndexMap<KeyString, MergeStrategy>,
) -> crate::Result<IndexMap<OwnedTargetPath, MergeStrategy>> {
    strategies
        .iter()
        .map(|(path, strategy)| {
            let parsed =
                parse_target_path(path).map_err(|_| format!("Could not parse path: `{path}`"))?;
            if parsed.path.segments.iter().any(OwnedSegment::is_index) {
                return Err(format!(
                    "Merge strategies with indexes are currently not supported. Path: `{path}`"
                )
                .into());
            }
            Ok((parsed, strategy.clone()))
        })
        .collect()
}

impl Reduce {
    ///
    /// # Errors
    ///
    /// Returns an error for incompatible conditions, invalid merge paths, or a condition that cannot be built.
    pub fn new(
        config: &ReduceConfig,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
        metrics_storage: &MetricsStorage,
    ) -> crate::Result<Self> {
        if config.ends_when.is_some() && config.starts_when.is_some() {
            return Err("only one of `ends_when` and `starts_when` can be provided".into());
        }

        let ends_when = config
            .ends_when
            .as_ref()
            .map(|c| c.build(enrichment_tables, metrics_storage))
            .transpose()?;
        let starts_when = config
            .starts_when
            .as_ref()
            .map(|c| c.build(enrichment_tables, metrics_storage))
            .transpose()?;
        let group_by = config
            .group_by
            .iter()
            .filter_map(|field| parse_target_path(field).ok())
            .collect();
        let max_events = config.max_events.map(std::convert::Into::into);

        Ok(Reduce {
            expire_after: config.expire_after_ms,
            flush_period: config.flush_period_ms,
            end_every_period: config.end_every_period_ms,
            group_by,
            merge_strategies: parse_merge_strategies(&config.merge_strategies)?,
            merge_states: HashMap::new(),
            ends_when,
            starts_when,
            max_events,
        })
    }

    /// Whether at least one `group_by` path parsed. Without one, every event is in the same group.
    pub(crate) const fn has_group_by(&self) -> bool {
        !self.group_by.is_empty()
    }

    // TODO: Once #18219 is done, remove this: it only mirrors how a VRL condition rebuilds a
    // legacy scalar log as `{message: root}`, so the router picks the same shard as one task would.
    fn rebuilds_scalars(&self) -> bool {
        [&self.starts_when, &self.ends_when]
            .into_iter()
            .flatten()
            .any(|condition| matches!(condition, Condition::Vrl(_)))
    }

    fn flush_into(&mut self, emitter: &mut Emitter<Event>) {
        let mut flush_discriminants = Vec::new();
        let now = Instant::now();
        for (k, t) in &self.merge_states {
            if let Some(period) = self.end_every_period
                && (now - t.creation) >= period
            {
                flush_discriminants.push(k.clone());
            }

            if (now - t.stale_since) >= self.expire_after {
                flush_discriminants.push(k.clone());
            }
        }
        for k in &flush_discriminants {
            if let Some(t) = self.merge_states.remove(k) {
                emit(ReduceStaleEventFlushed);
                emitter.emit(Event::from(t.flush()));
            }
        }
    }

    fn flush_all_into(&mut self, emitter: &mut Emitter<Event>) {
        self.merge_states
            .drain()
            .for_each(|(_, s)| emitter.emit(Event::from(s.flush())));
    }

    fn push_or_new_reduce_state(&mut self, event: &LogEvent, discriminant: Discriminant) {
        match self.merge_states.entry(discriminant) {
            Entry::Vacant(entry) => {
                let mut state = ReduceState::new();
                state.add_event(event, &self.merge_strategies);
                entry.insert(state);
            }
            Entry::Occupied(mut entry) => {
                entry.get_mut().add_event(event, &self.merge_strategies);
            }
        }
    }

    pub fn transform_one(&mut self, emitter: &mut Emitter<Event>, event: Event) {
        let (starts_here, event) = match &self.starts_when {
            Some(condition) => condition.check(event),
            None => (false, event),
        };

        let (mut ends_here, event) = match &self.ends_when {
            Some(condition) => condition.check(event),
            None => (false, event),
        };

        let event = event.into_log();
        let discriminant = Discriminant::from_log_event(&event, &self.group_by);

        if let Some(max_events) = self.max_events {
            if max_events == 1 {
                ends_here = true;
            } else if let Some(entry) = self.merge_states.get(&discriminant) {
                // The current event will finish this set
                if entry.events + 1 == max_events {
                    ends_here = true;
                }
            }
        }

        if starts_here {
            if let Some(state) = self.merge_states.remove(&discriminant) {
                emitter.emit(state.flush().into());
            }

            self.push_or_new_reduce_state(&event, discriminant);
        } else if ends_here {
            emitter.emit({
                let mut state = self
                    .merge_states
                    .remove(&discriminant)
                    .unwrap_or_else(ReduceState::new);
                state.add_event(&event, &self.merge_strategies);
                state.flush().into()
            });
        } else {
            self.push_or_new_reduce_state(&event, discriminant);
        }
    }
}

impl TaskTransform<Event> for Reduce {
    fn transform(
        self: Box<Self>,
        input_rx: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>>
    where
        Self: 'static,
    {
        let transform_fn = move |me: &mut Box<Reduce>, event, emitter: &mut Emitter<Event>| {
            me.transform_one(emitter, event);
        };

        construct_output_stream(self, input_rx, transform_fn)
    }
}

pub fn construct_output_stream(
    reduce: Box<Reduce>,
    input_rx: Pin<Box<dyn Stream<Item = Event> + Send>>,
    mut transform_fn: impl FnMut(&mut Box<Reduce>, Event, &mut Emitter<Event>) + Send + Sync + 'static,
) -> Pin<Box<dyn Stream<Item = Event> + Send>>
where
    Reduce: 'static,
{
    let flush_period = reduce.flush_period;
    Box::pin(map_with_expiration(
        reduce,
        input_rx,
        flush_period,
        move |me, event, emitter| {
            transform_fn(me, event, emitter);
        },
        |me, emitter| {
            me.flush_into(emitter);
        },
        |me, emitter| {
            me.flush_all_into(emitter);
        },
    ))
}

/// The most shards a [`ShardedReduce`] should run.
///
/// From the reduce concurrency benchmarks, the worst case for a cap: with very few keys per CPU,
/// the best shard count is 8 x CPUs, and throughput still rose at 64 shards on 8 CPUs, the most
/// run. 128 allows 8 x CPUs up to 16 CPUs, past the 12 measured. Beyond it, extra shards only
/// add tasks, queues and CPU.
pub const MAX_SHARDS: usize = 128;

// How many batches can wait in one shard's queue before the router has to wait.
const SHARD_QUEUE_BATCHES: usize = 4;

/// Maximum number of events in a batch sent from the router to a shard, or from a shard to the
/// output. It bounds each shard queue to `SHARD_QUEUE_BATCHES * BATCH_EVENTS` events.
const BATCH_EVENTS: NonZeroUsize = NonZeroUsize::new(100).unwrap();

/// The longest the router keeps an event in a partial batch before sending it to its shard.
///
/// A shard's batch leaves as soon as it holds `BATCH_EVENTS` events; this only bounds the wait
/// at low throughput, or for the shards that get few events, such as next to a hot key.
const MAX_BATCH_DELAY: Duration = Duration::from_millis(5);

/// Below this `expire_after_ms` or `end_every_period_ms`, the router sends the ready events right
/// away instead of batching them: waiting up to `MAX_BATCH_DELAY` in a partial batch could split a
/// group whose events arrive just within the window. For example, with a 5 ms `MAX_BATCH_DELAY`
/// and `expire_after_ms: 5`, a group's first event can reach its shard at once in a full batch,
/// and its next event, 4 ms later, wait 5 ms in a partial batch: the shard sees them 9 ms apart
/// and expires the group in between.
///
/// It is 20 × `MAX_BATCH_DELAY`, so that in any batched window the wait in a partial batch is at
/// most 5% of the window.
const MIN_BATCHED_WINDOW: Duration = MAX_BATCH_DELAY.saturating_mul(20);

#[derive(Debug)]
pub struct ShardedReduce {
    reduce: Reduce,
    shards: NonZeroUsize,
}

impl ShardedReduce {
    pub const fn new(reduce: Reduce, shards: NonZeroUsize) -> Self {
        Self { reduce, shards }
    }
}

impl TaskTransform<Event> for ShardedReduce {
    fn transform(
        self: Box<Self>,
        input_rx: Pin<Box<dyn Stream<Item = Event> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Event> + Send>>
    where
        Self: 'static,
    {
        let mut tasks = JoinSet::new();

        // All shards send into one shared output channel, with room for one batch per shard to
        // absorb bursts.
        let (output_tx, output_rx) = mpsc::channel(self.shards.get());

        let shards_senders = iter::repeat_with(|| {
            let (shard_tx, shard_rx) = mpsc::channel::<Vec<Event>>(SHARD_QUEUE_BATCHES);
            tasks.spawn_timed(run_shard(
                Box::new(self.reduce.clone()),
                shard_rx,
                output_tx.clone(),
            ));
            shard_tx
        })
        .take(self.shards.get())
        .collect();

        drop(output_tx);

        let partitioner = ShardPartitioner {
            hasher: RandomState::new(),
            rebuilds_scalars: self.reduce.rebuilds_scalars(),
            group_by: self.reduce.group_by,
            shards: self.shards.get(),
        };
        if [Some(self.reduce.expire_after), self.reduce.end_every_period]
            .into_iter()
            .flatten()
            .any(|window| window < MIN_BATCHED_WINDOW)
        {
            tasks.spawn_timed(route_unbatched(partitioner, shards_senders, input_rx));
        } else {
            tasks.spawn_timed(route_batched(partitioner, shards_senders, input_rx));
        }

        stream::select(
            ReceiverStream::new(output_rx),
            stream::once(tasks.join_all()).filter_map(|_| future::ready(None)),
        )
        .flat_map(stream::iter)
        .boxed()
    }
}

async fn run_shard(
    reduce: Box<Reduce>,
    rx: mpsc::Receiver<Vec<Event>>,
    sender: mpsc::Sender<Vec<Event>>,
) {
    let events = ReceiverStream::new(rx).flat_map(stream::iter).boxed();

    let mut reduced = reduce.transform(events).ready_chunks(BATCH_EVENTS.get());

    while let Some(batch) = reduced.next().await {
        // Fails only if the topology dropped the output stream. A normal shutdown ends the input instead.
        if sender.send(batch).await.is_err() {
            return;
        }
    }
}

async fn route_batched(
    partitioner: ShardPartitioner,
    shard_senders: Vec<mpsc::Sender<Vec<Event>>>,
    input: Pin<Box<dyn Stream<Item = Event> + Send>>,
) {
    let settings = BatcherSettings::new(MAX_BATCH_DELAY, BATCH_EVENTS, BATCH_EVENTS);
    let mut batches =
        PartitionedBatcher::new(input, partitioner, settings.timeout, move |_: &usize| {
            settings.as_item_size_config(|_: &Event| 1)
        });

    while let Some(Ok((shard, batch))) = batches.next().await {
        // Fails if the shard is gone: it panicked, or the output stream was dropped. Returning
        // only stops routing: on a panic, `join_all` resumes it in the transform, which drops the
        // `JoinSet` and aborts the other tasks.
        if shard_senders[shard].send(batch).await.is_err() {
            return;
        }
    }
}

async fn route_unbatched(
    partitioner: ShardPartitioner,
    shard_senders: Vec<mpsc::Sender<Vec<Event>>>,
    input: Pin<Box<dyn Stream<Item = Event> + Send>>,
) {
    let mut chunks = input.ready_chunks(BATCH_EVENTS.get());
    while let Some(events) = chunks.next().await {
        let mut batches = vec![Vec::new(); shard_senders.len()];
        for event in events {
            let Ok(PartitionDecision::Route(shard)) = partitioner.partition(&event) else {
                unreachable!("the shard partitioner routes every event");
            };
            batches[shard].push(event);
        }
        for (sender, batch) in shard_senders.iter().zip(batches) {
            // Fails if the shard is gone, as in `route_batched`.
            if !batch.is_empty() && sender.send(batch).await.is_err() {
                return;
            }
        }
    }
}

struct ShardPartitioner {
    hasher: RandomState,
    rebuilds_scalars: bool,
    group_by: Vec<OwnedTargetPath>,
    shards: usize,
}

impl Partitioner for ShardPartitioner {
    type Item = Event;
    type Key = usize;
    type Error = std::convert::Infallible;

    #[expect(
        clippy::cast_possible_truncation,
        reason = "deterministic: the same hash always maps to the same shard, and the low bits stay uniform"
    )]
    fn partition(
        &self,
        event: &Event,
    ) -> Result<PartitionDecision<usize>, PreparationError<Self::Error>> {
        let log = event.as_log();
        let rebuilt = (self.rebuilds_scalars
            && !log.value().is_object()
            && log.namespace() == LogNamespace::Legacy)
            .then(|| {
                let mut rebuilt = LogEvent::new_with_metadata(log.metadata().clone());
                rebuilt.maybe_insert(log_schema().message_key_target_path(), log.value().clone());
                rebuilt
            });
        let log = rebuilt.as_ref().unwrap_or(log);
        let mut state = self.hasher.build_hasher();
        self.group_by
            .iter()
            .map(|field| log.get(field))
            .for_each(|value| value.hash(&mut state));

        Ok(PartitionDecision::Route(
            (state.finish() as usize) % self.shards,
        ))
    }
}

#[cfg(test)]
mod test {
    use crate::config::TransformContext;
    use std::sync::Arc;

    use indoc::indoc;
    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use vector_lib::{enrichment::TableRegistry, lookup::owned_value_path};
    use vrl::event_path;
    use vrl::value::Kind;

    use super::*;
    use crate::{
        config::{OutputId, TransformConfig, schema, schema::Definition},
        event::{LogEvent, Value},
        test_util::components::assert_transform_compliance,
        transforms::test::create_topology,
    };

    #[tokio::test]
    async fn reduce_from_condition() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let input_definition = schema::Definition::default_legacy_namespace()
                .with_event_field(&owned_value_path!("counter"), Kind::integer(), None)
                .with_event_field(&owned_value_path!("request_id"), Kind::bytes(), None)
                .with_event_field(
                    &owned_value_path!("test_end"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_event_field(
                    &owned_value_path!("extra_field"),
                    Kind::bytes().or_undefined(),
                    None,
                );
            let schema_definitions = reduce_config
                .outputs(
                    &TransformContext::default(),
                    &[("test".into(), input_definition)],
                )
                .first()
                .unwrap()
                .schema_definitions(true)
                .clone();

            let new_schema_definition = reduce_config.outputs(
                &TransformContext::default(),
                &[(OutputId::from("in"), Definition::default_legacy_namespace())],
            )[0]
            .clone()
            .log_schema_definitions
            .get(&OutputId::from("in"))
            .unwrap()
            .clone();

            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test message 1");
            e_1.insert(event_path!("counter"), 1);
            e_1.insert(event_path!("request_id"), "1");
            let mut metadata_1 = e_1.metadata().clone();
            metadata_1.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_1.set_schema_definition(&Arc::new(new_schema_definition.clone()));

            let mut e_2 = LogEvent::from("test message 2");
            e_2.insert(event_path!("counter"), 2);
            e_2.insert(event_path!("request_id"), "2");
            let mut metadata_2 = e_2.metadata().clone();
            metadata_2.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_2.set_schema_definition(&Arc::new(new_schema_definition.clone()));

            let mut e_3 = LogEvent::from("test message 3");
            e_3.insert(event_path!("counter"), 3);
            e_3.insert(event_path!("request_id"), "1");

            let mut e_4 = LogEvent::from("test message 4");
            e_4.insert(event_path!("counter"), 4);
            e_4.insert(event_path!("request_id"), "1");
            e_4.insert(event_path!("test_end"), "yep");

            let mut e_5 = LogEvent::from("test message 5");
            e_5.insert(event_path!("counter"), 5);
            e_5.insert(event_path!("request_id"), "2");
            e_5.insert(event_path!("extra_field"), "value1");
            e_5.insert(event_path!("test_end"), "yep");

            for event in [e_1.into(), e_2.into(), e_3.into(), e_4.into(), e_5.into()] {
                tx.send(event).await.unwrap();
            }

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(output_1["message"], "test message 1".into());
            assert_eq!(output_1["counter"], Value::from(8));
            assert_eq!(output_1.metadata(), &metadata_1);
            for definition in schema_definitions.values() {
                definition.assert_valid_for_event(&output_1.clone().into());
            }

            let output_2 = out.recv().await.unwrap().into_log();
            assert_eq!(output_2["message"], "test message 2".into());
            assert_eq!(output_2["extra_field"], "value1".into());
            assert_eq!(output_2["counter"], Value::from(7));
            assert_eq!(output_2.metadata(), &metadata_2);
            for definition in schema_definitions.values() {
                definition.assert_valid_for_event(&output_2.clone().into());
            }

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn reduce_merge_strategies() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            merge_strategies:
              foo: concat
              bar: array
              baz: max
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);

            let new_schema_definition = reduce_config.outputs(
                &TransformContext::default(),
                &[(OutputId::from("in"), Definition::default_legacy_namespace())],
            )[0]
            .clone()
            .log_schema_definitions
            .get(&OutputId::from("in"))
            .unwrap()
            .clone();

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test message 1");
            e_1.insert(event_path!("foo"), "first foo");
            e_1.insert(event_path!("bar"), "first bar");
            e_1.insert(event_path!("baz"), 2);
            e_1.insert(event_path!("request_id"), "1");
            let mut metadata = e_1.metadata().clone();
            metadata.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata.set_schema_definition(&Arc::new(new_schema_definition.clone()));
            tx.send(e_1.into()).await.unwrap();

            let mut e_2 = LogEvent::from("test message 2");
            e_2.insert(event_path!("foo"), "second foo");
            e_2.insert(event_path!("bar"), 2);
            e_2.insert(event_path!("baz"), "not number");
            e_2.insert(event_path!("request_id"), "1");
            tx.send(e_2.into()).await.unwrap();

            let mut e_3 = LogEvent::from("test message 3");
            e_3.insert(event_path!("foo"), 10);
            e_3.insert(event_path!("bar"), "third bar");
            e_3.insert(event_path!("baz"), 3);
            e_3.insert(event_path!("request_id"), "1");
            e_3.insert(event_path!("test_end"), "yep");
            tx.send(e_3.into()).await.unwrap();

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(output_1["message"], "test message 1".into());
            assert_eq!(output_1["foo"], "first foo second foo".into());
            assert_eq!(
                output_1["bar"],
                Value::Array(vec!["first bar".into(), 2.into(), "third bar".into()]),
            );
            assert_eq!(output_1["baz"], 3.into());
            assert_eq!(output_1.metadata(), &metadata);

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn missing_group_by() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);
            let new_schema_definition = reduce_config.outputs(
                &TransformContext::default(),
                &[(OutputId::from("in"), Definition::default_legacy_namespace())],
            )[0]
            .clone()
            .log_schema_definitions
            .get(&OutputId::from("in"))
            .unwrap()
            .clone();

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test message 1");
            e_1.insert(event_path!("counter"), 1);
            e_1.insert(event_path!("request_id"), "1");
            let mut metadata_1 = e_1.metadata().clone();
            metadata_1.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_1.set_schema_definition(&Arc::new(new_schema_definition.clone()));
            tx.send(e_1.into()).await.unwrap();

            let mut e_2 = LogEvent::from("test message 2");
            e_2.insert(event_path!("counter"), 2);
            let mut metadata_2 = e_2.metadata().clone();
            metadata_2.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_2.set_schema_definition(&Arc::new(new_schema_definition));
            tx.send(e_2.into()).await.unwrap();

            let mut e_3 = LogEvent::from("test message 3");
            e_3.insert(event_path!("counter"), 3);
            e_3.insert(event_path!("request_id"), "1");
            tx.send(e_3.into()).await.unwrap();

            let mut e_4 = LogEvent::from("test message 4");
            e_4.insert(event_path!("counter"), 4);
            e_4.insert(event_path!("request_id"), "1");
            e_4.insert(event_path!("test_end"), "yep");
            tx.send(e_4.into()).await.unwrap();

            let mut e_5 = LogEvent::from("test message 5");
            e_5.insert(event_path!("counter"), 5);
            e_5.insert(event_path!("extra_field"), "value1");
            e_5.insert(event_path!("test_end"), "yep");
            tx.send(e_5.into()).await.unwrap();

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(output_1["message"], "test message 1".into());
            assert_eq!(output_1["counter"], Value::from(8));
            assert_eq!(output_1.metadata(), &metadata_1);

            let output_2 = out.recv().await.unwrap().into_log();
            assert_eq!(output_2["message"], "test message 2".into());
            assert_eq!(output_2["extra_field"], "value1".into());
            assert_eq!(output_2["counter"], Value::from(7));
            assert_eq!(output_2.metadata(), &metadata_2);

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn max_events_0() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - id
            merge_strategies:
              id: retain
              message: array
            max_events: 0
        "});

        match reduce_config {
            Ok(_conf) => unreachable!("max_events=0 should be rejected."),
            Err(err) => assert!(
                err.to_string()
                    .contains("invalid value: integer `0`, expected a nonzero usize")
            ),
        }
    }

    #[tokio::test]
    async fn max_events_1() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - id
            merge_strategies:
              id: retain
              message: array
            max_events: 1
        "})
        .unwrap();
        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test 1");
            e_1.insert(event_path!("id"), "1");

            let mut e_2 = LogEvent::from("test 2");
            e_2.insert(event_path!("id"), "1");

            let mut e_3 = LogEvent::from("test 3");
            e_3.insert(event_path!("id"), "1");

            for event in [e_1.into(), e_2.into(), e_3.into()] {
                tx.send(event).await.unwrap();
            }

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(output_1["message"], vec!["test 1"].into());
            let output_2 = out.recv().await.unwrap().into_log();
            assert_eq!(output_2["message"], vec!["test 2"].into());

            let output_3 = out.recv().await.unwrap().into_log();
            assert_eq!(output_3["message"], vec!["test 3"].into());

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn max_events() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - id
            merge_strategies:
              id: retain
              message: array
            max_events: 3
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test 1");
            e_1.insert(event_path!("id"), "1");

            let mut e_2 = LogEvent::from("test 2");
            e_2.insert(event_path!("id"), "1");

            let mut e_3 = LogEvent::from("test 3");
            e_3.insert(event_path!("id"), "1");

            let mut e_4 = LogEvent::from("test 4");
            e_4.insert(event_path!("id"), "1");

            let mut e_5 = LogEvent::from("test 5");
            e_5.insert(event_path!("id"), "1");

            let mut e_6 = LogEvent::from("test 6");
            e_6.insert(event_path!("id"), "1");

            for event in [
                e_1.into(),
                e_2.into(),
                e_3.into(),
                e_4.into(),
                e_5.into(),
                e_6.into(),
            ] {
                tx.send(event).await.unwrap();
            }

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(
                output_1["message"],
                vec!["test 1", "test 2", "test 3"].into()
            );

            let output_2 = out.recv().await.unwrap().into_log();
            assert_eq!(
                output_2["message"],
                vec!["test 4", "test 5", "test 6"].into()
            );

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn arrays() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            merge_strategies:
              foo: array
              bar: concat
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);

            let new_schema_definition = reduce_config.outputs(
                &TransformContext::default(),
                &[(OutputId::from("in"), Definition::default_legacy_namespace())],
            )[0]
            .clone()
            .log_schema_definitions
            .get(&OutputId::from("in"))
            .unwrap()
            .clone();

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let mut e_1 = LogEvent::from("test message 1");
            e_1.insert(event_path!("foo"), json!([1, 3]));
            e_1.insert(event_path!("bar"), json!([1, 3]));
            e_1.insert(event_path!("request_id"), "1");
            let mut metadata_1 = e_1.metadata().clone();
            metadata_1.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_1.set_schema_definition(&Arc::new(new_schema_definition.clone()));

            tx.send(e_1.into()).await.unwrap();

            let mut e_2 = LogEvent::from("test message 2");
            e_2.insert(event_path!("foo"), json!([2, 4]));
            e_2.insert(event_path!("bar"), json!([2, 4]));
            e_2.insert(event_path!("request_id"), "2");
            let mut metadata_2 = e_2.metadata().clone();
            metadata_2.set_upstream_id(Arc::new(OutputId::from("transform")));
            metadata_2.set_schema_definition(&Arc::new(new_schema_definition));
            tx.send(e_2.into()).await.unwrap();

            let mut e_3 = LogEvent::from("test message 3");
            e_3.insert(event_path!("foo"), json!([5, 7]));
            e_3.insert(event_path!("bar"), json!([5, 7]));
            e_3.insert(event_path!("request_id"), "1");
            tx.send(e_3.into()).await.unwrap();

            let mut e_4 = LogEvent::from("test message 4");
            e_4.insert(event_path!("foo"), json!("done"));
            e_4.insert(event_path!("bar"), json!("done"));
            e_4.insert(event_path!("request_id"), "1");
            e_4.insert(event_path!("test_end"), "yep");
            tx.send(e_4.into()).await.unwrap();

            let mut e_5 = LogEvent::from("test message 5");
            e_5.insert(event_path!("foo"), json!([6, 8]));
            e_5.insert(event_path!("bar"), json!([6, 8]));
            e_5.insert(event_path!("request_id"), "2");
            tx.send(e_5.into()).await.unwrap();

            let mut e_6 = LogEvent::from("test message 6");
            e_6.insert(event_path!("foo"), json!("done"));
            e_6.insert(event_path!("bar"), json!("done"));
            e_6.insert(event_path!("request_id"), "2");
            e_6.insert(event_path!("test_end"), "yep");
            tx.send(e_6.into()).await.unwrap();

            let output_1 = out.recv().await.unwrap().into_log();
            assert_eq!(output_1["foo"], json!([[1, 3], [5, 7], "done"]).into());
            assert_eq!(output_1["bar"], json!([1, 3, 5, 7, "done"]).into());
            assert_eq!(output_1.metadata(), &metadata_1);

            let output_2 = out.recv().await.unwrap().into_log();
            assert_eq!(output_2["foo"], json!([[2, 4], [6, 8], "done"]).into());
            assert_eq!(output_2["bar"], json!([2, 4, 6, 8, "done"]).into());
            assert_eq!(output_2.metadata(), &metadata_2);

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn sharded_keeps_arrival_order_within_group() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            concurrency: 4
            merge_strategies:
              foo: array
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            // 8 groups of 3 events, interleaved: the chance that they all land on the same shard
            // is 4^-7, so the test almost always spans several shards.
            let groups: i64 = 8;
            for round in 0..3 {
                for group in 0..groups {
                    let foo = round * groups + group;
                    let mut event = LogEvent::from(format!("test message {foo}"));
                    event.insert(event_path!("foo"), foo);
                    event.insert(event_path!("request_id"), group.to_string());
                    if round == 2 {
                        event.insert(event_path!("test_end"), "yep");
                    }
                    tx.send(event.into()).await.unwrap();
                }
            }

            // Groups may reach different shards, so they can come out in any order.
            let mut outputs = Vec::new();
            for _ in 0..groups {
                outputs.push(out.recv().await.unwrap().into_log());
            }
            outputs.sort_by_key(|output| output["request_id"].to_string());

            for (group, output) in (0..groups).zip(&outputs) {
                assert_eq!(output["message"], format!("test message {group}").into());
                assert_eq!(
                    output["foo"],
                    json!([group, groups + group, 2 * groups + group]).into()
                );
            }

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    /// With a timing window under `MIN_BATCHED_WINDOW`, the router sends a partial batch to its
    /// shard while the input is still open, instead of waiting for `MAX_BATCH_DELAY`.
    #[tokio::test(start_paused = true)]
    async fn sharded_short_window_sends_partial_batches() {
        for window in ["expire_after_ms: 50", "end_every_period_ms: 50"] {
            let config = serde_yaml::from_str::<ReduceConfig>(&format!(
                "group_by: [id]\nconcurrency: 2\nmax_events: 1\n{window}"
            ))
            .unwrap();
            let reduce = Reduce::new(
                &config,
                &TableRegistry::default(),
                &MetricsStorage::default(),
            )
            .unwrap();
            let (tx, rx) = mpsc::channel(1);
            let mut out = Box::new(ShardedReduce::new(reduce, config.concurrency))
                .transform(ReceiverStream::new(rx).boxed());

            let mut event = LogEvent::default();
            event.insert(event_path!("id"), 1);
            tx.send(event.into()).await.unwrap();

            // `max_events: 1` makes the shard emit the event as soon as it gets it. The paused
            // clock reaches this timeout before `MAX_BATCH_DELAY`, so a batching router misses it.
            let output = tokio::time::timeout(MAX_BATCH_DELAY / 2, out.next()).await;
            assert!(
                output.is_ok(),
                "{window}: the partial batch waited for its batch delay"
            );
        }
    }

    /// With a VRL `ends_when`, a legacy scalar log and an object log with the same message go to
    /// the same shard, as the condition rebuilds the scalar as `{message: root}` there.
    #[test]
    fn vrl_condition_routes_scalar_with_its_message() {
        let cases = [
            (
                "[message, \"%tenant\"]",
                btreemap! { "message" => "x", "done" => true },
            ),
            ("[\".\"]", btreemap! { "message" => "x" }),
        ];
        for (group_by, object) in cases {
            let config = serde_yaml::from_str::<ReduceConfig>(&format!(
                "group_by: {group_by}\nends_when:\n  type: vrl\n  source: exists(.done)"
            ))
            .unwrap();
            let reduce = Reduce::new(
                &config,
                &TableRegistry::default(),
                &MetricsStorage::default(),
            )
            .unwrap();
            let mut scalar = LogEvent::from(Value::from("x"));
            let mut object = LogEvent::from(Value::from(object));
            for log in [&mut scalar, &mut object] {
                log.insert(vrl::metadata_path!("tenant"), "a");
            }
            let (scalar, object) = (Event::from(scalar), Event::from(object));

            // Several hashers, so that a wrong key can't land on the same shard by chance.
            for _ in 0..8 {
                let partitioner = ShardPartitioner {
                    hasher: RandomState::new(),
                    rebuilds_scalars: reduce.rebuilds_scalars(),
                    group_by: reduce.group_by.clone(),
                    shards: 128,
                };
                assert_eq!(
                    partitioner.partition(&scalar).ok(),
                    partitioner.partition(&object).ok(),
                    "group_by: {group_by}"
                );
            }
        }
    }

    #[tokio::test]
    async fn sharded_flushes_every_group_on_shutdown() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - request_id
            concurrency: 4
            expire_after_ms: 600000
            merge_strategies:
              foo: array
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            // No `ends_when` and a long expiration: only the shutdown flush can emit these groups.
            let groups: i64 = 16;
            for round in 0..3 {
                for group in 0..groups {
                    let mut event = LogEvent::from("test message");
                    event.insert(event_path!("foo"), round * groups + group);
                    event.insert(event_path!("request_id"), group.to_string());
                    tx.send(event.into()).await.unwrap();
                }
            }

            // The test source keeps the reduce's input open until the topology stops, so stop it
            // while reading: the groups only come out of the shutdown flush.
            drop(tx);
            let stopping = tokio::spawn(topology.stop());

            let mut outputs = Vec::new();
            for _ in 0..groups {
                outputs.push(out.recv().await.unwrap().into_log());
            }
            outputs.sort_by_key(|output| {
                output["request_id"]
                    .to_string_lossy()
                    .parse::<i64>()
                    .unwrap()
            });

            for (group, output) in (0..groups).zip(&outputs) {
                assert_eq!(output["request_id"], group.to_string().into());
                assert_eq!(
                    output["foo"],
                    json!([group, groups + group, 2 * groups + group]).into()
                );
            }

            stopping.await.unwrap();
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn strategy_path_with_nested_fields() {
        let reduce_config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - id
            merge_strategies:
              id: discard
              message.a.b: array
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), reduce_config).await;

            let e_1 = LogEvent::from(Value::from(btreemap! {
                "id" => 777,
                "message" => btreemap! {
                    "a" => btreemap! {
                        "b" => vec![1,2],
                        "num" => 1,
                    },
                },
                "arr" => vec![btreemap! { "a" => 1 }, btreemap! { "b" => 1 }]
            }));
            let mut metadata_1 = e_1.metadata().clone();
            metadata_1.set_upstream_id(Arc::new(OutputId::from("reduce")));

            tx.send(e_1.into()).await.unwrap();

            let e_2 = LogEvent::from(Value::from(btreemap! {
                "id" => 777,
                "message" => btreemap! {
                        "a" => btreemap! {
                            "b" => vec![3,4],
                            "num" => 2,
                        },
                },
                 "arr" => vec![btreemap! { "a" => 2 }, btreemap! { "b" => 2 }],
                "test_end" => "done",
            }));
            tx.send(e_2.into()).await.unwrap();

            let mut output = out.recv().await.unwrap().into_log();

            // Remove timestamp fields which were automatically added.
            output.remove_timestamp();
            output.remove(event_path!("timestamp_end"));

            assert_eq!(
                *output.value(),
                btreemap! {
                    "id" => 777,
                    "message" => btreemap! {
                        "a" => btreemap! {
                            "b" => vec![vec![1, 2], vec![3,4]],
                            "num" => 3,
                        },
                    },
                    "arr" => vec![btreemap! { "a" => 1 }, btreemap! { "b" => 1 }],
                    "test_end" => "done",
                }
                .into()
            );

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[test]
    fn invalid_merge_strategies_containing_indexes() {
        let config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            group_by:
              - id
            merge_strategies:
              id: discard
              'nested.msg[0]': array
        "})
        .unwrap();
        let error = Reduce::new(
            &config,
            &TableRegistry::default(),
            &MetricsStorage::default(),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Merge strategies with indexes are currently not supported. Path: `nested.msg[0]`"
        );
    }

    #[test]
    fn quoted_field_strategy_applies_once() {
        let path = parse_target_path("\"a-b\"").unwrap();
        let strategies = IndexMap::from([(path.clone(), MergeStrategy::Sum)]);
        let mut state = ReduceState::new();
        for value in [1, 2] {
            let mut event = LogEvent::default();
            event.insert(&path, value);
            state.add_event(&event, &strategies);
        }
        assert_eq!(state.flush().get(&path), Some(&Value::from(3)));
    }

    #[tokio::test]
    async fn merge_objects_in_array() {
        let config = serde_yaml::from_str::<ReduceConfig>(indoc! {r#"
            group_by:
              - id
            merge_strategies:
              events: array
              '"a-b"': retain
              another: discard
            ends_when:
              type: vrl
              source: exists(.test_end)
        "#})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), config).await;

            let v_1 = Value::from(btreemap! {
                "attrs" => btreemap! {
                    "nested.msg" => "foo",
                },
                "sev" => 2,
            });
            let mut e_1 = LogEvent::from(Value::from(
                btreemap! {"id" => 777, "another" => btreemap!{ "a" => 1}},
            ));
            e_1.insert(event_path!("events"), v_1.clone());
            e_1.insert(&vrl::path::parse_target_path("\"a-b\"").unwrap(), 2);
            tx.send(e_1.into()).await.unwrap();

            let v_2 = Value::from(btreemap! {
                "attrs" => btreemap! {
                    "nested.msg" => "bar",
                },
                "sev" => 3,
            });
            let mut e_2 = LogEvent::from(Value::from(
                btreemap! {"id" => 777, "test_end" => "done", "another" => btreemap!{ "b" => 2}},
            ));
            e_2.insert(event_path!("events"), v_2.clone());
            e_2.insert(&vrl::path::parse_target_path("\"a-b\"").unwrap(), 2);
            tx.send(e_2.into()).await.unwrap();

            let output = out.recv().await.unwrap().into_log();
            let expected_value = Value::from(btreemap! {
                "id" => 1554,
                "events" => vec![v_1, v_2],
                "another" => btreemap!{ "a" => 1},
                "a-b" => 2,
                "test_end" => "done"
            });
            assert_eq!(*output.value(), expected_value);

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[tokio::test]
    async fn merged_quoted_path() {
        let config = serde_yaml::from_str::<ReduceConfig>(indoc! {"
            ends_when:
              type: vrl
              source: exists(.test_end)
        "})
        .unwrap();

        Box::pin(assert_transform_compliance(async move {
            let (tx, rx) = mpsc::channel(1);

            let (topology, mut out) = create_topology(ReceiverStream::new(rx), config).await;

            let e_1 = LogEvent::from(Value::from(btreemap! {"a b" => 1}));
            tx.send(e_1.into()).await.unwrap();

            let e_2 = LogEvent::from(Value::from(btreemap! {"a b" => 2, "test_end" => "done"}));
            tx.send(e_2.into()).await.unwrap();

            let output = out.recv().await.unwrap().into_log();
            let expected_value = Value::from(btreemap! {
                "a b" => 3,
                "test_end" => "done"
            });
            assert_eq!(*output.value(), expected_value);

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }
}
