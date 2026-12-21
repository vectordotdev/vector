use std::{
    collections::HashMap,
    future::{poll_fn, ready},
    num::NonZeroUsize,
    pin::pin,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use futures::{FutureExt, Stream, StreamExt, TryStreamExt, future::Either, stream::FuturesOrdered};
use futures_util::stream::FuturesUnordered;
use metrics::Counter;
use stream_cancel::{StreamExt as StreamCancelExt, Trigger, Tripwire};
use tokio::{
    select,
    sync::{Mutex as AsyncMutex, mpsc::UnboundedSender, oneshot},
    time::timeout,
};
use tracing::{Instrument, Span};
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    buffers::{
        BufferType, WhenFull,
        topology::{
            builder::TopologyBuilder,
            channel::{
                BufferChannelKind, BufferReceiver, BufferSender, ChannelMetricMetadata,
                LimitedReceiver,
            },
        },
    },
    cpu_time::{self, CpuScopedFuture, CpuTimedExt, CpuTimedFuture, spawn_timed},
    enrichment::Table,
    extra_context::ExtraContext,
    internal_event::{
        self, CountByteSize, EventsSent, InternalEventHandle as _, Registered, register,
    },
    latency::LatencyRecorder,
    schema::Definition,
    source_sender::{DEFAULT_CHUNK_SIZE_EVENTS, SourceSenderItem},
    spawn_named,
    transform::update_runtime_schema_definition,
    utilization::{
        Utilization, UtilizationComponentSender, UtilizationEmitter, UtilizationRegistry,
    },
};
use vector_lib::{gauge, internal_event::GaugeName};
use vector_vrl_metrics::MetricsStorage;

use super::{
    BuiltBuffer, ConfigDiff,
    fanout::{self, Fanout},
    offload::Offloaded,
    schema,
    task::{Task, TaskOutput, TaskResult},
};
use crate::{
    SourceSender,
    config::{
        ComponentKey, Config, DataType, EnrichmentTableConfig, Input, Inputs, OutputId,
        ProxyConfig, SinkContext, SinkOuter, SourceContext, SourceOuter, TransformContext,
        TransformOuter, TransformOutput, enrichment_table_sinks, enrichment_table_sources,
    },
    event::{EventArray, EventContainer},
    internal_events::EventsReceived,
    shutdown::{ShutdownSignal, SourceShutdownCoordinator},
    topology::task::TaskError,
    transforms::{
        ErasedSyncTransform, TaskTransform, Transform, TransformOutputs, TransformOutputsBuf,
    },
};

static ENRICHMENT_TABLES: LazyLock<vector_lib::enrichment::TableRegistry> =
    LazyLock::new(vector_lib::enrichment::TableRegistry::default);
// `TableRegistry::load` and `finish_load` are separate operations on a process-global registry.
// Keep topology builds and enrichment-table reloads from interleaving that transition.
static ENRICHMENT_TABLES_LOAD_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(AsyncMutex::default);
static METRICS_STORAGE: LazyLock<MetricsStorage> = LazyLock::new(MetricsStorage::default);

// Resolved once at startup in `crate::app::build_runtime`, together with `chunk_size_events`. `0`
// means startup didn't run (e.g. tests that bypass it), in which case the getters fall back to the
// `DEFAULT_CHUNK_SIZE_EVENTS`-based values.
static SOURCE_SENDER_BUFFER_SIZE: AtomicUsize = AtomicUsize::new(0);
static READY_ARRAY_CAPACITY: AtomicUsize = AtomicUsize::new(0);

/// How many `chunk_size_events`-sized batches the concurrent transform runner's `ReadyArrays`
/// buffers before applying backpressure: `ready_array_capacity = chunk_size_events * this`.
pub(crate) const READY_ARRAY_CAPACITY_CHUNKS: usize = 4;

/// Returns the source sender output buffer base size.
pub(crate) fn source_sender_buffer_size() -> usize {
    match SOURCE_SENDER_BUFFER_SIZE.load(Ordering::Relaxed) {
        0 => *TRANSFORM_CONCURRENCY_LIMIT * DEFAULT_CHUNK_SIZE_EVENTS,
        size => size,
    }
}

/// Sets the process-wide source sender buffer size. Must be called at most once, before the
/// topology is built. Panics if called more than once.
pub(crate) fn set_source_sender_buffer_size(size: usize) {
    SOURCE_SENDER_BUFFER_SIZE
        .compare_exchange(0, size, Ordering::Acquire, Ordering::Relaxed)
        .unwrap_or_else(|_| panic!("double source_sender_buffer_size initialization"));
}

/// Returns the `ReadyArrays` capacity used by concurrent transform runners.
pub(crate) fn ready_array_capacity() -> NonZeroUsize {
    let size = match READY_ARRAY_CAPACITY.load(Ordering::Relaxed) {
        0 => DEFAULT_CHUNK_SIZE_EVENTS * READY_ARRAY_CAPACITY_CHUNKS,
        size => size,
    };
    NonZeroUsize::new(size).expect("ready array capacity is non-zero")
}

/// Sets the process-wide concurrent transform runner `ReadyArrays` capacity. Must be called at most
/// once, before the topology is built. Panics if called more than once.
pub(crate) fn set_ready_array_capacity(size: usize) {
    READY_ARRAY_CAPACITY
        .compare_exchange(0, size, Ordering::Acquire, Ordering::Relaxed)
        .unwrap_or_else(|_| panic!("double ready_array_capacity initialization"));
}

pub(crate) const TOPOLOGY_BUFFER_SIZE: NonZeroUsize = NonZeroUsize::new(100).unwrap();

static TRANSFORM_CONCURRENCY_LIMIT: LazyLock<usize> = LazyLock::new(|| {
    crate::app::worker_threads().map_or_else(vector_lib::num_threads, NonZeroUsize::get)
});

const INTERNAL_SOURCES: [&str; 2] = ["internal_logs", "internal_metrics"];

struct Builder<'a> {
    config: &'a super::Config,
    diff: &'a ConfigDiff,
    shutdown_coordinator: SourceShutdownCoordinator,
    source_shutdown_guards: HashMap<ComponentKey, ShutdownSignal>,
    errors: Vec<String>,
    outputs: HashMap<OutputId, UnboundedSender<fanout::ControlMessage>>,
    tasks: HashMap<ComponentKey, Task>,
    buffers: HashMap<ComponentKey, BuiltBuffer>,
    inputs: HashMap<ComponentKey, (BufferSender<EventArray>, Inputs<OutputId>)>,
    healthchecks: HashMap<ComponentKey, Task>,
    detach_triggers: HashMap<ComponentKey, Trigger>,
    extra_context: ExtraContext,
    utilization_emitter: Option<UtilizationEmitter>,
    utilization_registry: UtilizationRegistry,
}

