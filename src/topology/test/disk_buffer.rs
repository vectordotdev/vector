use std::{
    cell::RefCell,
    collections::VecDeque,
    convert::Infallible,
    num::{NonZeroU64, NonZeroUsize},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures::{Stream, StreamExt as _, stream::BoxStream};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_test::{assert_pending, task::spawn};
use vector_lib::{
    buffers::{BufferConfig, BufferType, MemoryBufferSize, WhenFull},
    config::{AcknowledgementsConfig, Input},
    configurable::configurable_component,
    event::{Event, EventContainer as _, LogEvent},
    extra_context::ExtraContext,
    finalization::{EventFinalizers, EventStatus, Finalizable as _},
    lookup::event_path,
    partition::{PartitionDecision, Partitioner},
    sink::{PreparationError, StreamSink, VectorSink},
    source_sender::SourceSenderItem,
    stream::{BatcherSettings, PartitionedBatcher},
};

use super::into_message;
use crate::{
    SourceSender,
    config::{
        ComponentKey, Config, ConfigDiff, RemovedDiskBufferBehavior, Resource, SinkConfig,
        SinkContext, SinkOuter, ValidatedSink,
    },
    sinks::Healthcheck,
    test_util::{
        mock::{
            basic_sink, basic_sink_failing_healthcheck, basic_sink_with_data, basic_source,
            transforms::{NoopTransformConfig, TransformType},
        },
        start_topology,
    },
    topology::{ReloadError, RunningTopology},
};

/// Sink that batches events, holds finalizers, or gates delivery for shutdown and reload tests.
#[configurable_component(sink("test_shutdown_batcher", "Test (shutdown batcher)."))]
#[derive(Clone, Debug, Default)]
struct ShutdownSinkConfig {
    #[serde(skip)]
    sinks: Arc<Mutex<VecDeque<ShutdownSink>>>,
    #[serde(skip)]
    resources: Vec<Resource>,
}

impl ShutdownSinkConfig {
    fn single(sink: ShutdownSink) -> Self {
        Self {
            sinks: Arc::new(Mutex::new(VecDeque::from([sink]))),
            resources: Vec::new(),
        }
    }

    fn with_resource(mut self, resource: Resource) -> Self {
        self.resources.push(resource);
        self
    }
}

impl_generate_config_from_default!(ShutdownSinkConfig);

#[async_trait]
#[typetag::serde(name = "test_shutdown_batcher")]
impl SinkConfig for ShutdownSinkConfig {
    fn input(&self) -> Input {
        Input::all()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &AcknowledgementsConfig::DEFAULT
    }

    fn resources(&self) -> Vec<Resource> {
        self.resources.clone()
    }
}

#[async_trait]
impl ValidatedSink for ShutdownSinkConfig {
    type Validated = ();

    fn validate(&self) -> crate::Result<Self::Validated> {
        Ok(())
    }

    async fn build(
        &self,
        _validated: &Self::Validated,
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let sink = self.sinks.lock().unwrap().pop_front().unwrap();
        Ok((
            VectorSink::from_event_streamsink(sink),
            Box::pin(async { Ok(()) }),
        ))
    }
}

#[derive(Debug)]
enum ShutdownSink {
    Batch {
        ingested: mpsc::UnboundedSender<()>,
        output: mpsc::UnboundedSender<(String, Vec<Event>)>,
    },
    HoldFinalizers {
        finalizers: mpsc::UnboundedSender<EventFinalizers>,
        eof: oneshot::Sender<()>,
    },
    /// Signals each received message and waits on `first_gate` before acknowledging the first
    /// event; subsequent events are acknowledged immediately.
    GatedFirst {
        received: mpsc::UnboundedSender<String>,
        first_gate: Option<oneshot::Receiver<()>>,
    },
}

struct TestPartitioner;

impl Partitioner for TestPartitioner {
    type Item = Event;
    type Key = String;
    type Error = Infallible;

    fn partition(
        &self,
        item: &Self::Item,
    ) -> Result<PartitionDecision<Self::Key>, PreparationError<Self::Error>> {
        let key = item
            .as_log()
            .get(event_path!("partition"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        Ok(PartitionDecision::Route(key))
    }
}

#[async_trait]
impl StreamSink<Event> for ShutdownSink {
    async fn run(self: Box<Self>, mut input: BoxStream<'_, Event>) -> Result<(), ()> {
        match *self {
            Self::Batch { ingested, output } => {
                let settings = BatcherSettings {
                    timeout: Duration::from_mins(5),
                    size_limit: 1024 * 1024,
                    item_limit: 100,
                };
                let input = input.inspect(move |_| ingested.send(()).unwrap());
                let mut batches =
                    PartitionedBatcher::new(input, TestPartitioner, settings.timeout, move |_| {
                        settings.as_byte_size_config()
                    });
                while let Some(batch) = batches.next().await {
                    let (key, mut batch) = batch.unwrap();
                    for event in &mut batch {
                        event
                            .take_finalizers()
                            .update_status(EventStatus::Delivered);
                    }
                    output.send((key, batch)).unwrap();
                }
            }
            Self::HoldFinalizers { finalizers, eof } => {
                while let Some(mut event) = input.next().await {
                    finalizers.send(event.take_finalizers()).unwrap();
                }
                eof.send(()).unwrap();
            }
            Self::GatedFirst {
                received,
                mut first_gate,
            } => {
                while let Some(mut event) = input.next().await {
                    let message = into_message(event.clone());
                    _ = received.send(message);
                    if let Some(gate) = first_gate.take() {
                        _ = gate.await;
                    }
                    event
                        .take_finalizers()
                        .update_status(EventStatus::Delivered);
                }
            }
        }
        Ok(())
    }
}

async fn start_disk_topology(dir: &Path, sink: ShutdownSink) -> (SourceSender, RunningTopology) {
    crate::test_util::trace_init();
    let (input, source) = basic_source();
    let mut config = Config::builder();
    config.set_data_dir(dir);
    config.graceful_shutdown_duration = Some(Duration::from_secs(2));
    config.add_source("in", source);
    config.add_sink_outer("out", disk_buffered_sink("in", sink));
    let (topology, _) = start_topology(config.build().unwrap(), false).await;
    (input, topology)
}

fn disk_buffered_sink(input: &str, sink: ShutdownSink) -> SinkOuter<String> {
    sink_outer_with_buffer(
        input,
        ShutdownSinkConfig::single(sink),
        disk_buffer_config(),
    )
}

#[tokio::test]
async fn topology_disk_buffer_flushes_partial_partitions_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (ingested_tx, mut ingested) = mpsc::unbounded_channel();
    let (output, mut batches) = mpsc::unbounded_channel();
    let (mut input, topology) = start_disk_topology(
        dir.path(),
        ShutdownSink::Batch {
            ingested: ingested_tx,
            output,
        },
    )
    .await;
    let expected = [("a", "a0"), ("b", "b0"), ("a", "a1"), ("b", "b1")];
    for (partition, id) in expected {
        let mut event = LogEvent::from(id);
        event.insert(event_path!("partition"), partition);
        input.send_event(Event::Log(event)).await.unwrap();
    }
    // Every event must reach the batcher before shutdown, while both batches remain partial.
    for _ in expected {
        tokio::time::timeout(Duration::from_secs(5), ingested.recv())
            .await
            .unwrap()
            .unwrap();
    }
    assert!(batches.try_recv().is_err());
    assert!(
        tokio::time::timeout(Duration::from_secs(5), topology.stop())
            .await
            .unwrap()
    );

    let mut partitions = Vec::new();
    let mut messages = Vec::new();
    while let Some((key, batch)) = batches.recv().await {
        partitions.push(key);
        messages.extend(batch.into_iter().map(into_message));
    }
    partitions.sort();
    messages.sort();
    assert_eq!(partitions, ["a", "b"]);
    assert_eq!(messages, ["a0", "a1", "b0", "b1"]);
}

#[tokio::test]
async fn topology_disk_buffer_waits_for_acknowledgements_after_sink_returns() {
    for release_before_deadline in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (finalizers, mut held_finalizers) = mpsc::unbounded_channel();
        let (eof_tx, eof) = oneshot::channel();
        let (mut input, topology) = start_disk_topology(
            dir.path(),
            ShutdownSink::HoldFinalizers {
                finalizers,
                eof: eof_tx,
            },
        )
        .await;
        input
            .send_event(Event::Log(LogEvent::from("held")))
            .await
            .unwrap();
        let finalizers = tokio::time::timeout(Duration::from_secs(5), held_finalizers.recv())
            .await
            .unwrap()
            .unwrap();
        let mut shutdown = spawn(topology.stop());
        assert_pending!(shutdown.poll());
        tokio::time::timeout(Duration::from_secs(1), eof)
            .await
            .unwrap()
            .unwrap();
        assert_pending!(shutdown.poll());
        if release_before_deadline {
            finalizers.update_status(EventStatus::Delivered);
            drop(finalizers);
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), shutdown)
                .await
                .unwrap(),
            release_before_deadline
        );
    }
}

