use std::{
    collections::{HashMap, HashSet},
    mem,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use futures::{Future, FutureExt, future};
use metrics::Gauge;
use snafu::Snafu;
use stream_cancel::Trigger;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Duration, Instant, interval, sleep_until, timeout_at},
};
use tracing::Instrument;
use vector_lib::{
    buffers::{
        BufferConfig,
        topology::channel::{BufferSender, DiskBufferWriters},
        wait_for_disk_buffer_lock_release,
    },
    extra_context::ExtraContext,
    gauge,
    internal_event::GaugeName,
    internal_event::emit,
    shutdown::ShutdownSignal,
    spawn_named,
    tap::topology::{TapOutput, TapResource, WatchRx, WatchTx},
    trigger::DisabledTrigger,
    utilization::UtilizationRegistry,
};

use super::{
    BuiltBuffer, TaskHandle, TaskResult,
    builder::{self, TopologyPieces, TopologyPiecesBuilder, reload_enrichment_tables},
    fanout::{ControlChannel, ControlMessage},
    handle_errors,
    orphaned_disk_buffers::{OrphanedDiskBufferScanner, referenced_disk_buffer_directories},
    retain, take_healthchecks,
    task::{Task, TaskOutput},
};
use crate::{
    config::{
        ComponentKey, Config, ConfigDiff, HealthcheckOptions, Inputs, OutputId, Resource,
        enrichment_table_sinks,
    },
    event::EventArray,
    internal_events::{
        DiskBufferDrainStop, TopologyDiskBufferDrainStopped, TopologyDiskBufferRemoved,
        TopologyDiskBufferReplacementUnreferenced,
    },
    shutdown::SourceShutdownCoordinator,
    signal::ShutdownError,
};

pub type ShutdownErrorReceiver = mpsc::UnboundedReceiver<ShutdownError>;

#[derive(Debug, Snafu)]
pub enum ReloadError {
    #[snafu(display("global options changed: {}", changed_fields.join(", ")))]
    GlobalOptionsChanged { changed_fields: Vec<String> },
    #[snafu(display("failed to compute global diff: {}", source))]
    GlobalDiffFailed { source: serde_json::Error },
    #[snafu(display("removed sinks still have disk writers: {}", sinks.join(", ")))]
    DiskBufferWritersBusy { sinks: Vec<String> },
    #[snafu(display("topology build failed"))]
    TopologyBuildFailed,
    #[snafu(display("failed to restore previous config"))]
    FailedToRestore,
}

#[allow(dead_code)]
pub struct RunningTopology {
    inputs: HashMap<ComponentKey, BufferSender<EventArray>>,
    inputs_tap_metadata: HashMap<ComponentKey, Inputs<OutputId>>,
    outputs: HashMap<OutputId, ControlChannel>,
    paused_inputs: HashSet<(OutputId, ComponentKey)>,
    outputs_tap_metadata: HashMap<ComponentKey, (&'static str, String)>,
    component_type_names: HashMap<ComponentKey, String>,
    source_tasks: HashMap<ComponentKey, TaskHandle>,
    tasks: HashMap<ComponentKey, TaskHandle>,
    shutdown_coordinator: SourceShutdownCoordinator,
    detach_triggers: HashMap<ComponentKey, DisabledTrigger>,
    handoff_triggers: HashMap<ComponentKey, DisabledTrigger>,
    pub(crate) config: Config,
    pub(crate) abort_tx: mpsc::UnboundedSender<ShutdownError>,
    watch: (WatchTx, WatchRx),
    graceful_shutdown_duration: Option<Duration>,
    utilization_registry: Option<UtilizationRegistry>,
    utilization_task: Option<TaskHandle>,
    utilization_task_shutdown_trigger: Option<Trigger>,
    metrics_task: Option<TaskHandle>,
    metrics_task_shutdown_trigger: Option<Trigger>,
    pending_reload: Option<HashSet<ComponentKey>>,
    sink_confinement_gauges: HashMap<ComponentKey, Gauge>,
    orphaned_disk_buffer_scanner: OrphanedDiskBufferScanner,
    draining_sinks: Vec<DrainingSink>,
}

/// How long a reload waits for a closed disk buffer's background tasks to release the buffer's
/// lock before opening the buffer again. They hold it only for a scan of the buffer directory.
const DISK_BUFFER_LOCK_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// A removed disk-buffered sink whose task is still draining its buffer in the background.
///
/// A helper task owns the sink's task until it finishes or is stopped, so that the sink's handles
/// to its buffer are dropped by the time the helper finishes.
struct DrainingSink {
    key: ComponentKey,
    buffer_dirs: Vec<PathBuf>,
    writers: DiskBufferWriters<EventArray>,
    stop: oneshot::Sender<Option<Instant>>,
    helper: JoinHandle<bool>,
}

impl DrainingSink {
    fn new(
        key: ComponentKey,
        mut task: TaskHandle,
        trigger: DisabledTrigger,
        buffer_dirs: Vec<PathBuf>,
        writers: DiskBufferWriters<EventArray>,
    ) -> Self {
        let (stop, stop_rx) = oneshot::channel();
        let helper_key = key.clone();
        let helper_buffer_dirs = buffer_dirs.clone();
        let helper = tokio::spawn(async move {
            tokio::select! {
                biased;
                Ok(deadline) = stop_rx => {
                    stop_draining_sink(key, task, trigger, &helper_buffer_dirs, deadline).await
                }
                result = &mut task => matches!(result, Ok(Ok(_))),
            }
        });
        Self {
            key: helper_key,
            buffer_dirs,
            writers,
            stop,
            helper,
        }
    }

    fn is_finished(&self) -> bool {
        self.helper.is_finished() && self.writers_closed()
    }

    fn writers_closed(&self) -> bool {
        self.writers.are_closed()
    }

    fn uses_any(&self, dirs: &HashSet<PathBuf>) -> bool {
        self.buffer_dirs.iter().any(|dir| dirs.contains(dir))
    }

    async fn wait_for_writers(&self) {
        while !self.writers_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stops the task and checkpoints its buffer. Keep the reader running while any writers drain.
    async fn stop(self, deadline: Option<Instant>) -> bool {
        let writers_closed = with_deadline(deadline, self.wait_for_writers())
            .await
            .is_some();
        // Even if writers outlast shutdown, the sink must still stop at the deadline.
        self.stop_reader(deadline).await && writers_closed
    }

    async fn stop_reader(self, deadline: Option<Instant>) -> bool {
        _ = self.stop.send(deadline);
        self.helper.await.unwrap_or(false)
    }
}

/// Waits briefly for the lock of each disk buffer of the given sinks.
///
/// A closed buffer's background tasks can still hold its lock for a moment, whether the buffer
/// belonged to a stopped draining sink, a changed sink, or components built by a failed reload.
async fn wait_for_disk_buffer_locks<'a>(
    config: &Config,
    sinks: impl Iterator<Item = &'a ComponentKey>,
) {
    let dirs = sinks
        .flat_map(|key| disk_buffer_directories(config, key))
        .collect::<HashSet<_>>();
    // The waits run together, so the reload waits at most one timeout in total.
    future::join_all(dirs.into_iter().map(|dir| async move {
        if !wait_for_disk_buffer_lock_release(&dir, DISK_BUFFER_LOCK_RELEASE_TIMEOUT).await {
            warn!(
                message = "Timed out waiting for a disk buffer's lock to be released.",
                buffer_dir = %dir.display(),
            );
        }
    }))
    .await;
}

async fn stop_draining_sink(
    key: ComponentKey,
    mut task: TaskHandle,
    trigger: DisabledTrigger,
    buffer_dirs: &[PathBuf],
    deadline: Option<Instant>,
) -> bool {
    info!(message = "Stopping removed sink that is still draining its disk buffer.", component_id = %key);
    trigger.into_inner().cancel();

    let stop = match with_deadline(deadline, &mut task).await {
        Some(Ok(Ok(TaskOutput::Sink(rx)))) => {
            match with_deadline(deadline, rx.into_inner().close()).await {
                Some(Ok(())) => DiskBufferDrainStop::Graceful,
                Some(Err(error)) => DiskBufferDrainStop::Failed(error),
                None => DiskBufferDrainStop::TimedOut,
            }
        }
        // The task already reported its own failure, and dropped its buffer.
        Some(_) => return false,
        None => {
            task.abort();
            // The buffer is released only once the cancelled task has been dropped.
            _ = task.await;
            DiskBufferDrainStop::TimedOut
        }
    };
    let stopped_gracefully = matches!(&stop, DiskBufferDrainStop::Graceful);
    emit(TopologyDiskBufferDrainStopped {
        component_id: &key,
        buffer_dirs,
        stop,
    });
    stopped_gracefully
}

async fn with_deadline<F: Future>(deadline: Option<Instant>, future: F) -> Option<F::Output> {
    match deadline {
        Some(deadline) => timeout_at(deadline, future).await.ok(),
        None => Some(future.await),
    }
}

type ShutdownTask = future::Shared<future::BoxFuture<'static, bool>>;

fn shutdown_deadline(
    deadline: Option<Instant>,
    mut handles: HashMap<ComponentKey, Vec<ShutdownTask>>,
) -> future::BoxFuture<'static, bool> {
    match deadline {
        Some(deadline) => async move {
            sleep_until(deadline).await;
            handles.retain(|_, tasks| {
                retain(tasks, |task| task.peek().is_none());
                !tasks.is_empty()
            });
            let components = handles
                .keys()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            error!(
                components = ?components,
                message = "Failed to gracefully shut down in time. Killing components.",
                internal_log_rate_limit = false
            );
            false
        }
        .boxed(),
        None => future::pending().boxed(),
    }
}