impl<'a> Builder<'a> {
    fn new(
        config: &'a super::Config,
        diff: &'a ConfigDiff,
        buffers: HashMap<ComponentKey, BuiltBuffer>,
        extra_context: ExtraContext,
        utilization_registry: Option<UtilizationRegistry>,
    ) -> Self {
        // If registry is not passed, we need to build a whole new utilization emitter + registry
        // Otherwise, we just store the registry and reuse it for this build
        let (emitter, registry) = if let Some(registry) = utilization_registry {
            (None, registry)
        } else {
            let (emitter, registry) = UtilizationEmitter::new();
            (Some(emitter), registry)
        };
        Self {
            config,
            diff,
            buffers,
            shutdown_coordinator: SourceShutdownCoordinator::default(),
            source_shutdown_guards: HashMap::new(),
            errors: vec![],
            outputs: HashMap::new(),
            tasks: HashMap::new(),
            inputs: HashMap::new(),
            healthchecks: HashMap::new(),
            detach_triggers: HashMap::new(),
            extra_context,
            utilization_emitter: emitter,
            utilization_registry: registry,
        }
    }

    /// Builds the new pieces of the topology found in `self.diff`.
    async fn build(mut self) -> Result<TopologyPieces, Vec<String>> {
        // Library callers may build topologies without going through CLI startup.
        vector_lib::tls::install_default_crypto_provider();

        let _enrichment_tables_load_guard = ENRICHMENT_TABLES_LOAD_LOCK.lock().await;
        let enrichment_tables = self.load_enrichment_tables().await;
        let source_tasks = self.build_sources(enrichment_tables).await;
        self.build_transforms(enrichment_tables).await;
        self.build_sinks(enrichment_tables).await;

        if self.errors.is_empty() {
            // We should have all the data for the enrichment tables loaded now, so switch them over to
            // readonly.
            enrichment_tables.finish_load();

            Ok(TopologyPieces {
                inputs: self.inputs,
                outputs: Self::finalize_outputs(self.outputs),
                tasks: self.tasks,
                source_tasks,
                healthchecks: self.healthchecks,
                shutdown_coordinator: self.shutdown_coordinator,
                source_shutdown_guards: self.source_shutdown_guards,
                detach_triggers: self.detach_triggers,
                metrics_storage: METRICS_STORAGE.clone(),
                utilization: self
                    .utilization_emitter
                    .map(|e| (e, self.utilization_registry)),
            })
        } else {
            Err(self.errors)
        }
    }

    fn finalize_outputs(
        outputs: HashMap<OutputId, UnboundedSender<fanout::ControlMessage>>,
    ) -> HashMap<ComponentKey, HashMap<Option<String>, UnboundedSender<fanout::ControlMessage>>>
    {
        let mut finalized_outputs = HashMap::new();
        for (id, output) in outputs {
            let entry = finalized_outputs
                .entry(id.component)
                .or_insert_with(HashMap::new);
            entry.insert(id.port, output);
        }

        finalized_outputs
    }

    /// Loads, or reloads the enrichment tables.
    /// The tables are stored in the `ENRICHMENT_TABLES` global variable.
    async fn load_enrichment_tables(&mut self) -> &'static vector_lib::enrichment::TableRegistry {
        let mut enrichment_tables: HashMap<String, Box<dyn Table + Send + Sync>> = HashMap::new();