#[tokio::test]
async fn topology_removed_sink_behind_idle_function_transform_ends() {
    assert_removed_sink_behind_idle_transform_ends(TransformType::Function.into()).await;
}

#[tokio::test]
async fn topology_removed_sink_behind_idle_concurrent_transform_ends() {
    assert_removed_sink_behind_idle_transform_ends(
        NoopTransformConfig::from(TransformType::Function).with_concurrency(),
    )
    .await;
}

#[tokio::test]
async fn topology_removed_sink_behind_idle_task_transform_ends() {
    assert_removed_sink_behind_idle_transform_ends(TransformType::Task.into()).await;
}

/// Changes the buffer size of a disk-buffered sink fed by a transform that receives no further
/// events.
///
/// The reload can reopen the buffer only once the transform drops its paused writer.
#[tokio::test]
async fn topology_changes_disk_buffer_sink_behind_idle_function_transform() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (_input, source) = basic_source();
    let (_kept_events, kept_sink) = basic_sink(16);
    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.add_source("in", source);
    base.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    base.add_sink("kept", &["transform"], kept_sink);
    let held = HeldShutdownChannels::default();
    let with_sink = |max_size: u64| {
        let mut config = base.clone();
        config.add_sink_outer("out", held.disk_sink("transform", max_size));
        config.build().unwrap()
    };
    let (mut topology, _) = start_topology(with_sink(268_435_488), false).await;

    timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(with_sink(536_870_976), ExtraContext::default()),
    )
    .await
    .unwrap()
    .unwrap();
    topology.stop().await;
}