impl RunningTopology {
    #[must_use]
    pub fn new(config: Config, abort_tx: mpsc::UnboundedSender<ShutdownError>) -> Self {
        Self {
            inputs: HashMap::new(),
            inputs_tap_metadata: HashMap::new(),
            outputs: HashMap::new(),
            paused_inputs: HashSet::new(),
            outputs_tap_metadata: HashMap::new(),
            component_type_names: HashMap::new(),
            shutdown_coordinator: SourceShutdownCoordinator::default(),
            detach_triggers: HashMap::new(),
            handoff_triggers: HashMap::new(),
            source_tasks: HashMap::new(),
            tasks: HashMap::new(),
            abort_tx,
            watch: watch::channel(TapResource::default()),
            graceful_shutdown_duration: config.graceful_shutdown_duration,
            config,
            utilization_registry: None,
            utilization_task: None,
            utilization_task_shutdown_trigger: None,
            metrics_task: None,
            metrics_task_shutdown_trigger: None,
            pending_reload: None,
            sink_confinement_gauges: HashMap::new(),
            orphaned_disk_buffer_scanner: OrphanedDiskBufferScanner::new(),
            draining_sinks: Vec::new(),
        }
    }

    /// Gets the configuration that represents this running topology.
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Adds a set of component keys to the pending reload set if one exists. Otherwise, it
    /// initializes the pending reload set.
    pub fn extend_reload_set(&mut self, new_set: HashSet<ComponentKey>) {
        match &mut self.pending_reload {
            None => self.pending_reload = Some(new_set),
            Some(existing) => existing.extend(new_set),
        }
    }