        // Build enrichment tables
        'tables: for (name, table_outer) in &self.config.enrichment_tables {
            let table_name = name.to_string();
            if ENRICHMENT_TABLES.needs_reload(&table_name)
                || self.diff.enrichment_tables.tables.is_changed(name)
                || self.diff.enrichment_tables.tables.is_added(name)
            {
                // Indexes are registered dynamically by VRL lookups against the global
                // enrichment table registry. Preserve any existing registry indexes even
                // when this config diff sees the table as newly added.
                let indexes = ENRICHMENT_TABLES.index_fields(&table_name);

                let mut prev_state = None;
                if !self.diff.enrichment_tables.tables.is_added(name)
                    && table_outer.inner.wants_previous_state()
                {
                    prev_state = ENRICHMENT_TABLES.extract_state(&table_name);
                }

                let mut table = match table_outer
                    .inner
                    .build(&self.config.global, prev_state)
                    .await
                {
                    Ok(table) => table,
                    Err(error) => {
                        self.errors
                            .push(format!("Enrichment Table \"{name}\": {error}"));
                        continue;
                    }
                };

                for (case, index) in indexes {
                    match table
                        .add_index(case, &index.iter().map(AsRef::as_ref).collect::<Vec<_>>())
                    {
                        Ok(_) => (),
                        Err(error) => {
                            // If there is an error adding an index we do not want to use the reloaded
                            // data, the previously loaded data will still need to be used.
                            // Just report the error and continue.
                            error!(message = "Unable to add index to reloaded enrichment table.",
                                table = ?name.to_string(),
                                %error);
                            continue 'tables;
                        }
                    }
                }

                enrichment_tables.insert(table_name, table);
            }
        }

        ENRICHMENT_TABLES.load(enrichment_tables);

        &ENRICHMENT_TABLES
    }

    async fn build_sources(
        &mut self,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
    ) -> HashMap<ComponentKey, Task> {
        let mut source_tasks = HashMap::new();

        let table_sources =
            enrichment_table_sources(&self.config.enrichment_tables).collect::<Vec<_>>();
        for (key, source) in self
            .config
            .sources()
            .filter(|(key, _)| self.diff.sources.contains_new(key))
            .chain(
                table_sources
                    .iter()
                    .map(|(key, source)| (key, source))
                    .filter(|(key, _)| self.diff.enrichment_tables.sources.contains_new(key)),
            )
        {
            debug!(component_id = %key, "Building new source.");

            let span = error_span!(
                "source",
                component_kind = "source",
                component_id = %key.id(),
                component_type = %source.inner.get_component_name(),
            );

            if let Ok(server) = self
                .build_instrumented_source(key, source, enrichment_tables)
                .instrument(span)
                .await
            {
                source_tasks.insert(key.clone(), server);
            }
        }

        source_tasks
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this orchestration method is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn build_instrumented_source(
        &mut self,
        key: &ComponentKey,
        source: &SourceOuter,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
    ) -> Result<Task, ()> {
        let typetag = source.inner.get_component_name();
        let source_outputs = source.inner.outputs(self.config.schema.log_namespace());

        let task_name = format!(
            ">> {} ({}, pump) >>",
            source.inner.get_component_name(),
            key.id()
        );

        let mut builder = SourceSender::builder()
            .with_buffer(source_sender_buffer_size())
            .with_timeout(source.inner.send_timeout())
            .with_ewma_half_life_seconds(
                self.config.global.buffer_utilization_ewma_half_life_seconds,
            );
        let mut pumps = Vec::new();
        let mut controls = HashMap::new();
        let mut schema_definitions = HashMap::with_capacity(source_outputs.len());

        for output in source_outputs {
            let rx = builder.add_source_output(output.clone(), key.clone());

            let (fanout, control) = Fanout::new(key.clone());
            let source_type = source.inner.get_component_name();
            let source = Arc::new(key.clone());

            let pump = run_source_output_pump(rx, fanout, source, source_type);

            pumps.push(pump.instrument(Span::current()));
            controls.insert(
                OutputId {
                    component: key.clone(),
                    port: output.port.clone(),
                },
                control,
            );

            let port = output.port.clone();
            if let Some(definition) = output.schema_definition(self.config.schema.enabled) {
                schema_definitions.insert(port, definition);
            }
        }

        let (pump_error_tx, mut pump_error_rx) = oneshot::channel();
        let pump = async move {
            debug!("Source pump supervisor starting.");

            // Spawn all of the per-output pumps and then await their completion.
            //
            // If any of the pumps complete with an error, or panic/are cancelled, we return
            // immediately.
            let mut handles = FuturesUnordered::new();
            for pump in pumps {
                handles.push(spawn_named(pump, task_name.as_ref()));
            }

            let mut had_pump_error = false;
            while let Some(output) = handles.try_next().await? {
                if let Err(e) = output {
                    // Immediately send the error to the source's wrapper future, but ignore any
                    // errors during the send, since nested errors wouldn't make any sense here.
                    _ = pump_error_tx.send(e);
                    had_pump_error = true;
                    break;
                }
            }

            if had_pump_error {
                debug!("Source pump supervisor task finished with an error.");
            } else {
                debug!("Source pump supervisor task finished normally.");
            }
            Ok(TaskOutput::Source)
        };
        let pump = Task::new(key.clone(), typetag, pump);

        let (shutdown_signal, force_shutdown_tripwire) = self
            .shutdown_coordinator
            .register_source(key, INTERNAL_SOURCES.contains(&typetag));
        self.source_shutdown_guards
            .insert(key.clone(), shutdown_signal.clone());

        let context = SourceContext {
            key: key.clone(),
            globals: self.config.global.clone(),
            enrichment_tables: enrichment_tables.clone(),
            metrics_storage: METRICS_STORAGE.clone(),
            shutdown: shutdown_signal,
            out: builder.build(),
            proxy: ProxyConfig::merge_with_env(&self.config.global.proxy, &source.proxy),
            acknowledgements: source.sink_acknowledgements,
            schema_definitions,
            schema: self.config.schema,
            extra_context: self.extra_context.clone(),
        };
        let server = match source.inner.build(context).await {
            Err(error) => {
                self.errors.push(format!("Source \"{key}\": {error}"));
                return Err(());
            }
            Ok(server) => server,
        };

        // Build a wrapper future that drives the actual source future, but returns early if we've
        // been signalled to forcefully shutdown, or if the source pump encounters an error.
        //
        // The forceful shutdown will only resolve if the source itself doesn't shutdown gracefully
        // within the allotted time window. This can occur normally for certain sources, like stdin,
        // where the I/O is blocking (in a separate thread) and won't wake up to check if it's time
        // to shutdown unless some input is given.
        let server = async move {
            debug!("Source starting.");

            let mut result = select! {
                biased;

                // We've been told that we must forcefully shut down.
                () = force_shutdown_tripwire => Ok(()),

                // The source pump encountered an error, which we're now bubbling up here to stop
                // the source as well, since the source running makes no sense without the pump.
                //
                // We only match receiving a message, not the error of the sender being dropped,
                // just to keep things simpler.
                Ok(e) = &mut pump_error_rx => Err(e),

                // The source finished normally.
                result = server => result.map_err(Into::into),
            };

            // The pump may fail while the source is being polled, before its error is received
            // above. Prefer the pump error if both tasks fail: a source send error can be a
            // consequence of the pump stopping, even when the source reports its cause.
            if let Ok(e) = pump_error_rx.try_recv() {
                result = Err(e);
            }

            match result {
                Ok(()) => {
                    debug!("Source finished normally.");
                    Ok(TaskOutput::Source)
                }
                Err(e) => {
                    debug!(error = %e, "Source finished with an error.");
                    Err(e)
                }
            }
        };
        let server = Task::new(key.clone(), typetag, server);

        self.outputs.extend(controls);
        self.tasks.insert(key.clone(), pump);

        Ok(server)
    }

    async fn build_transforms(
        &mut self,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
    ) {
        let mut definition_cache = HashMap::default();

        for (key, transform) in self
            .config
            .transforms()
            .filter(|(key, _)| self.diff.transforms.contains_new(key))
        {
            debug!(component_id = %key, "Building new transform.");

            let Ok(input_definitions) = schema::input_definitions(
                &transform.inputs,
                self.config,
                enrichment_tables,
                &mut definition_cache,
            ) else {
                // We have received an error whilst retrieving the definitions,
                // there is no point in continuing.

                return;
            };

            let span = error_span!(
                "transform",
                component_kind = "transform",
                component_id = %key.id(),
                component_type = %transform.inner.get_component_name(),
            );

            self.build_instrumented_transform(key, transform, enrichment_tables, input_definitions)
                .instrument(span)
                .await;
        }
    }

    async fn build_instrumented_transform(
        &mut self,
        key: &ComponentKey,
        transform: &TransformOuter<OutputId>,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
        input_definitions: Vec<(OutputId, Definition)>,
    ) {
        let merged_definition: Definition = input_definitions
            .iter()
            .map(|(_output_id, definition)| definition.clone())
            .reduce(Definition::merge)
            // We may not have any definitions if all the inputs are from metrics sources.
            .unwrap_or_else(Definition::any);

        // Create a map of the outputs to the list of possible definitions from those outputs.
        let schema_definitions = transform
            .inner
            .outputs(
                &TransformContext {
                    enrichment_tables: enrichment_tables.clone(),
                    metrics_storage: METRICS_STORAGE.clone(),
                    schema: self.config.schema,
                    ..Default::default()
                },
                &input_definitions,
            )
            .into_iter()
            .map(|output| {
                let definitions = output.schema_definitions(self.config.schema.enabled);
                (output.port, definitions)
            })
            .collect::<HashMap<_, _>>();

        let context = TransformContext {
            key: Some(key.clone()),
            globals: self.config.global.clone(),
            enrichment_tables: enrichment_tables.clone(),
            metrics_storage: METRICS_STORAGE.clone(),
            schema_definitions,
            merged_schema_definition: merged_definition.clone(),
            schema: self.config.schema,
            extra_context: self.extra_context.clone(),
        };

        // Registered inside the component span so that the counter picks up its tags.
        let cpu_ns = transform.measure_cpu_usage.then(cpu_time::register_counter);

        let node = TransformNode::from_parts(
            key.clone(),
            &context,
            transform,
            &input_definitions,
            cpu_ns.clone(),
        );

        let transform = match cpu_scoped_if(
            transform.inner.build(&context).instrument(Span::current()),
            cpu_ns,
        )
        .await
        {
            Err(error) => {
                self.errors.push(format!("Transform \"{key}\": {error}"));
                return;
            }
            Ok(transform) => transform,
        };

        let metrics = ChannelMetricMetadata::new(BufferChannelKind::Transform, None);
        let (input_tx, input_rx) = TopologyBuilder::standalone_memory(
            TOPOLOGY_BUFFER_SIZE,
            WhenFull::Block,
            &Span::current(),
            Some(metrics),
            self.config.global.buffer_utilization_ewma_half_life_seconds,
        );

        self.inputs
            .insert(key.clone(), (input_tx, node.inputs.clone()));

        let (transform_task, transform_outputs) = self.build_transform(transform, node, input_rx);

        self.outputs.extend(transform_outputs);
        self.tasks.insert(key.clone(), transform_task);
    }

    async fn build_sinks(&mut self, enrichment_tables: &vector_lib::enrichment::TableRegistry) {
        let table_sinks =
            enrichment_table_sinks(&self.config.enrichment_tables).collect::<Vec<_>>();
        for (key, sink) in self
            .config
            .sinks()
            .filter(|(key, _)| self.diff.sinks.contains_new(key))
            .chain(
                table_sinks
                    .iter()
                    .map(|(key, sink)| (key, sink))
                    .filter(|(key, _)| self.diff.enrichment_tables.sinks.contains_new(key)),
            )
        {
            debug!(component_id = %key, "Building new sink.");

            let span = error_span!(
                "sink",
                component_kind = "sink",
                component_id = %key.id(),
                component_type = %sink.inner.get_component_name(),
            );

            self.build_instrumented_sink(key, sink, enrichment_tables)
                .instrument(span)
                .await;
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this orchestration method is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    async fn build_instrumented_sink(
        &mut self,
        key: &ComponentKey,
        sink: &SinkOuter<OutputId>,
        enrichment_tables: &vector_lib::enrichment::TableRegistry,
    ) {
        let sink_inputs = &sink.inputs;
        let healthcheck = sink.healthcheck();
        let enable_healthcheck = healthcheck.enabled && self.config.healthchecks.enabled;
        let healthcheck_timeout = healthcheck.timeout;

        let typetag = sink.inner.get_component_name();
        let input_type = sink.inner.input().data_type();

        // At this point, we've validated that all transforms are valid, including any
        // transform that mutates the schema provided by their sources. We can now validate the
        // schema expectations of each individual sink.
        if let Err(mut err) =
            schema::validate_sink_expectations(key, sink, self.config, enrichment_tables)
        {
            self.errors.append(&mut err);
        }

        let (tx, rx) = if let Some(buffer) = self.buffers.remove(key) {
            buffer
        } else {
            let buffer_type = match sink.buffer.stages().first().expect("cant ever be empty") {
                BufferType::Memory { .. } => "memory",
                BufferType::DiskV2 { .. } => "disk",
            };
            let buffer_span = error_span!("sink", buffer_type);
            let buffer = sink
                .buffer
                .build(
                    self.config.global.data_dir.clone(),
                    key.to_string(),
                    buffer_span,
                )
                .await;
            match buffer {
                Err(error) => {
                    self.errors.push(format!("Sink \"{key}\": {error}"));
                    return;
                }
                Ok((tx, rx)) => (tx, Arc::new(Mutex::new(Some(rx.into_stream())))),
            }
        };

        let (trigger, tripwire) = Tripwire::new();

        let cx = SinkContext {
            healthcheck,
            globals: self.config.global.clone(),
            enrichment_tables: enrichment_tables.clone(),
            metrics_storage: METRICS_STORAGE.clone(),
            proxy: ProxyConfig::merge_with_env(&self.config.global.proxy, sink.proxy()),
            schema: self.config.schema,
            app_name: crate::get_app_name().to_string(),
            app_name_slug: crate::get_slugified_app_name(),
            extra_context: self.extra_context.clone(),
            input_detach: Some(tripwire.clone()),
        };

        // Registered inside the component span so that the counter picks up its tags.
        let cpu_ns = sink.measure_cpu_usage.then(cpu_time::register_counter);

        let (sink, healthcheck) = match cpu_scoped_if(sink.build(cx), cpu_ns.clone()).await {
            Err(error) => {
                self.errors.push(format!("Sink \"{key}\": {error}"));
                return;
            }
            Ok(built) => built,
        };

        let utilization_sender = self
            .utilization_registry
            .add_component(key.clone(), gauge!(GaugeName::Utilization));
        let component_key = key.clone();
        let sink = async move {
            debug!("Sink starting.");

            // Why is this Arc<Mutex<Option<_>>> needed you ask.
            // In case when this function build_pieces errors
            // this future won't be run so this rx won't be taken
            // which will enable us to reuse rx to rebuild
            // old configuration by passing this Arc<Mutex<Option<_>>>
            // yet again.
            let rx = rx
                .lock()
                .unwrap()
                .take()
                .expect("Task started but input has been taken.");

            let mut rx = Utilization::new(utilization_sender, component_key.clone(), rx);

            let events_received = register(EventsReceived);
            sink.run(
                rx.by_ref()
                    .filter(|events: &EventArray| ready(filter_events_type(events, input_type)))
                    .inspect(|events| {
                        events_received.emit(CountByteSize(
                            events.len(),
                            events.estimated_json_encoded_size_of(),
                        ));
                    })
                    .take_until_if(tripwire),
            )
            .await
            .inspect_err(|error| debug!(%error, "Sink finished with an error."))
            .map_err(TaskError::from)?;

            // Let the sink flush its final batch before waiting for acknowledgements.
            // This is a no-op if a reload interrupted the stream before EOF.
            rx.get_mut()
                .finish()
                .await
                .map_err(|error| TaskError::wrapped(Box::new(error)))?;
            debug!("Sink finished normally.");
            Ok(TaskOutput::Sink(rx))
        };

        // Connections opened by the healthcheck can be pooled and reused by the sink.
        let healthcheck = cpu_scoped_if(healthcheck, cpu_ns.clone());
        let task = Task::new(key.clone(), typetag, cpu_timed_if(sink, cpu_ns));

        let component_key = key.clone();
        let healthcheck_task = async move {
            if enable_healthcheck {
                timeout(healthcheck_timeout, healthcheck)
                    .map(|result| match result {
                        Ok(Ok(())) => {
                            info!("Healthcheck passed.");
                            Ok(TaskOutput::Healthcheck)
                        }
                        Ok(Err(error)) => {
                            error!(
                                msg = "Healthcheck failed.",
                                %error,
                                component_kind = "sink",
                                component_type = typetag,
                                component_id = %component_key.id(),
                            );
                            Err(TaskError::wrapped(error))
                        }
                        Err(e) => {
                            error!(
                                msg = "Healthcheck timed out.",
                                component_kind = "sink",
                                component_type = typetag,
                                component_id = %component_key.id(),
                            );
                            Err(TaskError::wrapped(Box::new(e)))
                        }
                    })
                    .await
            } else {
                info!("Healthcheck disabled.");
                Ok(TaskOutput::Healthcheck)
            }
        };

        let healthcheck_task = Task::new(key.clone(), typetag, healthcheck_task);

        self.inputs.insert(key.clone(), (tx, sink_inputs.clone()));
        self.healthchecks.insert(key.clone(), healthcheck_task);
        self.tasks.insert(key.clone(), task);
        self.detach_triggers.insert(key.clone(), trigger);
    }

    fn build_transform(
        &self,
        transform: Transform,
        node: TransformNode,
        input_rx: BufferReceiver<EventArray>,
    ) -> (Task, HashMap<OutputId, fanout::ControlChannel>) {
        match transform {
            Transform::Synchronous(t) => self.build_sync_transform(t, node, input_rx),
            Transform::Task(t) => self.build_task_transform(t, node, input_rx),
        }
    }

    fn build_sync_transform(
        &self,
        t: Arc<dyn ErasedSyncTransform>,
        node: TransformNode,
        input_rx: BufferReceiver<EventArray>,
    ) -> (Task, HashMap<OutputId, fanout::ControlChannel>) {
        let (outputs, controls) = TransformOutputs::new(node.outputs, &node.key);

        let sender = self
            .utilization_registry
            .add_component(node.key.clone(), gauge!(GaugeName::Utilization));
        let runner = Runner::new(
            t,
            input_rx,
            sender,
            node.input_details.data_type(),
            outputs,
            LatencyRecorder::new(self.config.global.latency_ewma_alpha),
        );

        // The concurrent variant spawns transform invocations onto their own
        // tasks with `spawn_timed`, which inherit the counter.
        let transform = if node.enable_concurrency {
            cpu_timed_if(runner.run_concurrently(), node.cpu_ns).boxed()
        } else {
            cpu_timed_if(runner.run_inline(), node.cpu_ns).boxed()
        };

        let transform = async move {
            debug!("Synchronous transform starting.");

            match transform.await {
                Ok(v) => {
                    debug!("Synchronous transform finished normally.");
                    Ok(v)
                }
                Err(e) => {
                    debug!("Synchronous transform finished with an error.");
                    Err(e)
                }
            }
        };

        let mut output_controls = HashMap::new();
        for (name, control) in controls {
            let id = name.map_or_else(
                || OutputId::from(&node.key),
                |name| OutputId::from((&node.key, name)),
            );
            output_controls.insert(id, control);
        }

        let task = Task::new(node.key.clone(), node.typetag, transform);

        (task, output_controls)
    }

    fn build_task_transform(
        &self,
        t: Box<dyn TaskTransform<EventArray>>,
        node: TransformNode,
        input_rx: BufferReceiver<EventArray>,
    ) -> (Task, HashMap<OutputId, fanout::ControlChannel>) {
        let TransformNode {
            key,
            typetag,
            input_details,
            outputs,
            cpu_ns,
            ..
        } = node;
        let input_type = input_details.data_type();

        let (fanout, control) = Fanout::new(key.clone());

        let sender = self
            .utilization_registry
            .add_component(key.clone(), gauge!(GaugeName::Utilization));
        let output_sender = sender.clone();
        let input_rx = Utilization::new(sender, key.clone(), input_rx.into_stream());

        let events_received = register(EventsReceived);
        let filtered = input_rx
            .filter(move |events| ready(filter_events_type(events, input_type)))
            .inspect(move |events| {
                events_received.emit(CountByteSize(
                    events.len(),
                    events.estimated_json_encoded_size_of(),
                ));
            });

        // Task transforms can only write to the default output, so only a single schema def map is needed
        let schema_definition_map = outputs
            .iter()
            .find(|x| x.port.is_none())
            .expect("output for default port required for task transforms")
            .log_schema_definitions
            .clone()
            .into_iter()
            .map(|(key, value)| (key, Arc::new(value)))
            .collect();

        let output = TaskTransformOutput {
            fanout,
            output_id: Arc::new(OutputId {
                component: key.clone(),
                port: None,
            }),
            schema_definition_map,
            latency_recorder: LatencyRecorder::new(self.config.global.latency_ewma_alpha),
            events_sent: register(EventsSent::from(internal_event::Output(None))),
        };

        // The stream is built inside the task so that helper tasks spawned by
        // `transform()` inherit the component's CPU counter.
        let transform = async move {
            debug!("Task transform starting.");

            let stream = t.transform(Box::pin(filtered));
            match run_task_transform(stream, output, output_sender).await {
                Ok(()) => {
                    debug!("Task transform finished normally.");
                    Ok(TaskOutput::Transform)
                }
                Err(e) => {
                    debug!("Task transform finished with an error.");
                    Err(e)
                }
            }
        };

        let transform = cpu_timed_if(transform, cpu_ns).boxed();

        let mut outputs = HashMap::new();
        outputs.insert(OutputId::from(&key), control);

        let task = Task::new(key, typetag, transform);

        (task, outputs)
    }
}

/// Output side of a task transform, which [`run_task_transform`] may move to its own task.
struct TaskTransformOutput {
    fanout: Fanout,
    output_id: Arc<OutputId>,
    schema_definition_map: HashMap<OutputId, Arc<Definition>>,
    latency_recorder: LatencyRecorder,
    events_sent: Registered<EventsSent>,
}

impl TaskTransformOutput {
    async fn send(&mut self, mut events: EventArray) -> crate::Result<()> {
        for event in events.iter_events_mut() {
            update_runtime_schema_definition(event, &self.output_id, &self.schema_definition_map);
        }
        let now = Instant::now();
        self.latency_recorder.on_send(&mut events, now);
        self.events_sent.emit(CountByteSize(
            events.len(),
            events.estimated_json_encoded_size_of(),
        ));
        self.fanout.send(events, Some(now)).await
    }
}

/// Sends the arrays of a task transform's output stream.
///
/// When the stream already has its next array ready, the current one is sent from its own task,
/// as in [`Runner::run_inline`].
async fn run_task_transform(
    stream: impl Stream<Item = EventArray> + Send,
    output: TaskTransformOutput,
    utilization: UtilizationComponentSender,
) -> Result<(), TaskError> {
    let mut stream = pin!(stream.fuse());
    // `None` while a send runs on its own task, which hands it back.
    let mut output = Some(output);
    let mut sending: Option<Offloaded<crate::Result<TaskTransformOutput>>> = None;
    let mut next_events = None;
    // Control messages are also applied while waiting for events, so that removing or pausing a
    // sink drops its sender even if no further events arrive.
    let mut control_channel_open = true;
    loop {
        let events = if let Some(events) = next_events.take() {
            events
        } else {
            tokio::select! {
                biased;

                open = output
                    .as_mut()
                    .expect("no send in flight while waiting for events")
                    .fanout
                    .recv_control_message(), if control_channel_open => {
                    control_channel_open = open;
                    continue;
                }
                // The stream may do work without its input being ready, e.g. on a timer, so any
                // wait ends when it is polled.
                events = poll_fn(|cx| {
                    utilization.stop_wait();
                    stream.as_mut().poll_next(cx)
                }) => match events {
                    Some(events) => events,
                    None => return Ok(()),
                },
            }
        };

        // Polling the stream runs the transform, so this overlaps with the previous send.
        next_events = stream.next().now_or_never().flatten();

        if let Some(send) = sending.take() {
            let sent_output = utilization
                .wait_on(send)
                .await
                .map_err(TaskError::from)?
                .map_err(TaskError::wrapped)?;
            output = Some(sent_output);
        }
        let mut current = output.take().expect("previous send completed");

        if next_events.is_some() {
            sending = Some(
                Offloaded::spawn(async move { current.send(events).await.map(|()| current) }).await,
            );
        } else {
            utilization
                .wait_on(current.send(events))
                .await
                .map_err(TaskError::wrapped)?;
            output = Some(current);
        }
    }
}

/// Times `future` with `cpu_ns` when CPU usage measurement is enabled for the component.
fn cpu_timed_if<F: Future>(future: F, cpu_ns: Option<Counter>) -> Either<CpuTimedFuture<F>, F> {
    match cpu_ns {
        Some(counter) => Either::Left(future.cpu_timed(counter)),
        None => Either::Right(future),
    }
}

/// Makes `cpu_ns` inheritable by tasks spawned from `future` when CPU usage measurement is
/// enabled for the component, without timing `future` itself.
fn cpu_scoped_if<F: Future>(future: F, cpu_ns: Option<Counter>) -> Either<CpuScopedFuture<F>, F> {
    match cpu_ns {
        Some(counter) => Either::Left(future.cpu_scoped(counter)),
        None => Either::Right(future),
    }
}

async fn run_source_output_pump(
    mut rx: LimitedReceiver<SourceSenderItem>,
    mut fanout: Fanout,
    source: Arc<ComponentKey>,
    source_type: &'static str,
) -> TaskResult {
    debug!("Source pump starting.");

    let mut control_channel_open = true;
    loop {
        tokio::select! {
            biased;
            // Process control messages (e.g. Remove/Pause) even when the source
            // is idle, so that config reloads can proceed without waiting for the
            // next event.
            alive = fanout.recv_control_message(), if control_channel_open => {
                control_channel_open = alive;
            }
            item = rx.next() => {
                match item {
                    Some(SourceSenderItem { events: mut array, send_reference }) => {
                        // Even though we have a `send_reference` timestamp above, that reference
                        // time is when the events were enqueued in the `SourceSender`, not when
                        // they were pulled out of the `rx` stream on this end. Since those times
                        // can be quite different (due to blocking inherent to the fanout send
                        // operation), we set the `last_transform_timestamp` to the current time
                        // instead to get an accurate reference for when the events started
                        // waiting for the first transform.
                        let now = Instant::now();
                        array.for_each_metadata_mut(|metadata| {
                            metadata.set_source_id(Arc::clone(&source));
                            metadata.set_source_type(source_type);
                            metadata.set_last_transform_timestamp(now);
                        });
                        fanout
                            .send(array, Some(send_reference))
                            .await
                            .map_err(|e| {
                                debug!("Source pump finished with an error.");
                                TaskError::wrapped(e)
                            })?;
                    }
                    None => break,
                }
            }
        }
    }

    debug!("Source pump finished normally.");
    Ok(TaskOutput::Source)
}

/// Reloads file based enrichment tables - not stateful ones
pub async fn reload_enrichment_tables(config: &Config) {
    let _enrichment_tables_load_guard = ENRICHMENT_TABLES_LOAD_LOCK.lock().await;
    let mut enrichment_tables = HashMap::new();
    // Build enrichment tables
    'tables: for (name, table_outer) in &config.enrichment_tables {
        let table_name = name.to_string();
        if ENRICHMENT_TABLES.needs_reload(&table_name)
            // Tables that can act as sinks are reloaded through topology
            && table_outer.as_sink(name).is_none()
        {
            let indexes = Some(ENRICHMENT_TABLES.index_fields(&table_name));

            let mut table = match table_outer.inner.build(&config.global, None).await {
                Ok(table) => table,
                Err(error) => {
                    error!("Enrichment table \"{name}\" reload failed: {error}");
                    continue;
                }
            };

            if let Some(indexes) = indexes {
                for (case, index) in indexes {
                    match table
                        .add_index(case, &index.iter().map(AsRef::as_ref).collect::<Vec<_>>())
                    {
                        Ok(_) => (),
                        Err(error) => {
                            // If there is an error adding an index we do not want to use the reloaded
                            // data, the previously loaded data will still need to be used.
                            // Just report the error and continue.
                            error!(
                                message = "Unable to add index to reloaded enrichment table.",
                                table = ?name.to_string(),
                                %error
                            );
                            continue 'tables;
                        }
                    }
                }
            }

            enrichment_tables.insert(table_name, table);
        }
    }

    ENRICHMENT_TABLES.load(enrichment_tables);
    ENRICHMENT_TABLES.finish_load();
}

pub struct TopologyPieces {
    pub(super) inputs: HashMap<ComponentKey, (BufferSender<EventArray>, Inputs<OutputId>)>,
    pub(crate) outputs: HashMap<ComponentKey, HashMap<Option<String>, fanout::ControlChannel>>,
    pub(super) tasks: HashMap<ComponentKey, Task>,
    pub(crate) source_tasks: HashMap<ComponentKey, Task>,
    pub(super) healthchecks: HashMap<ComponentKey, Task>,
    pub(crate) shutdown_coordinator: SourceShutdownCoordinator,
    /// A copy of each source's shutdown signal, held by the topology until the source task's error
    /// is reported. The source counts as finished only once every copy is dropped, so the error is
    /// always observable by then.
    pub(crate) source_shutdown_guards: HashMap<ComponentKey, ShutdownSignal>,
    pub(crate) detach_triggers: HashMap<ComponentKey, Trigger>,
    pub(crate) metrics_storage: MetricsStorage,
    pub(crate) utilization: Option<(UtilizationEmitter, UtilizationRegistry)>,
}

/// Builder for constructing `TopologyPieces` with a fluent API.
///
/// # Examples
///
/// ```ignore
/// let pieces = TopologyPiecesBuilder::new(&config, &diff)
///     .with_buffers(buffers)
///     .with_extra_context(extra_context)
///     .build()
///     .await?;
/// ```
pub struct TopologyPiecesBuilder<'a> {
    config: &'a Config,
    diff: &'a ConfigDiff,
    buffers: HashMap<ComponentKey, BuiltBuffer>,
    extra_context: ExtraContext,
    utilization_registry: Option<UtilizationRegistry>,
}