/// Changes the buffer size of a disk-buffered sink fed by one output of a `route` transform while
/// the transform is blocked sending to another output.
///
/// The reload can reopen the buffer only once the idle output drops its paused writer, which it
/// must do while the other output's send is still blocked.
#[cfg(feature = "transforms-route")]
#[tokio::test]
async fn topology_changes_disk_buffer_sink_behind_route_output_while_other_output_blocked() {
    use std::num::NonZeroUsize;

    use vector_lib::buffers::MemoryBufferSize;

    use crate::transforms::route::RouteConfig;

    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (hot_events, hot_sink) = basic_sink(1);
    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.add_source("in", source);
    base.add_transform(
        "split",
        &["in"],
        serde_yaml::from_str::<RouteConfig>("route: { hot: 'true', cold: 'false' }").unwrap(),
    );
    let mut hot = SinkOuter::new(vec![String::from("split.hot")], hot_sink);
    hot.buffer = BufferConfig::Single(BufferType::Memory {
        size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
        when_full: WhenFull::Block,
    });
    base.add_sink_outer("hot", hot);
    let held = HeldShutdownChannels::default();
    let with_sink = |max_size: u64| {
        let mut config = base.clone();
        config.add_sink_outer("archive", held.disk_sink("split.cold", max_size));
        config.build().unwrap()
    };
    let (mut topology, _) = start_topology(with_sink(268_435_488), false).await;

    // `hot` is never drained, so sends eventually back up to the source once the transform is
    // blocked sending to `split.hot`. Requiring consecutive stalls keeps a briefly starved but
    // unblocked transform from ending the loop early.
    let mut stalled_sends = 0;
    while stalled_sends < 2 {
        let sent = timeout(
            Duration::from_millis(200),
            input.send_event(Event::Log(LogEvent::from("hot"))),
        )
        .await
        .is_ok();
        stalled_sends = if sent { 0 } else { stalled_sends + 1 };
    }

    timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(with_sink(536_870_976), ExtraContext::default()),
    )
    .await
    .unwrap()
    .unwrap();

    drop(input);
    tokio::spawn(hot_events.for_each(|_| async {}));
    topology.stop().await;
}