    /// Creates a subscription to topology changes.
    ///
    /// This is used by the tap API to observe configuration changes, and re-wire tap sinks.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<TapResource> {
        self.watch.1.clone()
    }

    /// Signal that all sources in this topology are ended.
    ///
    /// The future returned by this function will finish once all the sources in
    /// this topology have finished. This allows the caller to wait for or
    /// detect that the sources in the topology are no longer
    /// producing. [`Application`][crate::app::Application], as an example, uses this as a
    /// shutdown signal.
    pub fn sources_finished(&self) -> future::BoxFuture<'static, ()> {
        self.shutdown_coordinator.shutdown_tripwire()
    }

    /// Shut down all topology components.
    ///
    /// This function sends the shutdown signal to all sources in this topology
    /// and returns a future that resolves once all components (sources,
    /// transforms, and sinks) have finished shutting down. Transforms and sinks
    /// will shut down automatically once their input tasks finish.
    ///
    /// This function takes ownership of `self`, so once it returns everything
    /// in the [`RunningTopology`] instance has been dropped except for the task
    /// handles needed to monitor shutdown. These handles are moved into the
    /// returned future. Once the returned future is dropped then everything
    /// from this `RunningTopology` instance is fully dropped.
    ///
    /// The returned future resolves to `true` if every component finished on its own before
    /// the graceful shutdown deadline, or `false` if any component had to be forcefully killed.
    pub fn stop(self) -> impl Future<Output = bool> {
        // Create handy handles collections of all tasks for the subsequent
        // operations.
        let mut wait_handles = Vec::new();
        // We need a Vec here since source components have two tasks. One for
        // pump in self.tasks, and the other for source in self.source_tasks.
        let mut check_handles = HashMap::<ComponentKey, Vec<_>>::new();

        let map_closure =
            |result: Result<TaskResult, tokio::task::JoinError>| matches!(result, Ok(Ok(_)));

        // We need to give some time to the sources to gracefully shutdown, so
        // we will merge them with other tasks.
        for (key, task) in self.tasks.into_iter().chain(self.source_tasks) {
            let task = task.map(map_closure).boxed().shared();

            wait_handles.push(task.clone());
            check_handles.entry(key).or_default().push(task);
        }

        if let Some(utilization_task) = self.utilization_task {
            wait_handles.push(utilization_task.map(map_closure).boxed().shared());
        }

        if let Some(metrics_task) = self.metrics_task {
            wait_handles.push(metrics_task.map(map_closure).boxed().shared());
        }

        // If we reach this, we will forcefully shutdown the sources. If None, we will never force shutdown.
        let deadline = self
            .graceful_shutdown_duration
            .map(|grace_period| Instant::now() + grace_period);

        let mut draining_handles = Vec::new();
        for sink in self.draining_sinks {
            let key = sink.key.clone();
            let sink = sink.stop(deadline).boxed().shared();
            draining_handles.push(sink.clone());
            wait_handles.push(sink.clone());
            check_handles.entry(key).or_default().push(sink);
        }

        let timeout = shutdown_deadline(deadline, check_handles.clone());

        // Reports in intervals which components are still running.
        let mut interval = interval(Duration::from_secs(5));
        let reporter = async move {
            loop {
                interval.tick().await;

                // Remove all tasks that have shutdown.
                check_handles.retain(|_key, handles| {
                    retain(handles, |handle| handle.peek().is_none());
                    !handles.is_empty()
                });
                let remaining_components = check_handles
                    .keys()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");

                let (deadline_passed, time_remaining) = match deadline {
                    Some(d) => match d.checked_duration_since(Instant::now()) {
                        Some(remaining) => (false, format!("{} seconds left", remaining.as_secs())),
                        None => (true, "overdue".to_string()),
                    },
                    None => (false, "no time limit".to_string()),
                };

                info!(
                    remaining_components = ?remaining_components,
                    time_remaining = ?time_remaining,
                    "Shutting down... Waiting on running components."
                );

                let all_done = check_handles.is_empty();

                if all_done {
                    info!("Shutdown reporter exiting: all components shut down.");
                    // Only the aggregate result can report success: completed components may
                    // have failed, and metrics/utilization tasks may still be running.
                    return future::pending::<bool>().await;
                } else if deadline_passed {
                    error!(remaining_components = ?remaining_components, "Shutdown reporter: deadline exceeded.");
                    break false;
                }
            }
        };

        // Finishes once all tasks have shutdown.
        let success =
            futures::future::join_all(wait_handles).map(|results| results.into_iter().all(|ok| ok));

        // Aggregate future that ends once anything detects that all tasks have shutdown.
        // Resolves to `true` only if the winning branch got there without forcing anything.
        let shutdown_complete_future = future::select_all(vec![
            timeout,
            Box::pin(reporter) as future::BoxFuture<'static, bool>,
            Box::pin(success) as future::BoxFuture<'static, bool>,
        ])
        .map(|(graceful, _index, _remaining)| graceful);

        // Now kick off the shutdown process by shutting down the sources.
        let source_shutdown_complete = self.shutdown_coordinator.shutdown_all(deadline);
        if let Some(trigger) = self.utilization_task_shutdown_trigger {
            trigger.cancel();
        }
        if let Some(trigger) = self.metrics_task_shutdown_trigger {
            trigger.cancel();
        }

        async move {
            let ((), graceful) =
                future::join(source_shutdown_complete, shutdown_complete_future).await;
            // The deadline can win the shutdown race before the draining sinks observe it.
            let stopped = future::join_all(draining_handles)
                .await
                .into_iter()
                .all(|ok| ok);
            graceful && stopped
        }
    }

    /// Attempts to load a new configuration and update this running topology.
    ///
    /// If the new configuration was valid, and all changes were able to be made -- removing of
    /// old components, changing of existing components, adding of new components -- then the
    /// applied diff is returned. It includes the components queued with `extend_reload_set`.
    ///
    /// If the new configuration is not valid, or not all of the changes in the new configuration
    /// were able to be made, then this method will attempt to undo the changes made and bring the
    /// topology back to its previous state, returning the appropriate error.
    ///
    /// If the restore also fails, `ReloadError::FailedToRestore` is returned.
    ///
    /// # Errors
    ///
    /// Returns an error if global options cannot be reloaded, building fails, or rollback fails.
    pub async fn reload_config_and_respawn(
        &mut self,
        new_config: Config,
        extra_context: ExtraContext,
    ) -> Result<ConfigDiff, ReloadError> {
        info!("Reloading running topology with new configuration.");

        if self.config.global != new_config.global {
            return match self.config.global.diff(&new_config.global) {
                Ok(changed_fields) => Err(ReloadError::GlobalOptionsChanged { changed_fields }),
                Err(source) => Err(ReloadError::GlobalDiffFailed { source }),
            };
        }

        // Calculate the change between the current configuration and the new configuration, and
        // shutdown any components that are changing so that we can reclaim their buffers before
        // spawning the new version of the component.
        //
        // We also shutdown any component that is simply being removed entirely.
        let components_to_reload = self.pending_reload.take().unwrap_or_default();
        let diff = ConfigDiff::new(&self.config, &new_config, components_to_reload);
        // This runs before anything is paused or detached so that intake keeps flowing meanwhile.
        if let Err(error) = self
            .stop_draining_sinks(&needed_disk_buffer_directories(&diff, &new_config))
            .await
        {
            self.pending_reload = Some(diff.components_to_reload);
            return Err(error);
        }
        // Added sinks' buffers are not closed by `shutdown_diff`, so this waits for them before
        // it pauses any inputs.
        let added = diff.sinks.to_add.iter();
        let added = added.chain(&diff.enrichment_tables.sinks.to_add);
        wait_for_disk_buffer_locks(&new_config, added).await;
        let (buffers, deferred_sinks) = self.shutdown_diff(&diff, &new_config).await;
        let changed = diff.sinks.to_change.iter();
        let changed = changed.chain(&diff.enrichment_tables.sinks.to_change);
        let not_reused = changed.filter(|key| !buffers.contains_key(*key));
        wait_for_disk_buffer_locks(&new_config, not_reused).await;

        // Try to build all of the new components coming from the new configuration.  If we can
        // successfully build them, we'll attempt to connect them up to the topology and spawn their
        // respective component tasks.
        if let Some(mut new_pieces) = TopologyPiecesBuilder::new(&new_config, &diff)
            .with_buffers(buffers.clone())
            .with_extra_context(extra_context.clone())
            .with_utilization_registry(self.utilization_registry.clone())
            .build_or_log_errors()
            .await
        {
            // If healthchecks are configured for any of the changing/new components, try running
            // them before moving forward with connecting and spawning.  In some cases, healthchecks
            // failing may be configured as a non-blocking issue and so we'll still continue on.
            if self
                .run_healthchecks(&diff, &mut new_pieces, new_config.healthchecks)
                .await
            {
                for key in &deferred_sinks {
                    self.remove_sink_in_background(key, &diff, &new_config);
                }
                self.connect_diff(&diff, &mut new_pieces);
                self.spawn_diff(&diff, new_pieces);
                let previous_disk_buffer_paths = referenced_disk_buffer_directories(&self.config);
                self.orphaned_disk_buffer_scanner
                    .scan(&new_config, previous_disk_buffer_paths);
                self.config = new_config;
                self.refresh_confinement_gauges();

                info!("New configuration loaded successfully.");

                return Ok(diff);
            }
        }

        // We failed to build, connect, and spawn all of the changed/new components, so we flip
        // around the configuration differential to generate all the components that we need to
        // bring back to restore the current configuration.
        warn!("Failed to completely load new configuration. Restoring old configuration.");

        let mut diff = diff.flip();
        // These sinks never stopped. Reattach rebuilt upstreams without reopening their buffers.
        diff.sinks
            .to_add
            .retain(|key| !deferred_sinks.contains(key));
        diff.enrichment_tables
            .sinks
            .to_add
            .retain(|key| !deferred_sinks.contains(key));
        self.stop_draining_sinks_for_rollback(&diff).await;
        let rebuilt = diff.sinks.changed_and_added();
        let rebuilt = rebuilt.chain(diff.enrichment_tables.sinks.changed_and_added());
        let not_reused = rebuilt.filter(|key| !buffers.contains_key(*key));
        wait_for_disk_buffer_locks(&self.config, not_reused).await;
        if let Some(mut new_pieces) = TopologyPiecesBuilder::new(&self.config, &diff)
            .with_buffers(buffers)
            .with_extra_context(extra_context.clone())
            .with_utilization_registry(self.utilization_registry.clone())
            .build_or_log_errors()
            .await
            && self
                .run_healthchecks(&diff, &mut new_pieces, self.config.healthchecks)
                .await
        {
            self.connect_diff(&diff, &mut new_pieces);
            self.spawn_diff(&diff, new_pieces);
            self.orphaned_disk_buffer_scanner
                .scan(&self.config, HashSet::new());
            // `self.config` still holds the old config on the rollback path, so
            // this restores the gauges for the re-spawned old sinks.
            self.refresh_confinement_gauges();

            info!("Old configuration restored successfully.");

            return Err(ReloadError::TopologyBuildFailed);
        }

        error!(
            message = "Failed to restore old configuration.",
            internal_log_rate_limit = false
        );

        Err(ReloadError::FailedToRestore)
    }

    async fn stop_draining_sinks_for_rollback(&mut self, diff: &ConfigDiff) {
        // Same-key replacements detach old sinks before trying the candidate. Stop their
        // readers before reopening their buffers on rollback.
        let restored_dirs = diff
            .sinks
            .to_add
            .iter()
            .chain(&diff.enrichment_tables.sinks.to_add)
            .flat_map(|key| disk_buffer_directories(&self.config, key))
            .collect();
        let busy = self.wait_for_draining_writers(&restored_dirs).await;
        if !busy.is_empty() {
            warn!(sinks = ?busy, "Stopping old disk buffer readers with writes pending to restore the previous config.");
        }
        self.stop_matching_readers(&restored_dirs).await;
    }

    /// Attempts to reload enrichment tables.
    pub(crate) async fn reload_enrichment_tables(&self) {
        reload_enrichment_tables(&self.config).await;
    }

    pub(crate) async fn run_healthchecks(
        &mut self,
        diff: &ConfigDiff,
        pieces: &mut TopologyPieces,
        options: HealthcheckOptions,
    ) -> bool {
        if options.enabled {
            let healthchecks = take_healthchecks(diff, pieces)
                .into_iter()
                .map(|(_, task)| task);
            let healthchecks = future::try_join_all(healthchecks);

            info!("Running healthchecks.");
            if options.require_healthy {
                let success = healthchecks.await;

                if success.is_ok() {
                    info!("All healthchecks passed.");
                    true
                } else {
                    error!(
                        message = "Sinks unhealthy.",
                        internal_log_rate_limit = false
                    );
                    false
                }
            } else {
                tokio::spawn(healthchecks);
                true
            }
        } else {
            true
        }
    }

    /// Stops removed sinks whose buffers are needed by the new configuration. Wait for all
    /// matching writers before stopping any reader, so a retryable reload does not discard writes.
    /// A full buffer whose old sink is stalled can require restoring its ability to read before
    /// a re-add succeeds. Stopping that reader to force the re-add would lose a pending write.
    async fn stop_draining_sinks(
        &mut self,
        needed_dirs: &HashSet<PathBuf>,
    ) -> Result<(), ReloadError> {
        let sinks = self.wait_for_draining_writers(needed_dirs).await;
        if !sinks.is_empty() {
            return Err(ReloadError::DiskBufferWritersBusy { sinks });
        }
        self.stop_matching_readers(needed_dirs).await;
        Ok(())
    }

    async fn wait_for_draining_writers(&self, needed_dirs: &HashSet<PathBuf>) -> Vec<String> {
        let writer_timeout = self
            .graceful_shutdown_duration
            .map_or(DISK_BUFFER_LOCK_RELEASE_TIMEOUT, |limit| {
                limit.min(DISK_BUFFER_LOCK_RELEASE_TIMEOUT)
            });
        let matching = || {
            self.draining_sinks
                .iter()
                .filter(|sink| sink.uses_any(needed_dirs))
        };
        if tokio::time::timeout(
            writer_timeout,
            future::join_all(matching().map(DrainingSink::wait_for_writers)),
        )
        .await
        .is_err()
        {
            let mut sinks = matching()
                .filter(|sink| !sink.writers_closed())
                .map(|sink| sink.key.to_string())
                .collect::<Vec<_>>();
            sinks.sort_unstable();
            sinks
        } else {
            Vec::new()
        }
    }

    async fn stop_matching_readers(&mut self, needed_dirs: &HashSet<PathBuf>) {
        let (stopping, draining): (Vec<_>, _) = mem::take(&mut self.draining_sinks)
            .into_iter()
            .filter(|sink| !sink.is_finished())
            .partition(|sink| sink.uses_any(needed_dirs));
        self.draining_sinks = draining;
        // Give the sink its full handoff budget after the writers have finished.
        let deadline = self
            .graceful_shutdown_duration
            .map(|limit| Instant::now() + limit);
        future::join_all(stopping.into_iter().map(|sink| sink.stop_reader(deadline))).await;
    }

    /// Shuts down any changed/removed component in the given configuration diff.
    ///
    /// If buffers for any of the changed/removed components can be recovered, they'll be returned.
    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this orchestration method is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn shutdown_diff(
        &mut self,
        diff: &ConfigDiff,
        new_config: &Config,
    ) -> (HashMap<ComponentKey, BuiltBuffer>, HashSet<ComponentKey>) {
        // Retiring producers must disconnect from sinks that need to hand off resources now.
        // After those disconnections, remove the old fanouts from the topology's control map so
        // that they retain their connections to sinks whose removal can wait until commit.
        let mut retired_outputs = Vec::new();

        // First, we shutdown any changed/removed sources. This ensures that we can allow downstream
        // components to terminate naturally by virtue of the flow of events stopping.
        if diff.sources.any_changed_or_removed()
            || diff.enrichment_tables.sources.any_changed_or_removed()
        {
            let timeout = Duration::from_secs(30);
            let mut source_shutdown_handles = Vec::new();

            let deadline = Instant::now() + timeout;
            for key in diff
                .sources
                .to_remove
                .iter()
                .chain(diff.enrichment_tables.sources.to_remove.iter())
            {
                debug!(component_id = %key, "Removing source.");

                let previous = self.tasks.remove(key).unwrap();
                drop(previous); // detach and forget

                retired_outputs.push(key);
                source_shutdown_handles
                    .push(self.shutdown_coordinator.shutdown_source(key, deadline));
            }

            for key in diff
                .sources
                .to_change
                .iter()
                .chain(diff.enrichment_tables.sources.to_change.iter())
            {
                debug!(component_id = %key, "Changing source.");

                retired_outputs.push(key);
                source_shutdown_handles
                    .push(self.shutdown_coordinator.shutdown_source(key, deadline));
            }

            debug!(
                "Waiting for up to {} seconds for source(s) to finish shutting down.",
                timeout.as_secs()
            );
            futures::future::join_all(source_shutdown_handles).await;

            // Final cleanup pass now that all changed/removed sources have signalled as having shutdown.
            for key in diff.sources.removed_and_changed() {
                if let Some(task) = self.source_tasks.remove(key) {
                    task.await.unwrap().unwrap();
                }
            }
        }

        // Next, we shutdown any changed/removed transforms.  Same as before: we want allow
        // downstream components to terminate naturally by virtue of the flow of events stopping.
        //
        // Since transforms are entirely driven by the flow of events into them from upstream
        // components, the shutdown of sources they depend on, or the shutdown of transforms they
        // depend on, and thus the closing of their buffer, will naturally cause them to shutdown,
        // which is why we don't do any manual triggering of shutdown here.
        for key in &diff.transforms.to_remove {
            debug!(component_id = %key, "Removing transform.");

            let previous = self.tasks.remove(key).unwrap();
            drop(previous); // detach and forget

            self.remove_inputs(key, diff, new_config);
            retired_outputs.push(key);

            if let Some(registry) = self.utilization_registry.as_ref() {
                registry.remove_component(key);
            }
        }

        for key in &diff.transforms.to_change {
            debug!(component_id = %key, "Changing transform.");

            self.remove_inputs(key, diff, new_config);
            retired_outputs.push(key);
        }

        // Now we'll process any changed/removed sinks.
        //
        // At this point both the old and the new config don't have conflicts in their resource
        // usage. So if we combine their resources, all found conflicts are between to be removed
        // and to be added components.
        let removed_table_sinks = diff
            .enrichment_tables
            .sinks
            .removed_and_changed()
            .map(|key| {
                (
                    key.clone(),
                    enrichment_table_sink_resources(&self.config, key),
                )
            })
            .collect::<Vec<_>>();
        let remove_sink = diff
            .sinks
            .removed_and_changed()
            .map(|key| {
                (
                    key,
                    self.config
                        .sink(key)
                        .map(|s| s.resources(key))
                        .unwrap_or_default(),
                )
            })
            .chain(removed_table_sinks.iter().map(|(k, s)| (k, s.clone())));
        let add_source = diff
            .sources
            .changed_and_added()
            .map(|key| (key, new_config.source(key).unwrap().inner.resources()));
        let added_table_sinks = diff
            .enrichment_tables
            .sinks
            .changed_and_added()
            .map(|key| {
                (
                    key.clone(),
                    enrichment_table_sink_resources(new_config, key),
                )
            })
            .collect::<Vec<_>>();
        let add_sink = diff
            .sinks
            .changed_and_added()
            .map(|key| {
                (
                    key,
                    new_config
                        .sink(key)
                        .map(|s| s.resources(key))
                        .unwrap_or_default(),
                )
            })
            .chain(added_table_sinks.iter().map(|(k, s)| (k, s.clone())));
        let conflicts = Resource::conflicts(
            remove_sink.map(|(key, value)| ((true, key), value)).chain(
                add_sink
                    .chain(add_source)
                    .map(|(key, value)| ((false, key), value)),
            ),
        )
        .into_values()
        .flatten()
        .collect::<HashSet<_>>();
        // Existing conflicting sinks
        let conflicting_sinks = conflicts
            .into_iter()
            .filter(|&(existing_sink, _)| existing_sink)
            .map(|(_, key)| key.clone());

        // For any sink whose buffer configuration didn't change, we can reuse their buffer.
        let reuse_buffers = diff
            .sinks
            .to_change
            .iter()
            .chain(diff.enrichment_tables.sinks.to_change.iter())
            .filter(|&key| {
                if diff.components_to_reload.contains(key) {
                    return false;
                }
                self.config
                    .sink(key)
                    .map(|s| s.buffer.clone())
                    .or_else(|| enrichment_table_sink_buffer(&self.config, key))
                    == new_config
                        .sink(key)
                        .map(|s| s.buffer.clone())
                        .or_else(|| enrichment_table_sink_buffer(new_config, key))
            })
            .cloned()
            .collect::<HashSet<_>>();

        // For any existing sink that has a conflicting resource dependency with a changed/added
        // sink, for any sink that we want to reuse their buffer, or for any changed sink with
        // a disk buffer that is not being reused, we need to explicitly wait for them to finish
        // processing so we can reclaim ownership of those resources/buffers.
        let changed_disk_buffer_sinks = diff
            .sinks
            .to_change
            .iter()
            .filter(|key| {
                !reuse_buffers.contains(*key)
                    && (self
                        .config
                        .sink(key)
                        .is_some_and(|s| s.buffer.has_disk_stage())
                        || enrichment_table_sink_buffer(&self.config, key)
                            .is_some_and(|buffer| buffer.has_disk_stage()))
            })
            .cloned()
            .collect::<HashSet<_>>();

        let wait_for_sinks = conflicting_sinks
            .chain(reuse_buffers.iter().cloned())
            .chain(changed_disk_buffer_sinks.iter().cloned())
            .collect::<HashSet<_>>();

        let mut removed_tasks = Vec::new();
        let mut deferred_sinks = HashSet::new();
        for key in diff
            .sinks
            .to_remove
            .iter()
            .chain(&diff.enrichment_tables.sinks.to_remove)
        {
            if wait_for_sinks.contains(key) {
                removed_tasks.push((key, self.remove_sink(key, diff, new_config, false)));
            } else if diff.sources.is_added(key)
                || diff.transforms.is_added(key)
                || diff.sinks.is_added(key)
                || diff.enrichment_tables.is_added(key)
            {
                // Two component kinds cannot share utilization and tap metadata at the same key.
                // Disconnect the old sink now, but do not wait for it unless it has a resource conflict.
                self.remove_sink_in_background(key, diff, new_config);
            } else {
                deferred_sinks.insert(key.clone());
            }
        }

        // After that, for any changed sinks, we temporarily detach their inputs (not remove) so
        // they can naturally shutdown and allow us to recover their buffers if possible.
        let mut buffer_tx = HashMap::new();

        let sinks_to_change = diff
            .sinks
            .to_change
            .iter()
            .chain(diff.enrichment_tables.sinks.to_change.iter())
            .collect::<Vec<_>>();

        for key in &sinks_to_change {
            debug!(component_id = %key, "Changing sink.");
            let old_buffer = sink_buffer(&self.config, key);
            if old_buffer
                .as_ref()
                .is_some_and(BufferConfig::has_disk_stage)
            {
                let usage = self
                    .inputs
                    .get(*key)
                    .expect("changed sink input must exist")
                    .disk_usage_snapshot();
                let buffer_dirs = disk_buffer_directories(&self.config, key);
                let new_buffer_dirs = disk_buffer_directories(new_config, key);

                if !reuse_buffers.contains(key)
                    && !buffer_dirs
                        .iter()
                        .any(|path| new_buffer_dirs.contains(path))
                {
                    emit(TopologyDiskBufferReplacementUnreferenced {
                        component_id: key,
                        buffer_dirs: &buffer_dirs,
                        new_buffer_dirs: &new_buffer_dirs,
                        usage,
                    });
                }
            }

            if reuse_buffers.contains(key) || changed_disk_buffer_sinks.contains(key) {
                self.detach_triggers
                    .remove(key)
                    .unwrap()
                    .into_inner()
                    .cancel();

                if reuse_buffers.contains(key) {
                    // We explicitly clone the input side of the buffer and store it so we don't lose
                    // it when we remove the inputs below.
                    //
                    // We clone instead of removing here because otherwise the input will be missing for
                    // the rest of the reload process, which violates the assumption that all previous
                    // inputs for components not being removed are still available. It's simpler to
                    // allow the "old" input to stick around and be replaced (even though that's
                    // basically a no-op since we're reusing the same buffer) than it is to pass around
                    // info about which sinks are having their buffers reused and treat them differently
                    // at other stages.
                    buffer_tx.insert((*key).clone(), self.inputs.get(key).unwrap().clone());
                }
            }
            self.remove_inputs(key, diff, new_config);
        }

        for key in retired_outputs {
            self.remove_outputs(key);
        }

        // The inputs to sinks that must hand off resources or buffers are now disconnected.
        for (key, task) in removed_tasks {
            debug!(message = "Waiting for sink to shutdown.", component_id = %key);
            task.await.unwrap().unwrap();
        }

        let mut buffers = HashMap::<ComponentKey, BuiltBuffer>::new();
        for key in &sinks_to_change {
            if wait_for_sinks.contains(key) {
                let previous = self.tasks.remove(key).unwrap();
                debug!(message = "Waiting for sink to shutdown.", component_id = %key);
                let buffer = previous.await.unwrap().unwrap();

                if reuse_buffers.contains(key) {
                    // We clone instead of removing here because otherwise the input will be
                    // missing for the rest of the reload process, which violates the assumption
                    // that all previous inputs for components not being removed are still
                    // available. It's simpler to allow the "old" input to stick around and be
                    // replaced (even though that's basically a no-op since we're reusing the same
                    // buffer) than it is to pass around info about which sinks are having their
                    // buffers reused and treat them differently at other stages.
                    let tx = buffer_tx.remove(key).unwrap();
                    let rx = match buffer {
                        TaskOutput::Sink(rx) => rx.into_inner(),
                        _ => unreachable!(),
                    };

                    buffers.insert((*key).clone(), (tx, Arc::new(Mutex::new(Some(rx)))));
                }
            }
        }

        (buffers, deferred_sinks)
    }

    /// Disconnect a sink and return its task so the caller can await it or let it drain.
    fn remove_sink(
        &mut self,
        key: &ComponentKey,
        diff: &ConfigDiff,
        new_config: &Config,
        drain_in_background: bool,
    ) -> TaskHandle {
        debug!(component_id = %key, "Removing sink.");
        let buffer_dirs = disk_buffer_directories(&self.config, key);
        if !buffer_dirs.is_empty() {
            let usage = self.inputs[key].disk_usage_snapshot();
            if usage.is_none_or(|usage| usage.event_count > 0 || usage.byte_size > 0) {
                emit(TopologyDiskBufferRemoved {
                    component_id: key,
                    buffer_dirs: &buffer_dirs,
                    usage,
                    drain_in_background,
                });
            }
        }
        self.remove_inputs(key, diff, new_config);
        if let Some(registry) = self.utilization_registry.as_ref() {
            registry.remove_component(key);
        }
        self.tasks.remove(key).unwrap()
    }

    fn remove_sink_in_background(
        &mut self,
        key: &ComponentKey,
        diff: &ConfigDiff,
        new_config: &Config,
    ) {
        // Memory stages must drain naturally. For disk-only sinks, retain the handoff trigger
        // ahead of disconnecting inputs so shutdown or a later reload can stop the reader.
        let handoff =
            if sink_buffer(&self.config, key).is_some_and(|buffer| buffer.has_only_disk_stages()) {
                self.handoff_triggers.remove(key)
            } else {
                None
            };
        let handoff = handoff.map(|trigger| (trigger, self.inputs[key].disk_writers()));
        let task = self.remove_sink(key, diff, new_config, true);
        if let Some((trigger, writers)) = handoff {
            let dirs = disk_buffer_directories(&self.config, key);
            self.draining_sinks
                .push(DrainingSink::new(key.clone(), task, trigger, dirs, writers));
        }
    }

    /// Connects all changed/added components in the given configuration diff.
    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this orchestration method is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    pub(crate) fn connect_diff(&mut self, diff: &ConfigDiff, new_pieces: &mut TopologyPieces) {
        debug!("Connecting changed/added component(s).");

        // Update tap metadata
        if !self.watch.0.is_closed() {
            for key in &diff.sources.to_remove {
                // Sources only have outputs
                self.outputs_tap_metadata.remove(key);
                self.component_type_names.remove(key);
            }

            for key in &diff.transforms.to_remove {
                // Transforms can have both inputs and outputs
                self.outputs_tap_metadata.remove(key);
                self.inputs_tap_metadata.remove(key);
                self.component_type_names.remove(key);
            }

            for key in &diff.sinks.to_remove {
                // Sinks only have inputs
                self.inputs_tap_metadata.remove(key);
                self.component_type_names.remove(key);
            }

            for key in &diff.enrichment_tables.sinks.to_remove {
                // Sinks only have inputs
                self.inputs_tap_metadata.remove(key);
                self.component_type_names.remove(key);
            }

            for key in &diff.enrichment_tables.sources.to_remove {
                // Sources only have outputs
                self.outputs_tap_metadata.remove(key);
                self.component_type_names.remove(key);
            }

            for key in diff.sources.changed_and_added() {
                if let Some(task) = new_pieces.tasks.get(key) {
                    let typetag = task.typetag().to_string();
                    self.outputs_tap_metadata
                        .insert(key.clone(), ("source", typetag.clone()));
                    self.component_type_names.insert(key.clone(), typetag);
                }
            }

            for key in diff.enrichment_tables.sources.changed_and_added() {
                if let Some(task) = new_pieces.tasks.get(key) {
                    self.outputs_tap_metadata
                        .insert(key.clone(), ("source", task.typetag().to_string()));
                    self.component_type_names
                        .insert(key.clone(), task.typetag().to_string());
                }
            }

            for key in diff.transforms.changed_and_added() {
                if let Some(task) = new_pieces.tasks.get(key) {
                    let typetag = task.typetag().to_string();
                    self.outputs_tap_metadata
                        .insert(key.clone(), ("transform", typetag.clone()));
                    self.component_type_names.insert(key.clone(), typetag);
                }
            }

            for key in diff.sinks.changed_and_added() {
                if let Some(task) = new_pieces.tasks.get(key) {
                    self.component_type_names
                        .insert(key.clone(), task.typetag().to_string());
                }
            }

            for key in diff.enrichment_tables.sinks.changed_and_added() {
                if let Some(task) = new_pieces.tasks.get(key) {
                    self.component_type_names
                        .insert(key.clone(), task.typetag().to_string());
                }
            }

            for (key, input) in &new_pieces.inputs {
                self.inputs_tap_metadata
                    .insert(key.clone(), input.1.clone());
            }
        }

        // We configure the outputs of any changed/added sources first, so they're available to any
        // transforms and sinks that come afterwards.
        for key in diff.sources.changed_and_added() {
            debug!(component_id = %key, "Configuring outputs for source.");
            self.setup_outputs(key, new_pieces);
        }

        let added_changed_table_sources: Vec<ComponentKey> = diff
            .enrichment_tables
            .sources
            .changed_and_added()
            .cloned()
            .collect();
        for key in &added_changed_table_sources {
            debug!(component_id = %key, "Connecting outputs for enrichment table source.");
            self.setup_outputs(key, new_pieces);
        }

        // We configure the outputs of any changed/added transforms next, for the same reason: we
        // need them to be available to any transforms and sinks that come afterwards.
        for key in diff.transforms.changed_and_added() {
            debug!(component_id = %key, "Configuring outputs for transform.");
            self.setup_outputs(key, new_pieces);
        }

        // Now that all possible outputs are configured, we can start wiring up inputs, starting
        // with transforms.
        for key in diff.transforms.changed_and_added() {
            debug!(component_id = %key, "Connecting inputs for transform.");
            self.setup_inputs(key, new_pieces);
        }

        // Now that all sources and transforms are fully configured, we can wire up sinks.
        for key in diff.sinks.changed_and_added() {
            debug!(component_id = %key, "Connecting inputs for sink.");
            self.setup_inputs(key, new_pieces);
        }
        let added_changed_tables: Vec<ComponentKey> = diff
            .enrichment_tables
            .sinks
            .changed_and_added()
            .cloned()
            .collect();
        for key in &added_changed_tables {
            debug!(component_id = %key, "Connecting inputs for enrichment table sink.");
            self.setup_inputs(key, new_pieces);
        }

        // We do a final pass here to reconnect unchanged components.
        //
        // Why would we reconnect unchanged components?  Well, as sources and transforms will
        // recreate their fanouts every time they're changed, we can run into a situation where a
        // transform/sink, which we'll call B, is pointed at a source/transform that was changed, which
        // we'll call A, but because B itself didn't change at all, we haven't yet reconnected it.
        //
        // Instead of propagating connections forward -- B reconnecting A forcefully -- we only
        // connect components backwards i.e. transforms to sources/transforms, and sinks to
        // sources/transforms, to ensure we're connecting components in order.
        self.reattach_severed_inputs(diff);

        debug_assert!(
            self.paused_inputs.is_empty(),
            "paused component inputs were not replaced: {:?}",
            self.paused_inputs
        );
        self.paused_inputs.clear();

        // Broadcast any topology changes to subscribers.
        if !self.watch.0.is_closed() {
            let outputs = self
                .outputs
                .clone()
                .into_iter()
                .filter_map(|(output_id, control_tx)| {
                    self.outputs_tap_metadata.get(&output_id.component).map(
                        |(component_kind, component_type)| {
                            (
                                TapOutput {
                                    output_id,
                                    component_kind,
                                    component_type: component_type.clone(),
                                },
                                control_tx,
                            )
                        },
                    )
                })
                .collect::<HashMap<_, _>>();

            let mut removals = diff.sources.to_remove.clone();
            removals.extend(diff.transforms.to_remove.iter().cloned());
            self.watch
                .0
                .send(TapResource {
                    outputs,
                    inputs: self.inputs_tap_metadata.clone(),
                    source_keys: diff
                        .sources
                        .changed_and_added()
                        .map(ToString::to_string)
                        .chain(added_changed_table_sources.iter().map(ToString::to_string))
                        .collect(),
                    sink_keys: diff
                        .sinks
                        .changed_and_added()
                        .map(ToString::to_string)
                        .chain(added_changed_tables.iter().map(ToString::to_string))
                        .collect(),
                    // Note, only sources and transforms are relevant. Sinks do
                    // not have outputs to tap.
                    removals,
                    type_names: self
                        .component_type_names
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.clone()))
                        .collect(),
                })
                .expect("Couldn't broadcast config changes.");
        }
    }

    fn setup_outputs(&mut self, key: &ComponentKey, new_pieces: &mut builder::TopologyPieces) {
        let outputs = new_pieces.outputs.remove(key).unwrap();
        for (port, output) in outputs {
            debug!(component_id = %key, output_id = ?port, "Configuring output for component.");

            let id = OutputId {
                component: key.clone(),
                port,
            };

            self.outputs.insert(id, output);
        }
    }

    fn setup_inputs(&mut self, key: &ComponentKey, new_pieces: &mut builder::TopologyPieces) {
        let (tx, inputs) = new_pieces.inputs.remove(key).unwrap();

        for input in inputs {
            let output = self.outputs.get_mut(&input).expect("unknown output");

            if self.paused_inputs.remove(&(input.clone(), key.clone())) {
                // `remove_inputs` paused this connection during shutdown, so refill it.
                debug!(component_id = %key, fanout_id = %input, "Replacing component input in fanout.");

                _ = output.send(ControlMessage::Replace(key.clone(), tx.clone()));
            } else {
                // Not paused by `remove_inputs`: the component is new, reuses a removed key, gained
                // this input, or its upstream was rebuilt. Either way it isn't in this fanout yet.
                debug!(component_id = %key, fanout_id = %input, "Adding component input to fanout.");

                _ = output.send(ControlMessage::Add(key.clone(), tx.clone()));
            }
        }

        self.inputs.insert(key.clone(), tx);
        new_pieces
            .detach_triggers
            .remove(key)
            .map(|trigger| self.detach_triggers.insert(key.clone(), trigger.into()));
        new_pieces
            .handoff_triggers
            .remove(key)
            .map(|trigger| self.handoff_triggers.insert(key.clone(), trigger.into()));
    }

    fn remove_outputs(&mut self, key: &ComponentKey) {
        self.outputs.retain(|id, _output| &id.component != key);
    }

    fn remove_inputs(&mut self, key: &ComponentKey, diff: &ConfigDiff, new_config: &Config) {
        self.inputs.remove(key);
        self.detach_triggers.remove(key);
        self.handoff_triggers.remove(key);

        let old_inputs = self.config.inputs_for_node(key).expect("node exists");
        let new_inputs = new_config
            .inputs_for_node(key)
            .unwrap_or_default()
            .iter()
            .collect::<HashSet<_>>();

        for input in old_inputs {
            if let Some(output) = self.outputs.get_mut(input) {
                if diff.contains(&input.component)
                    || diff.is_removed(key)
                    || !new_inputs.contains(input)
                {
                    // 3 cases to remove the input:
                    //
                    // Case 1: If the input we're removing ourselves from is changing, that means its
                    // outputs will be recreated, so instead of pausing the sink, we just delete it
                    // outright to ensure things are clean.
                    //
                    // Case 2: If this component itself is being removed, then pausing makes no sense
                    // because it isn't coming back.
                    //
                    // Case 3: This component is no longer connected to the input from new config.
                    debug!(component_id = %key, fanout_id = %input, "Removing component input from fanout.");

                    _ = output.send(ControlMessage::Remove(key.clone()));
                } else {
                    // We know that if this component is connected to a given input, and it isn't being
                    // changed, then it will exist when we reconnect inputs, so we should pause it
                    // now to pause further sends through that component until we reconnect:
                    debug!(component_id = %key, fanout_id = %input, "Pausing component input in fanout.");

                    _ = output.send(ControlMessage::Pause(key.clone()));
                    self.paused_inputs.insert((input.clone(), key.clone()));
                }
            }
        }
    }

    fn reattach_severed_inputs(&mut self, diff: &ConfigDiff) {
        let unchanged_transforms = self
            .config
            .transforms()
            .filter(|(key, _)| !diff.transforms.contains(key));
        for (transform_key, transform) in unchanged_transforms {
            let changed_outputs = get_changed_outputs(diff, &transform.inputs);
            for output_id in changed_outputs {
                debug!(component_id = %transform_key, fanout_id = %output_id.component, "Reattaching component input to fanout.");

                let input = self.inputs.get(transform_key).cloned().unwrap();
                let output = self.outputs.get_mut(&output_id).unwrap();
                _ = output.send(ControlMessage::Add(transform_key.clone(), input));
            }
        }

        let unchanged_table_sinks = enrichment_table_sinks(&self.config.enrichment_tables)
            .filter(|(key, _)| !diff.enrichment_tables.sinks.contains(key))
            .collect::<Vec<_>>();
        let unchanged_sinks = self
            .config
            .sinks()
            .filter(|(key, _)| !diff.sinks.contains(key));
        for (sink_key, sink) in
            unchanged_sinks.chain(unchanged_table_sinks.iter().map(|(k, v)| (k, v)))
        {
            let changed_outputs = get_changed_outputs(diff, &sink.inputs);
            for output_id in changed_outputs {
                debug!(component_id = %sink_key, fanout_id = %output_id.component, "Reattaching component input to fanout.");

                let input = self.inputs.get(sink_key).cloned().unwrap();
                let output = self.outputs.get_mut(&output_id).unwrap();
                _ = output.send(ControlMessage::Add(sink_key.clone(), input));
            }
        }
    }

    /// Reconcile the `vector_security_confinement_disabled` gauges with the
    /// currently active topology.
    ///
    /// The topology is the single owner of this gauge: it holds a handle for
    /// every confinement-aware sink for the sink's whole lifetime, which keeps
    /// the metric from expiring out of the registry (a dropped handle would let
    /// it age out after the idle timeout even while the sink runs). The value
    /// is `1` when the sink opted out of confinement, `0` otherwise.
    ///
    /// This rebuilds from `self.config`, so it must be called *after* `self.config`
    /// reflects the active topology (updated to the new config on a successful
    /// reload, or left as the old config on a rollback). Handles for sinks no
    /// longer present are dropped, allowing their series to expire naturally.
    fn refresh_confinement_gauges(&mut self) {
        // Rebuild the handle set from the active config on every call. Reusing a
        // handle keyed only by `ComponentKey` would be wrong: a reloaded sink
        // can keep its id but change `type`, and a cached handle carries the old
        // `component_type` label. Recreating is cheap — `gauge!` returns a
        // handle to the same registry entry for a given label set.
        let mut gauges = HashMap::with_capacity(self.sink_confinement_gauges.len());
        for (key, outer) in self.config.sinks() {
            let Some(confinement) = outer.inner.confinement_config() else {
                continue;
            };
            let value = f64::from(confinement.dangerously_allow_unconfined_template_resolution);
            let handle = gauge!(
                GaugeName::SecurityConfinementDisabled,
                "component_kind" => "sink",
                "component_id" => key.id().to_string(),
                "component_type" => outer.inner.get_component_name(),
            );
            handle.set(value);
            gauges.insert(key.clone(), handle);
        }

        // Replacing the map drops handles for sinks that are gone (or changed
        // type), letting their now-stale series expire instead of reporting a
        // stale value forever.
        self.sink_confinement_gauges = gauges;
    }

    /// Starts any new or changed components in the given configuration diff.
    pub(crate) fn spawn_diff(&mut self, diff: &ConfigDiff, mut new_pieces: TopologyPieces) {
        for key in &diff.sources.to_change {
            debug!(message = "Spawning changed source.", component_id = %key);
            self.spawn_source(key, &mut new_pieces);
        }

        for key in &diff.sources.to_add {
            debug!(message = "Spawning new source.", component_id = %key);
            self.spawn_source(key, &mut new_pieces);
        }

        let changed_table_sources: Vec<&ComponentKey> = diff
            .enrichment_tables
            .sources
            .to_change
            .iter()
            .filter(|k| new_pieces.source_tasks.contains_key(k))
            .collect();

        let added_table_sources: Vec<&ComponentKey> = diff
            .enrichment_tables
            .sources
            .to_add
            .iter()
            .filter(|k| new_pieces.source_tasks.contains_key(k))
            .collect();

        for key in changed_table_sources {
            debug!(message = "Spawning changed enrichment table source.", component_id = %key);
            self.spawn_source(key, &mut new_pieces);
        }

        for key in added_table_sources {
            debug!(message = "Spawning new enrichment table source.", component_id = %key);
            self.spawn_source(key, &mut new_pieces);
        }

        for key in &diff.transforms.to_change {
            debug!(message = "Spawning changed transform.", component_id = %key);
            self.spawn_transform(key, &mut new_pieces);
        }

        for key in &diff.transforms.to_add {
            debug!(message = "Spawning new transform.", component_id = %key);
            self.spawn_transform(key, &mut new_pieces);
        }

        for key in &diff.sinks.to_change {
            debug!(message = "Spawning changed sink.", component_id = %key);
            self.spawn_sink(key, &mut new_pieces);
        }

        for key in &diff.sinks.to_add {
            trace!(message = "Spawning new sink.", component_id = %key);
            self.spawn_sink(key, &mut new_pieces);
        }

        let changed_tables: Vec<&ComponentKey> = diff
            .enrichment_tables
            .sinks
            .to_change
            .iter()
            .filter(|k| new_pieces.tasks.contains_key(k))
            .collect();

        let added_tables: Vec<&ComponentKey> = diff
            .enrichment_tables
            .sinks
            .to_add
            .iter()
            .filter(|k| new_pieces.tasks.contains_key(k))
            .collect();

        for key in changed_tables {
            debug!(message = "Spawning changed enrichment table sink.", component_id = %key);
            self.spawn_sink(key, &mut new_pieces);
        }

        for key in added_tables {
            debug!(message = "Spawning enrichment table new sink.", component_id = %key);
            self.spawn_sink(key, &mut new_pieces);
        }
    }

    fn spawn_sink(&mut self, key: &ComponentKey, new_pieces: &mut builder::TopologyPieces) {
        let task = new_pieces.tasks.remove(key).unwrap();
        let span = error_span!(
            "sink",
            component_kind = "sink",
            component_id = %task.id(),
            component_type = %task.typetag(),
        );

        let task_span = span.or_current();
        #[cfg(unix)]
        if crate::internal_telemetry::allocations::is_allocation_tracing_enabled() {
            let group_id = crate::internal_telemetry::allocations::acquire_allocation_group_id(
                task.id().to_string(),
                "sink".to_string(),
                task.typetag().to_string(),
            );
            debug!(
                component_kind = "sink",
                component_type = task.typetag(),
                component_id = task.id(),
                group_id = group_id.as_raw().to_string(),
                "Registered new allocation group."
            );
            group_id.attach_to_span(&task_span);
        }

        let task_name = format!(">> {} ({})", task.typetag(), task.id());
        let task = {
            let key = key.clone();
            handle_errors(task, self.abort_tx.clone(), |error| {
                ShutdownError::SinkAborted { key, error }
            })
        }
        .instrument(task_span);
        let spawned = spawn_named(task, task_name.as_ref());
        if let Some(previous) = self.tasks.insert(key.clone(), spawned) {
            drop(previous); // detach and forget
        }
    }

    fn spawn_transform(&mut self, key: &ComponentKey, new_pieces: &mut builder::TopologyPieces) {
        let task = new_pieces.tasks.remove(key).unwrap();
        let span = error_span!(
            "transform",
            component_kind = "transform",
            component_id = %task.id(),
            component_type = %task.typetag(),
        );

        let task_span = span.or_current();
        #[cfg(unix)]
        if crate::internal_telemetry::allocations::is_allocation_tracing_enabled() {
            let group_id = crate::internal_telemetry::allocations::acquire_allocation_group_id(
                task.id().to_string(),
                "transform".to_string(),
                task.typetag().to_string(),
            );
            debug!(
                component_kind = "transform",
                component_type = task.typetag(),
                component_id = task.id(),
                group_id = group_id.as_raw().to_string(),
                "Registered new allocation group."
            );
            group_id.attach_to_span(&task_span);
        }

        let task_name = format!(">> {} ({}) >>", task.typetag(), task.id());
        let task = {
            let key = key.clone();
            handle_errors(task, self.abort_tx.clone(), |error| {
                ShutdownError::TransformAborted { key, error }
            })
        }
        .instrument(task_span);
        let spawned = spawn_named(task, task_name.as_ref());
        if let Some(previous) = self.tasks.insert(key.clone(), spawned) {
            drop(previous); // detach and forget
        }
    }

    fn spawn_source(&mut self, key: &ComponentKey, new_pieces: &mut builder::TopologyPieces) {
        let task = new_pieces.tasks.remove(key).unwrap();
        let span = error_span!(
            "source",
            component_kind = "source",
            component_id = %task.id(),
            component_type = %task.typetag(),
        );

        let task_span = span.or_current();
        #[cfg(unix)]
        if crate::internal_telemetry::allocations::is_allocation_tracing_enabled() {
            let group_id = crate::internal_telemetry::allocations::acquire_allocation_group_id(
                task.id().to_string(),
                "source".to_string(),
                task.typetag().to_string(),
            );

            debug!(
                component_kind = "source",
                component_type = task.typetag(),
                component_id = task.id(),
                group_id = group_id.as_raw().to_string(),
                "Registered new allocation group."
            );
            group_id.attach_to_span(&task_span);
        }

        let task_name = format!("{} ({}) >>", task.typetag(), task.id());
        let task = {
            let key = key.clone();
            handle_errors(task, self.abort_tx.clone(), |error| {
                ShutdownError::SourceAborted { key, error }
            })
        }
        .instrument(task_span.clone());
        let spawned = spawn_named(task, task_name.as_ref());
        if let Some(previous) = self.tasks.insert(key.clone(), spawned) {
            drop(previous); // detach and forget
        }

        self.shutdown_coordinator
            .takeover_source(key, &mut new_pieces.shutdown_coordinator);

        // Now spawn the actual source task.
        let source_task = new_pieces.source_tasks.remove(key).unwrap();
        let shutdown_guard = new_pieces.source_shutdown_guards.remove(key);
        let source_task = {
            let key = key.clone();
            handle_errors(source_task, self.abort_tx.clone(), |error| {
                ShutdownError::SourceAborted { key, error }
            })
        }
        .inspect(move |_| drop(shutdown_guard))
        .instrument(task_span);
        self.source_tasks
            .insert(key.clone(), spawn_named(source_task, task_name.as_ref()));
    }

    pub async fn start_init_validated(
        config: Config,
        extra_context: ExtraContext,
    ) -> Option<(Self, ShutdownErrorReceiver)> {
        let diff = ConfigDiff::initial(&config);
        let pieces = TopologyPiecesBuilder::new(&config, &diff)
            .with_extra_context(extra_context)
            .build_or_log_errors()
            .await?;
        Self::start_validated(config, diff, pieces).await
    }

    /// # Panics
    ///
    /// Panics if metrics are uninitialized or required topology pieces are missing.
    pub async fn start_validated(
        config: Config,
        diff: ConfigDiff,
        mut pieces: TopologyPieces,
    ) -> Option<(Self, ShutdownErrorReceiver)> {
        let (abort_tx, abort_rx) = mpsc::unbounded_channel();

        if config.global.expire_metrics.is_some() {
            if config.global.expire_metrics_secs.is_some() {
                error!(
                    message = "Cannot set both `expire_metrics` and `expire_metrics_secs`.",
                    internal_log_rate_limit = false
                );
                return None;
            }
            warn!(
                "DEPRECATED: `expire_metrics` setting is deprecated and will be removed in a future version. Use `expire_metrics_secs` instead."
            );
        }
        let expire_metrics = config.global.effective_expire_metrics_secs();

        if let Err(error) = crate::metrics::Controller::get()
            .expect("Metrics must be initialized")
            .set_expiry(
                expire_metrics,
                config
                    .global
                    .expire_metrics_per_metric_set
                    .clone()
                    .unwrap_or_default(),
            )
        {
            error!(message = "Invalid metrics expiry.", %error, internal_log_rate_limit = false);
            return None;
        }

        let (utilization_emitter, utilization_registry) = pieces
            .utilization
            .take()
            .expect("Topology is missing the utilization metric emitter!");
        let metrics_storage = pieces.metrics_storage.clone();
        let metrics_refresh_period = config
            .global
            .metrics_storage_refresh_period
            .map(Duration::from_secs_f64);
        let mut running_topology = Self::new(config, abort_tx);

        if !running_topology
            .run_healthchecks(&diff, &mut pieces, running_topology.config.healthchecks)
            .await
        {
            return None;
        }
        running_topology.connect_diff(&diff, &mut pieces);
        running_topology.spawn_diff(&diff, pieces);
        // `running_topology.config` was set from the initial config in `new()`.
        running_topology.refresh_confinement_gauges();
        running_topology
            .orphaned_disk_buffer_scanner
            .scan(&running_topology.config, HashSet::new());

        let (utilization_task_shutdown_trigger, utilization_shutdown_signal, _) =
            ShutdownSignal::new_wired();
        running_topology.utilization_registry = Some(utilization_registry.clone());
        running_topology.utilization_task_shutdown_trigger =
            Some(utilization_task_shutdown_trigger);
        running_topology.utilization_task = Some(tokio::spawn(Task::new(
            "utilization_heartbeat".into(),
            "",
            async move {
                utilization_emitter
                    .run_utilization(utilization_shutdown_signal)
                    .await;
                Ok(TaskOutput::Healthcheck)
            },
        )));
        if let Some(metrics_refresh_period) = metrics_refresh_period {
            let (metrics_task_shutdown_trigger, metrics_shutdown_signal, _) =
                ShutdownSignal::new_wired();
            running_topology.metrics_task_shutdown_trigger = Some(metrics_task_shutdown_trigger);
            running_topology.metrics_task = Some(tokio::spawn(Task::new(
                "metrics_heartbeat".into(),
                "",
                async move {
                    metrics_storage
                        .run_periodic_refresh(metrics_refresh_period, metrics_shutdown_signal)
                        .await;
                    Ok(TaskOutput::Healthcheck)
                },
            )));
        }

        Some((running_topology, abort_rx))
    }
}