impl<'a> TopologyPiecesBuilder<'a> {
    /// Creates a new builder with required parameters.
    #[must_use]
    pub fn new(config: &'a Config, diff: &'a ConfigDiff) -> Self {
        Self {
            config,
            diff,
            buffers: HashMap::new(),
            extra_context: ExtraContext::default(),
            utilization_registry: None,
        }
    }

    /// Sets the buffers for the topology.
    #[must_use]
    pub fn with_buffers(mut self, buffers: HashMap<ComponentKey, BuiltBuffer>) -> Self {
        self.buffers = buffers;
        self
    }

    /// Sets the extra context for the topology.
    #[must_use]
    pub fn with_extra_context(mut self, extra_context: ExtraContext) -> Self {
        self.extra_context = extra_context;
        self
    }

    /// Sets the utilization registry for the topology.
    #[must_use]
    pub fn with_utilization_registry(mut self, registry: Option<UtilizationRegistry>) -> Self {
        self.utilization_registry = registry;
        self
    }

    /// Builds the topology pieces, returning errors if any occur.
    ///
    /// Use this method when you need to handle errors explicitly,
    /// such as in tests or validation code.
    /// # Errors
    ///
    /// Returns the accumulated errors if any topology component cannot be built.
    pub async fn build(self) -> Result<TopologyPieces, Vec<String>> {
        Builder::new(
            self.config,
            self.diff,
            self.buffers,
            self.extra_context,
            self.utilization_registry,
        )
        .build()
        .await
    }