/// Holds the channels of every [`ShutdownSink::HoldFinalizers`] sink it builds, because the sink
/// fails if they are closed when its input ends.
#[derive(Default)]
struct HeldShutdownChannels(
    RefCell<
        Vec<(
            mpsc::UnboundedReceiver<EventFinalizers>,
            oneshot::Receiver<()>,
        )>,
    >,
);

impl HeldShutdownChannels {
    /// Builds a sink fed by `input` with a disk buffer of `max_size` bytes.
    fn disk_sink(&self, input: &str, max_size: u64) -> SinkOuter<String> {
        let (finalizers, finalizers_rx) = mpsc::unbounded_channel();
        let (eof, eof_rx) = oneshot::channel();
        self.0.borrow_mut().push((finalizers_rx, eof_rx));
        let mut sink = disk_buffered_sink(input, ShutdownSink::HoldFinalizers { finalizers, eof });
        sink.buffer = BufferConfig::Single(BufferType::DiskV2 {
            max_size: NonZeroU64::new(max_size).unwrap(),
            when_full: WhenFull::Block,
        });
        sink
    }
}

/// Removes a disk-buffered sink fed by a transform that receives no further events.
///
/// The sink's input ends only once the transform drops its writer, which also releases the buffer.
async fn assert_removed_sink_behind_idle_transform_ends(transform: NoopTransformConfig) {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (_input, source) = basic_source();
    let (_kept_events, kept_sink) = basic_sink(16);
    let mut without_out = Config::builder();
    without_out.set_data_dir(dir.path());
    without_out.add_source("in", source);
    without_out.add_transform("transform", &["in"], transform);
    without_out.add_sink("kept", &["transform"], kept_sink);
    let mut with_out = without_out.clone();
    let (finalizers, _held_finalizers) = mpsc::unbounded_channel();
    let (eof_tx, eof) = oneshot::channel();
    with_out.add_sink_outer(
        "out",
        disk_buffered_sink(
            "transform",
            ShutdownSink::HoldFinalizers {
                finalizers,
                eof: eof_tx,
            },
        ),
    );
    let (mut topology, _) = start_topology(with_out.build().unwrap(), false).await;

    topology
        .reload_config_and_respawn(without_out.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), eof).await.unwrap().unwrap();
    topology.stop().await;
}

fn disk_buffer_config() -> BufferConfig {
    BufferConfig::Single(BufferType::DiskV2 {
        max_size: NonZeroU64::new(268_435_488).unwrap(),
        when_full: WhenFull::Block,
    })
}

fn sink_outer_with_buffer(
    input: &str,
    config: ShutdownSinkConfig,
    buffer: BufferConfig,
) -> SinkOuter<String> {
    let mut sink = SinkOuter::new(vec![String::from(input)], config);
    sink.buffer = buffer;
    sink
}

fn spawn_reload(
    mut topology: RunningTopology,
    config: Config,
) -> tokio::task::JoinHandle<(RunningTopology, Result<ConfigDiff, ReloadError>)> {
    tokio::spawn(async move {
        let res = topology
            .reload_config_and_respawn(config, ExtraContext::default())
            .await;
        (topology, res)
    })
}