/// Returns the subset of `output_ids` whose upstream fanout was replaced during this reload and so
/// must be reattached to the still-running downstream consumer.
///
/// Inputs of an unchanged component whose producer gets a fresh fanout. An input cannot point to a
/// brand-new producer in the forward diff, but `to_add` also includes restored producers on rollback.
fn get_changed_outputs(diff: &ConfigDiff, output_ids: &Inputs<OutputId>) -> Vec<OutputId> {
    output_ids
        .iter()
        .filter(|id| {
            diff.sources.contains_new(&id.component)
                || diff.transforms.contains_new(&id.component)
                || diff.enrichment_tables.sources.contains_new(&id.component)
        })
        .cloned()
        .collect()
}

fn sink_buffer(config: &Config, sink_key: &ComponentKey) -> Option<BufferConfig> {
    config
        .sink(sink_key)
        .map(|sink| sink.buffer.clone())
        .or_else(|| enrichment_table_sink_buffer(config, sink_key))
}

/// Returns the disk buffer directories of the sinks that building `diff` opens or reuses.
fn needed_disk_buffer_directories(diff: &ConfigDiff, config: &Config) -> HashSet<PathBuf> {
    diff.sinks
        .changed_and_added()
        .chain(diff.enrichment_tables.sinks.changed_and_added())
        .flat_map(|key| disk_buffer_directories(config, key))
        .collect()
}