    /// Builds the topology pieces, logging any errors that occur.
    ///
    /// Use this method for runtime configuration loading where
    /// errors should be logged and execution should continue.
    pub async fn build_or_log_errors(self) -> Option<TopologyPieces> {
        match self.build().await {
            Err(errors) => {
                for error in errors {
                    error!(message = "Configuration error.", %error, internal_log_rate_limit = false);
                }
                None
            }
            Ok(new_pieces) => Some(new_pieces),
        }
    }
}

impl TopologyPieces {
    pub async fn build_or_log_errors(
        config: &Config,
        diff: &ConfigDiff,
        buffers: HashMap<ComponentKey, BuiltBuffer>,
        extra_context: ExtraContext,
        utilization_registry: Option<UtilizationRegistry>,
    ) -> Option<Self> {
        TopologyPiecesBuilder::new(config, diff)
            .with_buffers(buffers)
            .with_extra_context(extra_context)
            .with_utilization_registry(utilization_registry)
            .build_or_log_errors()
            .await
    }

    /// Builds only the new pieces, and doesn't check their topology.
    ///
    /// # Errors
    ///
    /// Returns the accumulated errors if any topology component cannot be built.
    pub async fn build(
        config: &super::Config,
        diff: &ConfigDiff,
        buffers: HashMap<ComponentKey, BuiltBuffer>,
        extra_context: ExtraContext,
        utilization_registry: Option<UtilizationRegistry>,
    ) -> Result<Self, Vec<String>> {
        TopologyPiecesBuilder::new(config, diff)
            .with_buffers(buffers)
            .with_extra_context(extra_context)
            .with_utilization_registry(utilization_registry)
            .build()
            .await
    }
}