async fn recv_msg(rx: &mut mpsc::UnboundedReceiver<String>) -> String {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

/// Removes a resource-conflicting sink in the same reload that changes its upstream transform and
/// changes a sibling sink whose reused buffer is full.
///
/// The old transform stalls trying to send to the sibling's full reused buffer until `spawn_diff`,
/// so `shutdown_diff` must remove the removed sink from the transform's fanout before dropping the
/// transform's control channel.
#[tokio::test]
async fn topology_conflicting_removed_sink_behind_changed_transform_with_full_sibling_sink() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let shared_resource = Resource::SystemFdOffset(1);

    let sibling_buffer = || {
        BufferConfig::Single(BufferType::Memory {
            size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
            when_full: WhenFull::Block,
        })
    };

    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.add_source("in", source);

    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let (sibling_v1_tx, mut sibling_v1_rx) = mpsc::unbounded_channel();
    let (sibling_gate_tx, sibling_gate_rx) = oneshot::channel();
    let mut initial = base.clone();
    initial.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    initial.add_sink_outer(
        "sibling",
        sink_outer_with_buffer(
            "transform",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: sibling_v1_tx,
                first_gate: Some(sibling_gate_rx),
            }),
            sibling_buffer(),
        ),
    );
    initial.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "transform",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: received_tx,
                first_gate: Some(gate_rx),
            })
            .with_resource(shared_resource.clone()),
            disk_buffer_config(),
        ),
    );
    let (mut topology, _) = start_topology(initial.build().unwrap(), false).await;

    // Fill `sibling`'s 1-event buffer while `sibling` holds its first event in flight so
    // `transform` stalls sending to `sibling` while still holding `out`'s buffer sender.
    let mut stalled_sends = 0;
    while stalled_sends < 2 {
        let sent = timeout(
            Duration::from_millis(200),
            input.send_event(Event::Log(LogEvent::from("fill"))),
        )
        .await
        .is_ok();
        stalled_sends = if sent { 0 } else { stalled_sends + 1 };
    }
    assert_eq!(recv_msg(&mut sibling_v1_rx).await, "fill");
    assert_eq!(recv_msg(&mut received_rx).await, "fill");

    // In one reload: remove `out`, add `replacement` sharing `out`'s resource (so `shutdown_diff`
    // waits for `out` to exit), change `transform`, and change `sibling` while reusing `sibling`'s
    // full buffer.
    topology.extend_reload_set([ComponentKey::from("transform")].into_iter().collect());
    let (sibling_v2_events, sibling_v2_sink) = basic_sink_with_data(16, "v2");
    let (replacement_tx, _replacement_rx) = mpsc::unbounded_channel();
    let mut next = base;
    next.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    let mut sibling_v2 = SinkOuter::new(vec![String::from("transform")], sibling_v2_sink);
    sibling_v2.buffer = sibling_buffer();
    next.add_sink_outer("sibling", sibling_v2);
    next.add_sink_outer(
        "replacement",
        SinkOuter::new(
            vec![String::from("transform")],
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: replacement_tx,
                first_gate: None,
            })
            .with_resource(shared_resource),
        ),
    );

    let reload = spawn_reload(topology, next.build().unwrap());
    tokio::task::yield_now().await;
    gate_tx.send(()).unwrap();
    sibling_gate_tx.send(()).unwrap();
    let (topology, res) = timeout(Duration::from_secs(5), reload)
        .await
        .expect("reload must not deadlock when changed transform is blocked on sibling sink")
        .unwrap();
    res.unwrap();

    drop(input);
    tokio::spawn(sibling_v2_events.for_each(|_| async {}));
    topology.stop().await;
}

fn chained_memory_disk_buffer_config(memory_events: usize) -> BufferConfig {
    BufferConfig::Chained(vec![
        BufferType::Memory {
            size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(memory_events).unwrap()),
            when_full: WhenFull::Overflow,
        },
        BufferType::DiskV2 {
            max_size: NonZeroU64::new(268_435_488).unwrap(),
            when_full: WhenFull::Block,
        },
    ])
}

async fn send_and_await_kept(
    input: &mut SourceSender,
    kept: &mut (impl Stream<Item = SourceSenderItem> + Unpin),
    msg: &str,
) {
    input
        .send_event(Event::Log(LogEvent::from(msg)))
        .await
        .unwrap();
    let seen = timeout(Duration::from_secs(5), kept.next())
        .await
        .unwrap()
        .unwrap();
    let messages = seen
        .events
        .into_events()
        .map(into_message)
        .collect::<Vec<_>>();
    assert_eq!(messages, vec![msg]);
}