fn disk_buffer_directories(config: &Config, sink_key: &ComponentKey) -> Vec<PathBuf> {
    config
        .sink(sink_key)
        .map(|sink| disk_buffer_directories_for_buffer(config, sink_key, &sink.buffer))
        .or_else(|| {
            enrichment_table_sink_buffer(config, sink_key)
                .map(|buffer| disk_buffer_directories_for_buffer(config, sink_key, &buffer))
        })
        .unwrap_or_default()
}

fn disk_buffer_directories_for_buffer(
    config: &Config,
    sink_key: &ComponentKey,
    buffer: &BufferConfig,
) -> Vec<PathBuf> {
    let global_data_dir = config.global.data_dir.clone();
    buffer
        .stages()
        .iter()
        .filter_map(|stage| stage.disk_usage(global_data_dir.clone(), sink_key))
        .map(|usage| usage.data_dir().to_path_buf())
        .collect()
}

fn enrichment_table_sink_resources(config: &Config, sink_key: &ComponentKey) -> Vec<Resource> {
    enrichment_table_sinks(&config.enrichment_tables)
        .find(|(key, _)| key == sink_key)
        .map(|(key, sink)| sink.resources(&key))
        .unwrap_or_default()
}

fn enrichment_table_sink_buffer(
    config: &Config,
    sink_key: &ComponentKey,
) -> Option<vector_lib::buffers::BufferConfig> {
    enrichment_table_sinks(&config.enrichment_tables)
        .find(|(key, _)| key == sink_key)
        .map(|(_, sink)| sink.buffer)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, io, num::NonZeroU64, time::Duration};

    use futures::{FutureExt as _, StreamExt};
    use tokio::sync::{mpsc, oneshot};
    use tokio_test::{assert_pending, task::spawn};
    use vector_lib::{
        buffers::{BufferConfig, BufferType, WhenFull},
        config::ComponentKey,
        event::{Event, EventArray, LogEvent},
        extra_context::ExtraContext,
    };

    use super::{ReloadError, RunningTopology};
    use crate::{
        config::{Config, SinkOuter},
        test_util::{
            mock::{
                basic_sink, basic_sink_failing_healthcheck, basic_sink_with_data, basic_source,
                basic_transform,
            },
            start_topology, trace_init,
        },
        topology::task::{TaskError, TaskOutput},
    };

    #[tokio::test(start_paused = true)]
    async fn shutdown_reporter_does_not_hide_task_errors() {
        let (abort_tx, _) = mpsc::unbounded_channel();
        let mut config = Config::builder();
        config.add_source("in", basic_source().1);
        config.add_sink("sink", &["in"], basic_sink(1).1);
        let mut topology = RunningTopology::new(config.build().unwrap(), abort_tx);
        topology.graceful_shutdown_duration = Some(Duration::from_secs(30));
        let failed_task = tokio::spawn(async {
            Err(TaskError::wrapped(Box::new(io::Error::other(
                "checkpoint failed",
            ))))
        });
        while !failed_task.is_finished() {
            tokio::task::yield_now().await;
        }
        topology
            .tasks
            .insert(ComponentKey::from("sink"), failed_task);
        let (release, held) = oneshot::channel();
        topology.metrics_task = Some(tokio::spawn(async {
            held.await.unwrap();
            Ok(TaskOutput::Healthcheck)
        }));

        let mut shutdown = spawn(topology.stop());
        assert_pending!(shutdown.poll());
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_pending!(shutdown.poll());
        release.send(()).unwrap();
        assert!(!shutdown.await);
    }

    fn blocking_disk_buffer() -> BufferConfig {
        BufferConfig::Single(BufferType::DiskV2 {
            max_size: NonZeroU64::new(268_435_488).unwrap(),
            when_full: WhenFull::Block,
        })
    }

    #[tokio::test]
    async fn reload_waits_for_added_disk_buffer_lock_before_pausing_inputs() {
        trace_init();
        let data_dir = tempfile::tempdir().unwrap();
        let buffer = blocking_disk_buffer();
        let (mut source_tx, source) = basic_source();
        let (mut other_rx, other) = basic_sink(1);
        let (_changed_rx, changed) = basic_sink_with_data(1, "old");
        let mut old_config = Config::builder();
        old_config.set_data_dir(data_dir.path());
        old_config.add_source("in", source);
        old_config.add_sink("other", &["in"], other);
        old_config.add_sink("changed", &["in"], changed);
        let new_config = {
            let mut config = Config::builder();
            config.set_data_dir(data_dir.path());
            config.add_source("in", basic_source().1);
            config.add_sink("other", &["in"], basic_sink(1).1);
            config.add_sink("changed", &["in"], basic_sink_with_data(1, "new").1);
            let mut out = SinkOuter::new(vec![String::from("in")], basic_sink(1).1);
            out.buffer = buffer.clone();
            config.add_sink_outer("out", out);
            config.build().unwrap()
        };
        // Stands in for a background task that still holds a closed buffer's lock.
        let held = buffer
            .build::<EventArray>(
                Some(data_dir.path().to_path_buf()),
                String::from("out"),
                tracing::Span::none(),
            )
            .await
            .unwrap();
        let (mut topology, _) = start_topology(old_config.build().unwrap(), false).await;

        let mut reload =
            spawn(topology.reload_config_and_respawn(new_config, ExtraContext::default()));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut reload)
                .await
                .is_err()
        );
        // The changed sink's input is not paused yet, so the unchanged sink keeps receiving.
        source_tx
            .send_event(Event::Log(LogEvent::from("during the wait")))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), other_rx.next())
                .await
                .unwrap()
                .is_some()
        );
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), reload)
            .await
            .unwrap()
            .unwrap();
        topology.stop().await;
    }

    #[tokio::test]
    async fn rollback_keeps_disk_buffer_and_sink_while_writer_is_held() {
        trace_init();
        let data_dir = tempfile::tempdir().unwrap();
        let (mut source_tx, source) = basic_source();
        let (mut out_rx, out) = basic_sink(1);
        let mut out = SinkOuter::new(vec![String::from("in")], out);
        out.buffer = blocking_disk_buffer();
        let mut old_config = Config::builder();
        old_config.set_data_dir(data_dir.path());
        old_config.add_source("in", source);
        old_config.add_sink_outer("out", out);
        let (mut topology, _) = start_topology(old_config.build().unwrap(), false).await;

        let out = ComponentKey::from("out");
        let task_id = topology.tasks[&out].id();
        // A writer that survives the failed reload must not prevent rollback.
        let held = topology.inputs[&out].clone();
        let mut new_config = Config::builder();
        new_config.set_data_dir(data_dir.path());
        new_config.add_source("in", basic_source().1);
        new_config.add_sink("unhealthy", &["in"], basic_sink_failing_healthcheck(1).1);
        let mut new_config = new_config.build().unwrap();
        new_config.healthchecks.require_healthy = true;
        let reload = topology.reload_config_and_respawn(new_config, ExtraContext::default());
        let result = tokio::time::timeout(Duration::from_secs(1), reload)
            .await
            .unwrap();
        assert!(matches!(result, Err(ReloadError::TopologyBuildFailed)));
        assert_eq!(topology.tasks[&out].id(), task_id);

        source_tx
            .send_event(Event::Log(LogEvent::from("after rollback")))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), out_rx.next())
                .await
                .unwrap()
                .is_some()
        );
        drop(held);
        topology.stop().await;
    }

    #[tokio::test]
    async fn readd_has_bounded_writer_wait_without_a_shutdown_limit() {
        trace_init();
        let data_dir = tempfile::tempdir().unwrap();
        let mut without_out = Config::builder();
        without_out.set_data_dir(data_dir.path());
        without_out.graceful_shutdown_duration = None;
        without_out.add_source("in", basic_source().1);
        without_out.add_sink("kept", &["in"], basic_sink(1).1);
        let with_out = || {
            let mut config = without_out.clone();
            let mut out = SinkOuter::new(vec!["in".into()], basic_sink(1).1);
            out.buffer = blocking_disk_buffer();
            config.add_sink_outer("out", out);
            config.build().unwrap()
        };
        let (mut topology, _) = start_topology(with_out(), false).await;
        // Model a detached send from the unchanged upstream without filling a production-sized
        // disk buffer. While it holds the writer, stopping the old reader could drop its event.
        let held = topology.inputs[&ComponentKey::from("out")].clone();
        topology
            .reload_config_and_respawn(
                without_out.clone().build().unwrap(),
                ExtraContext::default(),
            )
            .await
            .unwrap();
        tokio::time::pause();
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            topology.reload_config_and_respawn(with_out(), ExtraContext::default()),
        )
        .await
        .unwrap();
        tokio::time::resume();
        assert!(
            matches!(result, Err(ReloadError::DiskBufferWritersBusy { sinks }) if sinks == ["out"])
        );
        drop(held);
        topology.stop().await;
    }

    #[tokio::test]
    async fn reload_reuses_removed_sink_key_for_transform() {
        Box::pin(assert_reused_sink_key(false, false)).await;
    }

    #[tokio::test]
    async fn rollback_restores_sink_when_candidate_reuses_its_key() {
        Box::pin(assert_reused_sink_key(true, false)).await;
    }

    #[tokio::test]
    async fn readd_protects_disk_writers_after_sink_key_reuse() {
        Box::pin(assert_reused_sink_key(false, true)).await;
    }

    #[tokio::test]
    async fn rollback_reopens_disk_buffer_after_sink_key_reuse() {
        Box::pin(assert_reused_sink_key(true, true)).await;
    }

    async fn assert_reused_sink_key(fail_healthcheck: bool, disk_buffered: bool) {
        trace_init();
        let (mut input, source) = basic_source();
        let data_dir = tempfile::tempdir().unwrap();
        let (mut old_events, old_sink) = basic_sink(1);
        let config_with_sink = |source, sink| {
            let mut config = Config::builder();
            config.set_data_dir(data_dir.path());
            config.graceful_shutdown_duration = Some(Duration::from_millis(100));
            config.add_source("in", source);
            let mut out = SinkOuter::new(vec!["in".into()], sink);
            if disk_buffered {
                out.buffer = blocking_disk_buffer();
            }
            config.add_sink_outer("reused", out);
            config
        };
        let original = config_with_sink(source, old_sink);
        let (mut topology, _) = start_topology(original.build().unwrap(), false).await;
        let key = ComponentKey::from("reused");
        let original_type = topology.component_type_names[&key].clone();
        let original_task = topology.tasks[&key].id();
        // Key reuse alone must not wait for an old writer. For disk rollback, allow that
        // writer to close so the restored sink can acquire the same disk lock.
        let held = (!disk_buffered || !fail_healthcheck).then(|| topology.inputs[&key].clone());

        let mut candidate = Config::builder();
        candidate.set_data_dir(data_dir.path());
        candidate.graceful_shutdown_duration = Some(Duration::from_millis(100));
        candidate.add_source("in", basic_source().1);
        candidate.add_transform("reused", &["in"], basic_transform("", 0.0));
        let (mut new_events, new_sink) = basic_sink(1);
        if fail_healthcheck {
            candidate.add_sink("new", &["reused"], basic_sink_failing_healthcheck(1).1);
        } else {
            candidate.add_sink("new", &["reused"], new_sink);
        }
        let mut candidate = candidate.build().unwrap();
        candidate.healthchecks.require_healthy = fail_healthcheck;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            topology.reload_config_and_respawn(candidate, ExtraContext::default()),
        )
        .await
        .unwrap();
        let next = if fail_healthcheck {
            assert!(matches!(result, Err(ReloadError::TopologyBuildFailed)));
            assert_eq!(topology.component_type_names[&key], original_type);
            assert_ne!(
                topology.tasks[&key].id(),
                original_task,
                "eagerly removed sink must be rebuilt"
            );
            assert!(topology.inputs_tap_metadata.contains_key(&key));
            old_events.next().left_future()
        } else {
            assert!(result.unwrap().transforms.is_added(&key));
            assert!(topology.component_type_names.contains_key(&key));
            assert_ne!(topology.tasks[&key].id(), original_task);
            if disk_buffered {
                let readd = config_with_sink(basic_source().1, basic_sink(1).1)
                    .build()
                    .unwrap();
                let result = tokio::time::timeout(
                    Duration::from_secs(5),
                    topology.reload_config_and_respawn(readd, ExtraContext::default()),
                )
                .await
                .unwrap();
                assert!(
                    matches!(result, Err(ReloadError::DiskBufferWritersBusy { sinks }) if sinks == ["reused"])
                );
            }
            new_events.next().right_future()
        };
        drop(held);
        input
            .send_event(Event::Log(LogEvent::from("after reload")))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), next)
                .await
                .unwrap()
                .is_some()
        );
        topology.stop().await;
    }

    #[tokio::test]
    async fn pending_component_reloads_are_consumed_after_reload() {
        trace_init();
        let config = || {
            let mut config = Config::builder();
            config.add_source("in", basic_source().1);
            config.add_transform("normalize_logs", &["in"], basic_transform("", 0.0));
            config.add_sink("output", &["normalize_logs"], basic_sink(1).1);
            config.build().unwrap()
        };
        let transform = ComponentKey::from("normalize_logs");
        let sink = ComponentKey::from("output");
        let (mut topology, _) = start_topology(config(), false).await;
        let initial_transform_task = topology.tasks[&transform].id();
        let initial_sink_task = topology.tasks[&sink].id();

        topology.extend_reload_set(HashSet::from([transform.clone()]));
        topology
            .reload_config_and_respawn(config(), ExtraContext::default())
            .await
            .unwrap();
        let transform_task_after_transform_reload = topology.tasks[&transform].id();
        let sink_task_after_transform_reload = topology.tasks[&sink].id();
        assert_ne!(
            transform_task_after_transform_reload,
            initial_transform_task
        );
        assert_eq!(sink_task_after_transform_reload, initial_sink_task);

        topology.extend_reload_set(HashSet::from([sink.clone()]));
        topology
            .reload_config_and_respawn(config(), ExtraContext::default())
            .await
            .unwrap();
        assert_eq!(
            topology.tasks[&transform].id(),
            transform_task_after_transform_reload,
            "the transform was rebuilt by the later sink reload"
        );
        assert_ne!(topology.tasks[&sink].id(), sink_task_after_transform_reload);

        topology.extend_reload_set(HashSet::from([transform.clone()]));
        topology
            .reload_config_and_respawn(config(), ExtraContext::default())
            .await
            .unwrap();
        assert_ne!(
            topology.tasks[&transform].id(),
            transform_task_after_transform_reload
        );

        topology.stop().await;
    }
}