const fn filter_events_type(events: &EventArray, data_type: DataType) -> bool {
    match events {
        EventArray::Logs(_) => data_type.contains(DataType::Log),
        EventArray::Metrics(_) => data_type.contains(DataType::Metric),
        EventArray::Traces(_) => data_type.contains(DataType::Trace),
    }
}

#[derive(Debug, Clone)]
struct TransformNode {
    key: ComponentKey,
    typetag: &'static str,
    inputs: Inputs<OutputId>,
    input_details: Input,
    outputs: Vec<TransformOutput>,
    enable_concurrency: bool,
    cpu_ns: Option<Counter>,
}

impl TransformNode {
    pub(crate) fn from_parts(
        key: ComponentKey,
        context: &TransformContext,
        transform: &TransformOuter<OutputId>,
        schema_definition: &[(OutputId, Definition)],
        cpu_ns: Option<Counter>,
    ) -> Self {
        Self {
            key,
            typetag: transform.inner.get_component_name(),
            inputs: transform.inputs.clone(),
            input_details: transform.inner.input(),
            outputs: transform.inner.outputs(context, schema_definition),
            enable_concurrency: transform.inner.enable_concurrency(),
            cpu_ns,
        }
    }
}

struct Runner {
    transform: Arc<dyn ErasedSyncTransform>,
    input_rx: Option<BufferReceiver<EventArray>>,
    input_type: DataType,
    output: RunnerOutput,
    timer_tx: UtilizationComponentSender,
    events_received: Registered<EventsReceived>,
}