async fn recv_msgs(rx: &mut mpsc::UnboundedReceiver<String>, count: usize) -> Vec<String> {
    let mut messages = Vec::with_capacity(count);
    for _ in 0..count {
        messages.push(recv_msg(rx).await);
    }
    messages
}

/// Removes a disk-buffered sink in `stop` mode while `e0` is in flight and `remaining` are
/// buffered, verifies `expected_drained` drain before reload finishes, then immediately re-adds
/// the same component ID and verifies `expected_replayed` replay without duplicating `e0`.
async fn assert_stop_removed_sink_replays(
    buffer: BufferConfig,
    remaining: &[&str],
    expected_drained: &[&str],
    expected_replayed: &[&str],
) {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (mut kept_events, kept_sink) = basic_sink(16);

    let mut without_out = Config::builder();
    without_out.set_data_dir(dir.path());
    without_out.global.removed_disk_buffer_behavior = Some(RemovedDiskBufferBehavior::Stop);
    without_out.add_source("in", source);
    without_out.add_sink("kept", &["in"], kept_sink);

    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let mut with_out = without_out.clone();
    with_out.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "in",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: received_tx,
                first_gate: Some(gate_rx),
            }),
            buffer.clone(),
        ),
    );
    let (topology, _) = start_topology(with_out.build().unwrap(), false).await;

    // Send e0 first and wait until the sink is holding it in flight before sending `remaining`.
    send_and_await_kept(&mut input, &mut kept_events, "e0").await;
    assert_eq!(recv_msg(&mut received_rx).await, "e0");
    for msg in remaining {
        send_and_await_kept(&mut input, &mut kept_events, msg).await;
    }

    let reload = spawn_reload(topology, without_out.clone().build().unwrap());
    tokio::task::yield_now().await;
    gate_tx.send(()).unwrap();
    let (mut topology, res) = timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap();
    res.unwrap();

    let mut drained = Vec::new();
    while let Ok(msg) = received_rx.try_recv() {
        drained.push(msg);
    }
    assert_eq!(drained, expected_drained);

    // Immediately re-adding `out` with the same component ID must succeed without lock conflict
    // and replay only the unread disk records.
    let (readded_tx, mut readded_rx) = mpsc::unbounded_channel();
    let mut with_readded_out = without_out.clone();
    with_readded_out.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "in",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: readded_tx,
                first_gate: None,
            }),
            buffer,
        ),
    );
    timeout(
        Duration::from_secs(5),
        topology
            .reload_config_and_respawn(with_readded_out.build().unwrap(), ExtraContext::default()),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(
        recv_msgs(&mut readded_rx, expected_replayed.len()).await,
        expected_replayed
    );
    assert!(readded_rx.try_recv().is_err());

    drop(input);
    topology.stop().await;
}

#[tokio::test]
async fn topology_stop_removed_disk_buffer_sink_and_readd_same_id() {
    Box::pin(assert_stop_removed_sink_replays(
        disk_buffer_config(),
        &["e1", "e2"],
        &[],
        &["e1", "e2"],
    ))
    .await;
}

#[tokio::test]
async fn topology_stop_removed_chained_memory_disk_sink_drains_memory() {
    Box::pin(assert_stop_removed_sink_replays(
        chained_memory_disk_buffer_config(2),
        &["e1", "e2", "e3", "e4"],
        &["e1", "e2"],
        &["e3", "e4"],
    ))
    .await;
}

