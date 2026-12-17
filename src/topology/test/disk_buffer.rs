use std::{
    cell::RefCell,
    convert::Infallible,
    num::{NonZeroU64, NonZeroUsize},
    path::Path,
    pin::pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures::{Stream, StreamExt as _, stream::BoxStream};
use tempfile::TempDir;
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::timeout,
};
use tokio_test::{assert_pending, task::spawn};
use vector_lib::{
    buffers::{BufferConfig, BufferType, MemoryBufferSize, WhenFull},
    config::{AcknowledgementsConfig, Input},
    configurable::configurable_component,
    event::{Event, LogEvent},
    extra_context::ExtraContext,
    finalization::{EventFinalizers, EventStatus, Finalizable as _},
    lookup::event_path,
    partition::{PartitionDecision, Partitioner},
    sink::{PreparationError, StreamSink, VectorSink},
    stream::{BatcherSettings, PartitionedBatcher},
};

use super::{into_message, into_message_stream};
use crate::{
    SourceSender,
    config::{Config, ConfigBuilder, SinkConfig, SinkContext, SinkOuter, ValidatedSink},
    sinks::Healthcheck,
    test_util::{
        mock::{
            basic_sink, basic_sink_failing_healthcheck, basic_source,
            transforms::{NoopTransformConfig, TransformType},
        },
        start_topology,
    },
    topology::{ReloadError, RunningTopology},
};

/// Sink that batches events or holds their finalizers for shutdown tests.
#[configurable_component(sink("test_shutdown_batcher", "Test (shutdown batcher)."))]
#[derive(Clone, Debug, Default)]
struct ShutdownSinkConfig {
    #[serde(skip)]
    sink: Arc<Mutex<Option<ShutdownSink>>>,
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
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let sink = self.sink.lock().unwrap().take().unwrap();
        let sink = match sink {
            ShutdownSink::Retry {
                started,
                resume,
                detached,
            } => VectorSink::from_event_streamsink(RetrySink {
                started,
                resume,
                detached,
                input_detach: cx.input_detach,
            }),
            sink => VectorSink::from_event_streamsink(sink),
        };
        Ok((sink, Box::pin(async { Ok(()) })))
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
    /// Simulates a socket retry which drops its pending event on input detachment.
    Retry {
        started: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
        detached: oneshot::Sender<()>,
    },
    /// Reads one event per permit and forwards it, unacknowledged, to the test.
    Permits {
        permits: Arc<Semaphore>,
        output: mpsc::UnboundedSender<Event>,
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
            Self::Retry { .. } => unreachable!("retry sink is constructed separately"),
            Self::Permits { permits, output } => {
                while let Ok(permit) = permits.acquire().await {
                    permit.forget();
                    let Some(event) = input.next().await else {
                        break;
                    };
                    output.send(event).unwrap();
                }
            }
        }
        Ok(())
    }
}

struct RetrySink {
    started: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
    detached: oneshot::Sender<()>,
    input_detach: Option<stream_cancel::Tripwire>,
}