/// Output side of a [`Runner`], which `run_inline` may move to its own task.
struct RunnerOutput {
    outputs: TransformOutputs,
    latency_recorder: LatencyRecorder,
}

impl RunnerOutput {
    async fn send(&mut self, outputs_buf: &mut TransformOutputsBuf) -> crate::Result<()> {
        let now = Instant::now();
        outputs_buf.for_each_array_mut(|array| self.latency_recorder.on_send(array, now));
        self.outputs.send(outputs_buf).await
    }
}

impl Runner {
    fn new(
        transform: Arc<dyn ErasedSyncTransform>,
        input_rx: BufferReceiver<EventArray>,
        timer_tx: UtilizationComponentSender,
        input_type: DataType,
        outputs: TransformOutputs,
        latency_recorder: LatencyRecorder,
    ) -> Self {
        Self {
            transform,
            input_rx: Some(input_rx),
            input_type,
            output: RunnerOutput {
                outputs,
                latency_recorder,
            },
            timer_tx,
            events_received: register(EventsReceived),
        }
    }

    fn on_events_received(&mut self, events: &EventArray) {
        self.timer_tx.try_send_stop_wait();

        self.events_received.emit(CountByteSize(
            events.len(),
            events.estimated_json_encoded_size_of(),
        ));
    }