/// Removes a disk-buffered sink in `stop` mode during a reload whose healthcheck fails, and
/// verifies rollback reopens the buffer cleanly from the persisted checkpoint.
#[tokio::test]
async fn topology_stop_removed_disk_buffer_sink_rollback_reopens_buffer() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (mut kept_events, kept_sink) = basic_sink(16);

    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.healthchecks.enabled = true;
    base.healthchecks.require_healthy = true;
    base.global.removed_disk_buffer_behavior = Some(RemovedDiskBufferBehavior::Stop);
    base.add_source("in", source);
    base.add_sink("kept", &["in"], kept_sink);

    let (first_tx, mut first_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let (restored_tx, mut restored_rx) = mpsc::unbounded_channel();
    let sink_config = ShutdownSinkConfig {
        sinks: Arc::new(Mutex::new(VecDeque::from([
            ShutdownSink::GatedFirst {
                received: first_tx,
                first_gate: Some(gate_rx),
            },
            ShutdownSink::GatedFirst {
                received: restored_tx,
                first_gate: None,
            },
        ]))),
        resources: Vec::new(),
    };
    let mut initial = base.clone();
    initial.add_sink_outer(
        "out",
        sink_outer_with_buffer("in", sink_config, disk_buffer_config()),
    );
    let (topology, _) = start_topology(initial.build().unwrap(), false).await;

    for msg in ["e0", "e1"] {
        send_and_await_kept(&mut input, &mut kept_events, msg).await;
    }
    assert_eq!(recv_msg(&mut first_rx).await, "e0");

    // Reload removes `out` and adds an unhealthy sink so the reload must roll back.
    let (_bad_events, bad_sink) = basic_sink_failing_healthcheck(16);
    let mut bad_config = base.clone();
    bad_config.add_sink("unhealthy", &["in"], bad_sink);
    let reload = spawn_reload(topology, bad_config.build().unwrap());
    tokio::task::yield_now().await;
    gate_tx.send(()).unwrap();
    let (topology, res) = timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(res, Err(ReloadError::TopologyBuildFailed)));
    assert!(first_rx.try_recv().is_err());

    // The rolled-back `out` sink reopened its disk buffer and delivers only the unread `e1`.
    assert_eq!(recv_msg(&mut restored_rx).await, "e1");
    assert!(restored_rx.try_recv().is_err());

    drop(input);
    topology.stop().await;
}

/// Verifies the default `drain_in_background` behavior still detaches a removed disk-buffered
/// sink without blocking the reload and drains all buffered events asynchronously.
#[tokio::test]
async fn topology_default_removed_disk_buffer_sink_drains_in_background() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (mut kept_events, kept_sink) = basic_sink(16);

    let mut without_out = Config::builder();
    without_out.set_data_dir(dir.path());
    without_out.add_source("in", source);
    without_out.add_sink("kept", &["in"], kept_sink);

    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let mut with_out = without_out.clone();
    with_out.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "in",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: received_tx,
                first_gate: Some(gate_rx),
            }),
            disk_buffer_config(),
        ),
    );
    let (mut topology, _) = start_topology(with_out.build().unwrap(), false).await;

    for msg in ["e0", "e1"] {
        send_and_await_kept(&mut input, &mut kept_events, msg).await;
    }
    assert_eq!(recv_msg(&mut received_rx).await, "e0");

    // Reload succeeds immediately even while `out` is still blocked on `e0`.
    timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(without_out.build().unwrap(), ExtraContext::default()),
    )
    .await
    .unwrap()
    .unwrap();

    // Releasing the gate lets the detached sink finish draining `e1` in the background.
    gate_tx.send(()).unwrap();
    assert_eq!(recv_msg(&mut received_rx).await, "e1");

    drop(input);
    topology.stop().await;
}

/// Removes a disk-buffered sink that conflicts on a resource with an added sink, verifying that
/// `Stop` stops early while `DrainInBackground` drains synchronously during the reload.
async fn assert_conflicting_removed_disk_buffer_sink(behavior: RemovedDiskBufferBehavior) {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (mut kept_events, kept_sink) = basic_sink(16);
    let shared_resource = Resource::SystemFdOffset(1);

    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.global.removed_disk_buffer_behavior = Some(behavior);
    base.add_source("in", source);
    base.add_sink("kept", &["in"], kept_sink);

    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let mut initial = base.clone();
    initial.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "in",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: received_tx,
                first_gate: Some(gate_rx),
            })
            .with_resource(shared_resource.clone()),
            disk_buffer_config(),
        ),
    );
    let (topology, _) = start_topology(initial.build().unwrap(), false).await;

    for msg in ["e0", "e1"] {
        send_and_await_kept(&mut input, &mut kept_events, msg).await;
    }
    assert_eq!(recv_msg(&mut received_rx).await, "e0");

    let (replacement_tx, _replacement_rx) = mpsc::unbounded_channel();
    let mut replaced = base.clone();
    replaced.add_sink_outer(
        "replacement",
        SinkOuter::new(
            vec![String::from("in")],
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: replacement_tx,
                first_gate: None,
            })
            .with_resource(shared_resource),
        ),
    );
    let reload = spawn_reload(topology, replaced.build().unwrap());
    tokio::task::yield_now().await;
    gate_tx.send(()).unwrap();
    let (topology, res) = timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap();
    res.unwrap();

    match behavior {
        RemovedDiskBufferBehavior::Stop => assert!(received_rx.try_recv().is_err()),
        RemovedDiskBufferBehavior::DrainInBackground => {
            assert_eq!(received_rx.try_recv().unwrap(), "e1");
        }
    }

    drop(input);
    topology.stop().await;
}