#[async_trait]
impl StreamSink<Event> for RetrySink {
    async fn run(self: Box<Self>, mut input: BoxStream<'_, Event>) -> Result<(), ()> {
        let Self {
            started,
            resume,
            detached,
            input_detach,
        } = *self;
        let mut event = input.next().await.unwrap();
        started.send(()).unwrap();
        let detach = async {
            if let Some(tripwire) = input_detach
                && tripwire.await
            {
                return;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = resume => event.take_finalizers().update_status(EventStatus::Delivered),
            () = detach => {
                detached.send(()).unwrap();
                event.take_finalizers().update_status(EventStatus::Errored);
            }
        }
        while input.next().await.is_some() {}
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

const DISK_STAGE: BufferType = BufferType::DiskV2 {
    max_size: NonZeroU64::new(268_435_488).unwrap(),
    when_full: WhenFull::Block,
};

fn disk_buffered_sink(input: &str, sink: ShutdownSink) -> SinkOuter<String> {
    let sink = Arc::new(Mutex::new(Some(sink)));
    buffered_sink(input, sink, BufferConfig::Single(DISK_STAGE))
}

/// Returns a sink built from `sink`, which building it takes.
fn buffered_sink(
    input: &str,
    sink: Arc<Mutex<Option<ShutdownSink>>>,
    buffer: BufferConfig,
) -> SinkOuter<String> {
    let mut out = SinkOuter::new(vec![String::from(input)], ShutdownSinkConfig { sink });
    out.buffer = buffer;
    out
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

/// Removes a transform together with a disk-buffered sink it feeds, while the transform is blocked
/// sending to another sink.
///
/// The sink's input ends, which releases its buffer, only if the transform's fanout drops the
/// sink's writer even though the transform itself stays blocked.
#[tokio::test]
async fn topology_removed_sink_behind_removed_transform_blocked_on_other_sink_ends() {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (kept_events, kept_sink) = basic_sink(16);
    tokio::spawn(kept_events.for_each(|_| async {}));
    let (hot_events, hot_sink) = basic_sink(1);
    let mut without_transform = Config::builder();
    without_transform.set_data_dir(dir.path());
    without_transform.add_source("in", source);
    without_transform.add_sink("kept", &["in"], kept_sink);
    let mut with_transform = without_transform.clone();
    with_transform.add_transform(
        "transform",
        &["in"],
        NoopTransformConfig::from(TransformType::Function),
    );
    let mut hot = SinkOuter::new(vec![String::from("transform")], hot_sink);
    hot.buffer = BufferConfig::Single(BufferType::Memory {
        size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
        when_full: WhenFull::Block,
    });
    with_transform.add_sink_outer("hot", hot);
    let (finalizers, held_finalizers) = mpsc::unbounded_channel();
    let (eof_tx, eof) = oneshot::channel();
    with_transform.add_sink_outer(
        "out",
        disk_buffered_sink(
            "transform",
            ShutdownSink::HoldFinalizers {
                finalizers,
                eof: eof_tx,
            },
        ),
    );
    let (mut topology, _) = start_topology(with_transform.build().unwrap(), false).await;

    // `hot` is never drained, so sends eventually back up to the source once the transform is
    // blocked sending to it. Requiring consecutive stalls keeps a briefly starved but unblocked
    // transform from ending the loop early.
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

    topology
        .reload_config_and_respawn(without_transform.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), eof).await.unwrap().unwrap();

    drop(input);
    drop(held_finalizers);
    tokio::spawn(hot_events.for_each(|_| async {}));
    topology.stop().await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_after_stopping_drain() {
    assert_readded_disk_buffer_sink_resumes(None, true).await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_after_aborting_drain() {
    assert_readded_disk_buffer_sink_resumes(None, false).await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_behind_idle_function_transform_after_stopping_drain() {
    assert_readded_disk_buffer_sink_resumes(Some(TransformType::Function.into()), true).await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_behind_idle_function_transform_after_aborting_drain() {
    assert_readded_disk_buffer_sink_resumes(Some(TransformType::Function.into()), false).await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_behind_idle_task_transform_after_stopping_drain() {
    assert_readded_disk_buffer_sink_resumes(Some(TransformType::Task.into()), true).await;
}

#[tokio::test]
async fn topology_readds_disk_buffer_sink_behind_idle_task_transform_after_aborting_drain() {
    assert_readded_disk_buffer_sink_resumes(Some(TransformType::Task.into()), false).await;
}

const BARRIER: &str = "barrier";

/// Sends `messages` followed by [`BARRIER`], and waits until another sink of the same upstream
/// receives the barrier.
///
/// The fanout sends each event only after every sink accepted the previous one, so by then all of
/// `messages` have reached every sink's buffer.
async fn send_before_barrier(
    input: &mut SourceSender,
    messages: &[String],
    other_sink_messages: impl Stream<Item = String>,
) {
    for message in messages.iter().map(String::as_str).chain([BARRIER]) {
        input
            .send_event(Event::Log(LogEvent::from(message)))
            .await
            .unwrap();
    }
    let mut other_sink_messages = pin!(other_sink_messages);
    timeout(Duration::from_secs(5), async {
        while other_sink_messages.next().await.unwrap() != BARRIER {}
    })
    .await
    .unwrap();
}

const OLD_READS: usize = 2;

/// A topology whose sink `out` was removed while its old instance was still draining the buffer.
///
/// The sink reads from the source directly, or from a transform, which receives no events after
/// the sink is removed. The old instance read [`OLD_READS`] events, which it holds in `in_flight`
/// unacknowledged, and then waits for permission to read more.
struct RemovedDrainingSink {
    topology: RunningTopology,
    without_out: ConfigBuilder,
    upstream: &'static str,
    buffer: BufferConfig,
    messages: Vec<String>,
    old_permits: Arc<Semaphore>,
    old_events: mpsc::UnboundedReceiver<Event>,
    in_flight: Vec<Event>,
    // Building `out` from its original configuration takes the sink from here.
    old_config_sink: Arc<Mutex<Option<ShutdownSink>>>,
    // These keep the source open and the buffer directory present.
    _input: SourceSender,
    _dir: TempDir,
}

impl RemovedDrainingSink {
    async fn start(transform: Option<NoopTransformConfig>, buffer: BufferConfig) -> Self {
        let mut test = Self::start_with_out(transform, buffer).await;
        test.topology
            .reload_config_and_respawn(
                test.without_out.clone().build().unwrap(),
                ExtraContext::default(),
            )
            .await
            .unwrap();
        test
    }

    /// Starts the topology before `out` is removed, once its instance has read [`OLD_READS`]
    /// events.
    async fn start_with_out(transform: Option<NoopTransformConfig>, buffer: BufferConfig) -> Self {
        crate::test_util::trace_init();
        let dir = tempfile::tempdir().unwrap();
        let (mut input, source) = basic_source();
        let (kept_events, kept_sink) = basic_sink(16);
        let mut without_out = Config::builder();
        without_out.set_data_dir(dir.path());
        without_out.graceful_shutdown_duration = Some(Duration::from_secs(1));
        without_out.add_source("in", source);
        let upstream = match transform {
            Some(transform) => {
                without_out.add_transform("transform", &["in"], transform);
                "transform"
            }
            None => "in",
        };
        without_out.add_sink("kept", &[upstream], kept_sink);

        let old_permits = Arc::new(Semaphore::new(OLD_READS));
        let (old_output, mut old_events) = mpsc::unbounded_channel();
        let old_config_sink = Arc::new(Mutex::new(Some(ShutdownSink::Permits {
            permits: Arc::clone(&old_permits),
            output: old_output,
        })));
        let old_config = with_out(
            &without_out,
            upstream,
            &buffer,
            Arc::clone(&old_config_sink),
        );
        let (topology, _) = start_topology(old_config, false).await;
        let messages = (0..5).map(|n| format!("event{n}")).collect::<Vec<_>>();
        send_before_barrier(
            &mut input,
            &messages,
            kept_events.flat_map(into_message_stream),
        )
        .await;
        let mut in_flight = Vec::new();
        for _ in 0..OLD_READS {
            in_flight.push(
                timeout(Duration::from_secs(5), old_events.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }

        Self {
            topology,
            without_out,
            upstream,
            buffer,
            messages,
            old_permits,
            old_events,
            in_flight,
            old_config_sink,
            _input: input,
            _dir: dir,
        }
    }

    /// Returns the configuration that adds `out` back, with `sink` as its new instance.
    fn readd(&self, sink: ShutdownSink) -> Config {
        let sink = Arc::new(Mutex::new(Some(sink)));
        with_out(&self.without_out, self.upstream, &self.buffer, sink)
    }
}

fn with_out(
    without_out: &ConfigBuilder,
    upstream: &str,
    buffer: &BufferConfig,
    sink: Arc<Mutex<Option<ShutdownSink>>>,
) -> Config {
    let mut config = without_out.clone();
    config.add_sink_outer("out", buffered_sink(upstream, sink, buffer.clone()));
    config.build().unwrap()
}

fn unlimited_permits_sink() -> (ShutdownSink, mpsc::UnboundedReceiver<Event>) {
    let (output, events) = mpsc::unbounded_channel();
    let sink = ShutdownSink::Permits {
        permits: Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
        output,
    };
    (sink, events)
}

/// A handoff lets a pending retry finish, or replays it if the deadline expires.
async fn assert_retry_handoff_replays_only_unfinished(release_retry: bool) {
    crate::test_util::trace_init();
    let dir = tempfile::tempdir().unwrap();
    let (mut input, source) = basic_source();
    let (kept_events, kept_sink) = basic_sink(16);
    tokio::spawn(kept_events.for_each(|_| async {}));
    let mut base = Config::builder();
    base.set_data_dir(dir.path());
    base.graceful_shutdown_duration = Some(Duration::from_millis(500));
    base.add_source("in", source);
    base.add_sink("kept", &["in"], kept_sink);
    let (started, started_rx) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    let mut resume = Some(resume);
    let (detached, mut detached_rx) = oneshot::channel();
    let mut initial = base.clone();
    initial.add_sink_outer(
        "out",
        disk_buffered_sink(
            "in",
            ShutdownSink::Retry {
                started,
                resume: resume_rx,
                detached,
            },
        ),
    );
    let (mut topology, _) = start_topology(initial.build().unwrap(), false).await;
    input
        .send_event(Event::Log(LogEvent::from("retry")))
        .await
        .unwrap();
    timeout(Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    topology
        .reload_config_and_respawn(base.clone().build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    let (new_sink, mut events) = unlimited_permits_sink();
    let received = tokio::spawn(async move {
        let mut received = Vec::new();
        while let Some(event) = events.recv().await {
            received.push(into_message(event));
        }
        received
    });
    let mut readd = base;
    readd.add_sink_outer("out", disk_buffered_sink("in", new_sink));
    let mut reload =
        spawn(topology.reload_config_and_respawn(readd.build().unwrap(), ExtraContext::default()));
    assert_pending!(reload.poll());
    if release_retry {
        tokio::select! {
            result = &mut reload => panic!("reload finished before the retry was released: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        resume.take().unwrap().send(()).unwrap();
    }
    timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !matches!(detached_rx.try_recv(), Ok(())),
        "retry was detached and discarded"
    );
    drop(resume);
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), topology.stop())
            .await
            .unwrap()
    );
    assert_eq!(
        received.await.unwrap(),
        if release_retry {
            Vec::<String>::new()
        } else {
            vec!["retry".to_owned()]
        }
    );
}

#[tokio::test]
async fn topology_handoff_finishes_retry_within_deadline() {
    Box::pin(assert_retry_handoff_replays_only_unfinished(true)).await;
}

#[tokio::test]
async fn topology_handoff_replays_retry_after_deadline() {
    Box::pin(assert_retry_handoff_replays_only_unfinished(false)).await;
}

#[tokio::test]
async fn topology_keeps_draining_removed_sink_with_memory_stage_when_readded() {
    let buffer = BufferConfig::Chained(vec![
        BufferType::Memory {
            size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(1).unwrap()),
            when_full: WhenFull::Overflow,
        },
        DISK_STAGE,
    ]);
    let mut test = Box::pin(RemovedDrainingSink::start(None, buffer)).await;
    let (new_sink, _new_events) = unlimited_permits_sink();

    // The old instance still holds the buffer, so building the new one fails once the reload's
    // wait for the buffer's lock to be released runs out.
    let reload = test
        .topology
        .reload_config_and_respawn(test.readd(new_sink), ExtraContext::default());
    assert!(matches!(
        timeout(Duration::from_secs(15), reload).await.unwrap(),
        Err(ReloadError::TopologyBuildFailed)
    ));

    // The reload did not stop the old instance, so it keeps draining the buffer.
    test.old_permits.add_permits(1);
    let event = timeout(Duration::from_secs(5), test.old_events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(test.messages.contains(&into_message(event)));
    drop(test.in_flight);
    assert!(
        timeout(Duration::from_secs(5), test.topology.stop())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn topology_shutdown_waits_for_removed_disk_buffer_sink_acknowledgements() {
    let test = Box::pin(RemovedDrainingSink::start(
        None,
        BufferConfig::Single(DISK_STAGE),
    ))
    .await;

    let mut shutdown = spawn(test.topology.stop());
    assert_pending!(shutdown.poll());
    test.old_permits.add_permits(1);
    assert_pending!(shutdown.poll());
    drop(test.in_flight);

    assert!(timeout(Duration::from_secs(5), shutdown).await.unwrap());
}

#[tokio::test]
async fn topology_rollback_restores_removed_draining_disk_buffer_sink() {
    let mut test = Box::pin(RemovedDrainingSink::start_with_out(
        None,
        BufferConfig::Single(DISK_STAGE),
    ))
    .await;

    // The reload removes `out` while it drains, then rolls back because a new sink is unhealthy.
    let mut failing = test.without_out.clone();
    failing.add_sink(
        "unhealthy",
        &[test.upstream],
        basic_sink_failing_healthcheck(1).1,
    );
    let mut failing = failing.build().unwrap();
    failing.healthchecks.require_healthy = true;
    let (restored_sink, mut restored_events) = unlimited_permits_sink();
    *test.old_config_sink.lock().unwrap() = Some(restored_sink);
    let restored_messages = tokio::spawn(async move {
        let mut messages = Vec::new();
        while let Some(event) = restored_events.recv().await {
            messages.push(into_message(event));
        }
        messages
    });
    let reload = test
        .topology
        .reload_config_and_respawn(failing, ExtraContext::default());
    assert!(matches!(
        timeout(Duration::from_secs(5), reload).await.unwrap(),
        Err(ReloadError::TopologyBuildFailed)
    ));

    drop(test.in_flight);
    assert!(
        timeout(Duration::from_secs(5), test.topology.stop())
            .await
            .unwrap()
    );
    // The restored instance reads the whole buffer again, including the events still in flight.
    let mut received = restored_messages.await.unwrap();
    // The barrier reaches the disk buffer only if the fanout sent it before the sink was removed.
    if received.last().map(String::as_str) == Some(BARRIER) {
        received.pop();
    }
    assert_eq!(received, test.messages);
}

/// Re-adds a removed disk-buffered sink while its old instance is still draining the buffer.
///
/// If `release_old_sink`, the old instance's events are acknowledged after its last read, and it
/// is allowed one more read, which ends its input. Otherwise it holds them and never reads again,
/// so it is aborted.
async fn assert_readded_disk_buffer_sink_resumes(
    transform: Option<NoopTransformConfig>,
    release_old_sink: bool,
) {
    let mut test = Box::pin(RemovedDrainingSink::start(
        transform,
        BufferConfig::Single(DISK_STAGE),
    ))
    .await;
    if release_old_sink {
        for mut event in test.in_flight.drain(..) {
            event
                .take_finalizers()
                .update_status(EventStatus::Delivered);
        }
    }

    let (new_sink, mut new_events) = unlimited_permits_sink();
    let new_config = test.readd(new_sink);
    let new_messages = tokio::spawn(async move {
        let mut messages = Vec::new();
        while let Some(event) = new_events.recv().await {
            messages.push(into_message(event));
        }
        messages
    });
    let mut reload = spawn(
        test.topology
            .reload_config_and_respawn(new_config, ExtraContext::default()),
    );
    assert_pending!(reload.poll());
    if release_old_sink {
        // Give the reload time to stop buffer reads before the sink polls its input again.
        tokio::select! {
            result = &mut reload => panic!("reload finished before the sink was released: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        test.old_permits.add_permits(1);
    }
    timeout(Duration::from_secs(5), reload)
        .await
        .unwrap()
        .unwrap();

    // Only the events still in flight at the old instance are delivered again.
    let first_redelivered = if release_old_sink { OLD_READS } else { 0 };
    drop(test.in_flight);
    assert!(
        timeout(Duration::from_secs(5), test.topology.stop())
            .await
            .unwrap()
    );
    let mut received = new_messages.await.unwrap();
    // The barrier reaches the disk buffer only if the fanout sent it before the sink was removed.
    if received.last().map(String::as_str) == Some(BARRIER) {
        received.pop();
    }
    assert_eq!(received, test.messages[first_redelivered..]);
}