    async fn send_outputs(&mut self, outputs_buf: &mut TransformOutputsBuf) -> crate::Result<()> {
        self.timer_tx.try_send_start_wait();
        self.output.send(outputs_buf).await
    }

    /// Runs the transform on this task, one input array at a time.
    ///
    /// When the next input array is already available, the outputs are sent from their own task
    /// while the transform processes it, so that sending doesn't hold back the transform. At most
    /// one send runs at a time, which keeps outputs in order and propagates backpressure.
    /// Otherwise the outputs are sent from this task, which would wait for input anyway.
    async fn run_inline(self) -> TaskResult {
        // 128 is an arbitrary, smallish constant
        const INLINE_BATCH_SIZE: usize = 128;

        let Self {
            transform,
            input_rx,
            input_type,
            output,
            timer_tx,
            events_received,
        } = self;

        let mut outputs_buf = output.outputs.new_buf_with_capacity(INLINE_BATCH_SIZE);
        let mut spare_buf = None;
        let mut executor = transform.create_executor();

        let mut input_rx = input_rx
            .expect("can't run runner twice")
            .into_stream()
            .filter(move |events| ready(filter_events_type(events, input_type)))
            .fuse();

        // `None` while a send runs on its own task, which hands it back with the buffer it sent.
        let mut output = Some(output);
        let mut sending: Option<Offloaded<crate::Result<(RunnerOutput, TransformOutputsBuf)>>> =
            None;
        let mut next_events = None;
        let mut control_channels_open = true;

        timer_tx.try_send_start_wait();
        loop {
            let events = if let Some(events) = next_events.take() {
                events
            } else {
                tokio::select! {
                    biased;

                    open = output
                        .as_mut()
                        .expect("no send in flight while waiting for input")
                        .outputs
                        .recv_control_message(), if control_channels_open => {
                        control_channels_open = open;
                        continue;
                    }
                    events = input_rx.next() => {
                        let Some(events) = events else {
                            break;
                        };
                        timer_tx.try_send_stop_wait();
                        events
                    }
                }
            };
            events_received.emit(CountByteSize(
                events.len(),
                events.estimated_json_encoded_size_of(),
            ));
            executor.transform_all(events, &mut outputs_buf);

            if let Some(send) = sending.take() {
                let (sent_output, sent_buf) = timer_tx
                    .wait_on(send)
                    .await
                    .map_err(TaskError::from)?
                    .map_err(TaskError::wrapped)?;
                output = Some(sent_output);
                spare_buf = Some(sent_buf);
            }
            let mut current = output.take().expect("previous send completed");

            next_events = input_rx.next().now_or_never().flatten();
            if next_events.is_some() && !outputs_buf.is_empty() {
                let mut buf = spare_buf
                    .take()
                    .unwrap_or_else(|| current.outputs.new_buf_with_capacity(INLINE_BATCH_SIZE));
                std::mem::swap(&mut buf, &mut outputs_buf);
                sending = Some(
                    Offloaded::spawn(async move {
                        current.send(&mut buf).await.map(|()| (current, buf))
                    })
                    .await,
                );
            } else {
                timer_tx.try_send_start_wait();
                current
                    .send(&mut outputs_buf)
                    .await
                    .map_err(TaskError::wrapped)?;
                output = Some(current);
            }
        }

        Ok(TaskOutput::Transform)
    }

    async fn run_concurrently(mut self) -> TaskResult {
        let input_rx = self
            .input_rx
            .take()
            .expect("can't run runner twice")
            .into_stream()
            .filter(move |events| ready(filter_events_type(events, self.input_type)));

        let mut input_rx =
            super::ready_arrays::ReadyArrays::with_capacity(input_rx, ready_array_capacity());

        let mut in_flight = FuturesOrdered::new();
        let mut shutting_down = false;
        let mut control_channels_open = true;

        self.timer_tx.try_send_start_wait();
        loop {
            tokio::select! {
                biased;

                result = in_flight.next(), if !in_flight.is_empty() => {
                    match result {
                        Some(Ok(mut outputs_buf)) => {
                            self.send_outputs(&mut outputs_buf).await
                                .map_err(TaskError::wrapped)?;
                        }
                        Some(Err(error)) => return Err(TaskError::from(error)),
                        None => unreachable!("bad poll"),
                    }
                }

                // Disabled once input ends, so that the `else` branch can end the loop.
                open = self.output.outputs.recv_control_message(), if control_channels_open && !shutting_down => {
                    control_channels_open = open;
                }

                input_arrays = input_rx.next(), if in_flight.len() < *TRANSFORM_CONCURRENCY_LIMIT && !shutting_down => {
                    if let Some(input_arrays) = input_arrays {
                        let mut len = 0;
                        for events in &input_arrays {
                            self.on_events_received(events);
                            len += events.len();
                        }

                        let transform_template = Arc::clone(&self.transform);
                        let mut outputs_buf = self.output.outputs.new_buf_with_capacity(len);
                        let task = spawn_timed(async move {
                            transform_template.transform_batch(input_arrays, &mut outputs_buf);
                            outputs_buf
                        });
                        in_flight.push_back(task);
                    } else {
                        shutting_down = true;
                    }
                }

                else => {
                    if shutting_down {
                        break
                    }
                }
            }
        }

        Ok(TaskOutput::Transform)
    }
}