#[tokio::test]
async fn topology_stop_conflicting_removed_disk_buffer_sink_stops_early() {
    Box::pin(assert_conflicting_removed_disk_buffer_sink(
        RemovedDiskBufferBehavior::Stop,
    ))
    .await;
}

#[tokio::test]
async fn topology_default_conflicting_removed_disk_buffer_sink_drains_on_reload() {
    Box::pin(assert_conflicting_removed_disk_buffer_sink(
        RemovedDiskBufferBehavior::DrainInBackground,
    ))
    .await;
}

/// Removes a chained `memory -> disk` sink in `stop` mode in the same reload that changes its
/// upstream transform and changes a sibling sink whose reused buffer is full.
#[tokio::test]
async fn topology_stop_removed_disk_buffer_sink_behind_changed_transform_with_full_sibling_sink() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();

    let sibling_buffer = || {
        BufferConfig::Single(BufferType::Memory {
            size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
            when_full: WhenFull::Block,
        })
    };

    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.global.removed_disk_buffer_behavior = Some(RemovedDiskBufferBehavior::Stop);
    base.add_source("in", source);

    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let (sibling_v1_tx, mut sibling_v1_rx) = mpsc::unbounded_channel();
    let (sibling_gate_tx, sibling_gate_rx) = oneshot::channel();
    let mut initial = base.clone();
    initial.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    initial.add_sink_outer(
        "sibling",
        sink_outer_with_buffer(
            "transform",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: sibling_v1_tx,
                first_gate: Some(sibling_gate_rx),
            }),
            sibling_buffer(),
        ),
    );
    initial.add_sink_outer(
        "out",
        sink_outer_with_buffer(
            "transform",
            ShutdownSinkConfig::single(ShutdownSink::GatedFirst {
                received: received_tx,
                first_gate: Some(gate_rx),
            }),
            chained_memory_disk_buffer_config(1),
        ),
    );
    let (mut topology, _) = start_topology(initial.build().unwrap(), false).await;

    let mut stalled_sends = 0;
    while stalled_sends < 2 {
        let sent = timeout(
            Duration::from_millis(200),
            input.send_event(Event::Log(LogEvent::from("fill"))),
        )
        .await
        .is_ok();
        stalled_sends = if sent { 0 } else { stalled_sends + 1 };
    }
    assert_eq!(recv_msg(&mut sibling_v1_rx).await, "fill");
    assert_eq!(recv_msg(&mut received_rx).await, "fill");

    topology.extend_reload_set([ComponentKey::from("transform")].into_iter().collect());
    let (sibling_v2_events, sibling_v2_sink) = basic_sink_with_data(16, "v2");
    let mut next = base;
    next.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    let mut sibling_v2 = SinkOuter::new(vec![String::from("transform")], sibling_v2_sink);
    sibling_v2.buffer = sibling_buffer();
    next.add_sink_outer("sibling", sibling_v2);

    let reload = spawn_reload(topology, next.build().unwrap());
    tokio::task::yield_now().await;
    gate_tx.send(()).unwrap();
    sibling_gate_tx.send(()).unwrap();
    let (topology, res) = timeout(Duration::from_secs(5), reload)
        .await
        .expect("reload must not deadlock when changed transform is blocked on sibling sink")
        .unwrap();
    res.unwrap();

    drop(input);
    tokio::spawn(sibling_v2_events.for_each(|_| async {}));
    topology.stop().await;
}
