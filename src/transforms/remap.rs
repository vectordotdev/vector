use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use snafu::{ResultExt, Snafu};
use vector_lib::{
    TimeZone,
    codecs::MetricTagValues,
    compile_vrl,
    config::LogNamespace,
    configurable::configurable_component,
    enrichment::TableRegistry,
    internal_event::emit,
    lookup::{PathPrefix, metadata_path, owned_value_path},
    schema::Definition,
};
use vector_vrl_functions::set_semantic_meaning::MeaningList;
use vector_vrl_metrics::MetricsStorage;
use vrl::{
    compiler::{
        CompileConfig, ExpressionError, Program, TypeState, VrlRuntime,
        runtime::{Runtime, Terminate},
        state::{ExternalEnv, LocalEnv},
    },
    diagnostic::{DiagnosticMessage, Note},
    path,
    path::ValuePath,
    value::{Kind, Value},
};

use crate::{
    Result,
    config::{
        ComponentKey, DataType, Input, OutputId, TransformConfig, TransformContext,
        TransformOutput, log_schema,
    },
    event::{Event, LogEvent, TargetEvents, VrlTarget},
    format_vrl_diagnostics,
    internal_events::{RemapMappingAbort, RemapMappingError},
    schema,
    transforms::{StatefulTransform, Transform, TransformOutputsBuf},
};

const DROPPED: &str = "dropped";
type CacheKey = (TableRegistry, schema::Definition);
// Share the compilation across schema queries without cloning the expression tree.
// Runtime builds still compile independently on a fresh config clone.
type CacheValue = Arc<(Program, String, MeaningList, OnceLock<(Kind, Kind)>)>;

/// Configuration for the `remap` transform.
#[configurable_component(transform(
    "remap",
    "Modify your observability data as it passes through your topology using Vector Remap Language (VRL)."
))]
#[derive(Default, derive_more::Debug)]
#[serde(deny_unknown_fields)]
pub struct RemapConfig {
    /// The [Vector Remap Language][vrl] (VRL) program to execute for each event.
    ///
    /// [vrl]: https://vector.dev/docs/reference/vrl
    #[configurable(
        required_one_of = "program",
        metadata(
            docs::examples = ". = parse_json!(.message)\n.new_field = \"new value\"\n.status = to_int!(.status)\n.duration = parse_duration!(.duration, \"s\")\n.new_name = del(.old_name)",
            docs::syntax_override = "vrl_program"
        )
    )]
    pub source: Option<String>,

    /// File path to the [Vector Remap Language][vrl] (VRL) program to execute for each event.
    ///
    /// If a relative path is provided, its root is the current working directory.
    ///
    /// [vrl]: https://vector.dev/docs/reference/vrl
    #[configurable(required_one_of = "program")]
    pub file: Option<PathBuf>,

    /// File paths to the [Vector Remap Language][vrl] (VRL) programs to execute for each event.
    ///
    /// If a relative path is provided, its root is the current working directory.
    ///
    /// [vrl]: https://vector.dev/docs/reference/vrl
    #[configurable(required_one_of = "program")]
    pub files: Option<Vec<PathBuf>>,

    /// When set to `single`, metric tag values are exposed as single strings, the
    /// same as they were before this config option. Tags with multiple values show the last assigned value, and null values
    /// are ignored.
    ///
    /// When set to `full`, all metric tags are exposed as arrays of either string or null
    /// values.
    ///
    /// When set to `auto`, single-value tags are exposed as strings and multi-value tags as
    /// arrays. Writes follow the same convention -- assigning a string or null produces a
    /// single tag, assigning an array produces a multi-value tag. This preserves the
    /// underlying shape of metrics that mix single- and multi-value tags.
    #[serde(default)]
    pub metric_tag_values: MetricTagValues,

    /// The name of the timezone to apply to timestamp conversions that do not contain an explicit
    /// time zone.
    ///
    /// This overrides the [global `timezone`][global_timezone] option. The time zone name may be
    /// any name in the [TZ database][tz_database], or `local` to indicate system local time.
    ///
    /// [global_timezone]: https://vector.dev/docs/reference/configuration//global-options#timezone
    /// [tz_database]: https://en.wikipedia.org/wiki/List_of_tz_database_time_zones
    #[serde(default)]
    pub timezone: Option<TimeZone>,

    /// Drops any event that encounters an error during processing.
    ///
    /// Normally, if a VRL program encounters an error when processing an event, the original,
    /// unmodified event is sent downstream. In some cases, you may not want to send the event
    /// any further, such as if certain transformation or enrichment is strictly required. Setting
    /// `drop_on_error` to `true` allows you to ensure these events do not get processed any
    /// further.
    ///
    /// Additionally, dropped events can potentially be diverted to a specially named output for
    /// further logging and analysis by setting `reroute_dropped`.
    #[serde(default = "crate::serde::default_false")]
    #[configurable(metadata(docs::human_name = "Drop Event on Error"))]
    pub drop_on_error: bool,

    /// Drops any event that is manually aborted during processing.
    ///
    /// If a VRL program is manually aborted (using [`abort`][vrl_docs_abort]) when
    /// processing an event, this option controls whether the original, unmodified event is sent
    /// downstream without any modifications or if it is dropped.
    ///
    /// Additionally, dropped events can potentially be diverted to a specially-named output for
    /// further logging and analysis by setting `reroute_dropped`.
    ///
    /// [vrl_docs_abort]: https://vector.dev/docs/reference/vrl/expressions/#abort
    #[serde(default = "crate::serde::default_true")]
    #[configurable(metadata(docs::human_name = "Drop Event on Abort"))]
    pub drop_on_abort: bool,

    /// Reroutes dropped events to a named output instead of halting processing on them.
    ///
    /// When using `drop_on_error` or `drop_on_abort`, events that are "dropped" are processed no
    /// further. In some cases, it may be desirable to keep the events around for further analysis,
    /// debugging, or retrying.
    ///
    /// In these cases, `reroute_dropped` can be set to `true` which forwards the original event
    /// to a specially-named output, `dropped`. The original event is annotated with additional
    /// fields describing why the event was dropped.
    #[serde(default = "crate::serde::default_false")]
    #[configurable(metadata(docs::human_name = "Reroute Dropped Events"))]
    pub reroute_dropped: bool,

    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    pub runtime: VrlRuntime,

    #[configurable(metadata(docs::hidden))]
    #[serde(skip)]
    #[debug(skip)]
    /// Cache can't be `BTreeMap` or `HashMap` because of `TableRegistry`, which doesn't allow us to inspect tables inside it.
    /// And even if we allowed the inspection, the tables can be huge, resulting in a long comparison or hash computation
    /// while using `Vec` allows us to use just a shallow comparison
    pub cache: Mutex<Vec<(CacheKey, std::result::Result<CacheValue, String>)>>,
}

impl Clone for RemapConfig {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            file: self.file.clone(),
            files: self.files.clone(),
            metric_tag_values: self.metric_tag_values,
            timezone: self.timezone,
            drop_on_error: self.drop_on_error,
            drop_on_abort: self.drop_on_abort,
            reroute_dropped: self.reroute_dropped,
            runtime: self.runtime,
            cache: Mutex::new(Vec::default()),
        }
    }
}

impl RemapConfig {
    fn compile_vrl_program(
        &self,
        enrichment_tables: TableRegistry,
        metrics_storage: MetricsStorage,
        merged_schema_definition: schema::Definition,
    ) -> Result<CacheValue> {
        if let Some((_, res)) = self
            .cache
            .lock()
            .expect("Data poisoned")
            .iter()
            .find(|v| v.0.0 == enrichment_tables && v.0.1 == merged_schema_definition)
        {
            return res.clone().map_err(Into::into);
        }

        let source = match (&self.source, &self.file, &self.files) {
            (Some(source), None, None) => source.to_owned(),
            (None, Some(path), None) => Self::read_file(path)?,
            (None, None, Some(paths)) => {
                let mut combined_source = String::new();
                for path in paths {
                    let content = Self::read_file(path)?;
                    combined_source.push_str(&content);
                    combined_source.push('\n');
                }
                combined_source
            }
            _ => return Err(Box::new(BuildError::SourceAndOrFileOrFiles)),
        };

        let state = TypeState {
            local: LocalEnv::default(),
            external: ExternalEnv::new_with_kind(
                merged_schema_definition.event_kind().clone(),
                merged_schema_definition.metadata_kind().clone(),
            ),
        };
        let mut config = CompileConfig::default();

        config.set_custom(enrichment_tables.clone());
        config.set_custom(metrics_storage);
        config.set_custom(MeaningList::default());

        #[cfg(test)]
        tests::COMPILATIONS.set(tests::COMPILATIONS.get() + 1);
        let res = compile_vrl(&source, &vector_vrl_functions::all(), &state, config)
            .map_err(|diagnostics| format_vrl_diagnostics(&source, diagnostics))
            .map(|result| {
                Arc::new((
                    result.program,
                    format_vrl_diagnostics(&source, result.warnings),
                    result.config.get_custom::<MeaningList>().unwrap().clone(),
                    OnceLock::new(),
                ))
            });

        self.cache
            .lock()
            .expect("Data poisoned")
            .push(((enrichment_tables, merged_schema_definition), res.clone()));

        res.map_err(Into::into)
    }

    fn read_file(path: &PathBuf) -> Result<String> {
        let mut buffer = String::new();
        File::open(path)
            .with_context(|_| FileOpenFailedSnafu { path })?
            .read_to_string(&mut buffer)
            .with_context(|_| FileReadFailedSnafu { path })?;
        Ok(buffer)
    }
}

impl_generate_config_from_default!(RemapConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "remap")]
impl TransformConfig for RemapConfig {
    async fn build(&self, context: &TransformContext) -> Result<Transform> {
        let (transform, warnings) = match self.runtime {
            VrlRuntime::Ast => {
                // Cloning clears the schema-compilation cache before binding runtime state.
                let (remap, warnings) = Remap::new_ast(&self.clone(), context)?;
                (Transform::stateful(remap), warnings)
            }
        };

        // TODO: We could improve on this by adding support for non-fatal error
        // messages in the topology. This would make the topology responsible
        // for printing warnings (including potentially emitting metrics),
        // instead of individual transforms.
        if !warnings.is_empty() {
            warn!(message = "VRL compilation warning.", %warnings);
        }

        Ok(transform)
    }

    fn validate_with_context(
        &self,
        context: &TransformContext,
    ) -> std::result::Result<(), Vec<String>> {
        self.compile_vrl_program(
            context.enrichment_tables.clone(),
            context.metrics_storage.clone(),
            context.merged_schema_definition.clone(),
        )
        .map(|_| ())
        .map_err(|e| vec![e.to_string()])
    }

    fn input(&self) -> Input {
        Input::all()
    }

    fn outputs(
        &self,
        context: &TransformContext,
        input_definitions: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        let merged_definition: Definition = input_definitions
            .iter()
            .map(|(_output, definition)| definition.clone())
            .reduce(Definition::merge)
            .unwrap_or_else(Definition::any);

        // We need to compile the VRL program in order to know the schema definition output of this
        // transform. We ignore any compilation errors, as those are caught by the transform build
        // step.
        let compiled = self
            .compile_vrl_program(
                context.enrichment_tables.clone(),
                context.metrics_storage.clone(),
                merged_definition,
            )
            .ok();

        let mut dropped_definitions = HashMap::new();
        let mut default_definitions = HashMap::new();

        for (output_id, input_definition) in input_definitions {
            let default_definition = compiled.as_deref().map_or_else(
                || {
                    Definition::new_with_default_metadata(
                        // The program failed to compile, so it can "never" return a value
                        Kind::never(),
                        input_definition.log_namespaces().clone(),
                    )
                },
                |(program, _, meanings, kinds)| {
                    let (event, metadata) = kinds.get_or_init(|| {
                        #[cfg(test)]
                        tests::TYPE_TRAVERSALS.set(tests::TYPE_TRAVERSALS.get() + 1);
                        let state = program.final_type_info().state;
                        (
                            state.external.target_kind().clone(),
                            state.external.metadata_kind().clone(),
                        )
                    });
                    let mut new_type_def = Definition::new(
                        event.clone(),
                        metadata.clone(),
                        input_definition.log_namespaces().clone(),
                    );

                    for (id, path) in input_definition.meanings() {
                        // Attempt to copy over the meanings from the input definition.
                        // The function will fail if the meaning that now points to a field that no longer exists,
                        // this is fine since we will no longer want that meaning in the output definition.
                        new_type_def.try_with_meaning(path.clone(), id).ok();
                    }

                    // Apply any semantic meanings set in the VRL program
                    for (id, path) in &meanings.0 {
                        // currently only event paths are supported
                        new_type_def = new_type_def.with_meaning(path.clone(), id);
                    }
                    new_type_def
                },
            );

            // When a message is dropped and re-routed, we keep the original event, but also annotate
            // it with additional metadata.
            let dropped_definition = Definition::combine_log_namespaces(
                input_definition.log_namespaces(),
                input_definition.clone().with_event_field(
                    log_schema().metadata_key().expect("valid metadata key"),
                    Kind::object(BTreeMap::from([
                        ("reason".into(), Kind::bytes()),
                        ("message".into(), Kind::bytes()),
                        ("component_id".into(), Kind::bytes()),
                        ("component_type".into(), Kind::bytes()),
                        ("component_kind".into(), Kind::bytes()),
                    ])),
                    Some("metadata"),
                ),
                input_definition
                    .clone()
                    .with_metadata_field(&owned_value_path!("reason"), Kind::bytes(), None)
                    .with_metadata_field(&owned_value_path!("message"), Kind::bytes(), None)
                    .with_metadata_field(&owned_value_path!("component_id"), Kind::bytes(), None)
                    .with_metadata_field(&owned_value_path!("component_type"), Kind::bytes(), None)
                    .with_metadata_field(&owned_value_path!("component_kind"), Kind::bytes(), None),
            );

            default_definitions.insert(
                output_id.clone(),
                VrlTarget::modify_schema_definition_for_into_events(default_definition),
            );
            dropped_definitions.insert(
                output_id.clone(),
                VrlTarget::modify_schema_definition_for_into_events(dropped_definition),
            );
        }

        let default_output = TransformOutput::new(DataType::all_bits(), default_definitions);

        if self.reroute_dropped {
            vec![
                default_output,
                TransformOutput::new(DataType::all_bits(), dropped_definitions).with_port(DROPPED),
            ]
        } else {
            vec![default_output]
        }
    }

    fn enable_concurrency(&self) -> bool {
        true
    }

    fn output_ports(&self) -> Option<Vec<(Option<String>, DataType)>> {
        // The ports only depend on `reroute_dropped`, not on the program, so listing them does not
        // require compiling VRL. Keep this in sync with `outputs`.
        let mut ports = vec![(None, DataType::all_bits())];
        if self.reroute_dropped {
            ports.push((Some(DROPPED.to_owned()), DataType::all_bits()));
        }
        Some(ports)
    }

    fn files_to_watch(&self) -> Vec<&PathBuf> {
        self.file
            .iter()
            .chain(self.files.iter().flatten())
            .collect()
    }
}

#[derive(Debug)]
pub struct Remap<Runner>
where
    Runner: VrlRunner,
{
    component_key: Option<ComponentKey>,
    program: Program,
    timezone: TimeZone,
    drop_on_error: bool,
    drop_on_abort: bool,
    reroute_dropped: bool,
    runner: std::marker::PhantomData<fn() -> Runner>,
    metric_tag_values: MetricTagValues,
}

pub trait VrlRunner: Default {
    ///
    /// # Errors
    ///
    /// Returns an error if execution fails or the program aborts.
    fn run(
        &mut self,
        target: &mut VrlTarget,
        program: &Program,
        timezone: &TimeZone,
    ) -> std::result::Result<Value, Terminate>;
}

#[derive(Debug, Default)]
pub struct AstRunner {
    pub runtime: Runtime,
}

impl VrlRunner for AstRunner {
    fn run(
        &mut self,
        target: &mut VrlTarget,
        program: &Program,
        timezone: &TimeZone,
    ) -> std::result::Result<Value, Terminate> {
        let result = self.runtime.resolve(target, program, timezone);
        self.runtime.clear();
        result
    }
}

impl Remap<AstRunner> {
    ///
    /// # Errors
    ///
    /// Returns an error if the VRL program cannot be compiled.
    pub fn new_ast(
        config: &RemapConfig,
        context: &TransformContext,
    ) -> crate::Result<(Self, String)> {
        Self::new(config, context)
    }
}

impl<Runner> Remap<Runner>
where
    Runner: VrlRunner,
{
    ///
    /// # Errors
    ///
    /// Returns an error if the VRL program cannot be compiled.
    pub fn new(config: &RemapConfig, context: &TransformContext) -> crate::Result<(Self, String)> {
        let compiled = config.compile_vrl_program(
            context.enrichment_tables.clone(),
            context.metrics_storage.clone(),
            context.merged_schema_definition.clone(),
        )?;
        let (program, warnings, ..) = compiled.as_ref();

        Ok((
            Remap {
                component_key: context.key.clone(),
                program: program.clone(),
                timezone: config
                    .timezone
                    .unwrap_or_else(|| context.globals.timezone()),
                drop_on_error: config.drop_on_error,
                drop_on_abort: config.drop_on_abort,
                reroute_dropped: config.reroute_dropped,
                runner: std::marker::PhantomData,
                metric_tag_values: config.metric_tag_values,
            },
            warnings.clone(),
        ))
    }

    fn dropped_data(&self, reason: &str, error: &ExpressionError) -> serde_json::Value {
        let message = error
            .notes()
            .iter()
            .rfind(|note| matches!(note, Note::UserErrorMessage(_)))
            .map_or_else(|| error.to_string(), std::string::ToString::to_string);
        serde_json::json!({
                "reason": reason,
                "message": message,
                "component_id": self.component_key,
                "component_type": "remap",
                "component_kind": "transform",
        })
    }

    fn annotate_dropped(&self, event: &mut Event, reason: &str, error: &ExpressionError) {
        match event {
            Event::Log(log) => match log.namespace() {
                LogNamespace::Legacy => {
                    if let Some(metadata_key) = log_schema().metadata_key() {
                        log.insert(
                            (PathPrefix::Event, metadata_key.concat(path!("dropped"))),
                            self.dropped_data(reason, error),
                        );
                    }
                }
                LogNamespace::Vector => {
                    log.insert(
                        metadata_path!("vector", "dropped"),
                        self.dropped_data(reason, error),
                    );
                }
            },
            Event::Metric(metric) => {
                if let Some(metadata_key) = log_schema().metadata_key() {
                    metric.replace_tag(format!("{metadata_key}.dropped.reason"), reason.into());
                    metric.replace_tag(
                        format!("{metadata_key}.dropped.component_id"),
                        self.component_key
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                    );
                    metric.replace_tag(
                        format!("{metadata_key}.dropped.component_type"),
                        "remap".into(),
                    );
                    metric.replace_tag(
                        format!("{metadata_key}.dropped.component_kind"),
                        "transform".into(),
                    );
                }
            }
            Event::Trace(trace) => {
                trace.maybe_insert(log_schema().metadata_key_target_path(), || {
                    self.dropped_data(reason, error).into()
                });
            }
        }
    }

    fn run_vrl(
        &self,
        runner: &mut Runner,
        target: &mut VrlTarget,
    ) -> std::result::Result<Value, Terminate> {
        runner.run(target, &self.program, &self.timezone)
    }
}

impl<Runner> StatefulTransform for Remap<Runner>
where
    Runner: VrlRunner + Send + 'static,
{
    type State = Runner;

    fn new_state(&self) -> Runner {
        Runner::default()
    }

    fn transform(&self, runner: &mut Runner, event: Event, output: &mut TransformOutputsBuf) {
        // If a program can fail or abort at runtime and we know that we will still need to forward
        // the event in that case (either to the main output or `dropped`, depending on the
        // config), we need to clone the original event and keep it around, to allow us to discard
        // any mutations made to the event while the VRL program runs, before it failed or aborted.
        //
        // The `drop_on_{error, abort}` transform config allows operators to remove events from the
        // main output if they're failed or aborted, in which case we can skip the cloning, since
        // any mutations made by VRL will be ignored regardless. If they have configured
        // `reroute_dropped`, however, we still need to do the clone to ensure that we can forward
        // the event to the `dropped` output.
        //
        // A rejected metric edit can make a program that the compiler marked infallible fail at
        // runtime. Check both path lists because `del()` paths are tracked as queries, and skip
        // `%` paths because metadata edits are never rejected.
        let info = self.program.info();
        let forward_on_error = !self.drop_on_error || self.reroute_dropped;
        let forward_on_abort = !self.drop_on_abort || self.reroute_dropped;
        let can_fail = info.fallible
            || (matches!(event, Event::Metric(_))
                && info
                    .target_queries
                    .iter()
                    .chain(&info.target_assignments)
                    .any(|path| path.prefix == PathPrefix::Event));
        let original_event =
            if (can_fail && forward_on_error) || (info.abortable && forward_on_abort) {
                Some(event.clone())
            } else {
                None
            };

        let log_namespace = event
            .maybe_as_log()
            .map_or(LogNamespace::Legacy, LogEvent::namespace);

        let mut target = VrlTarget::new(event, self.program.info(), self.metric_tag_values.into());
        let result = self.run_vrl(runner, &mut target);

        match result {
            Ok(_) => match target.into_events(log_namespace) {
                TargetEvents::One(event) => push_default(event, output),
                TargetEvents::Logs(events) => events.for_each(|event| push_default(event, output)),
                TargetEvents::Traces(events) => {
                    events.for_each(|event| push_default(event, output));
                }
            },
            Err(Terminate::Interrupted) => {
                emit(RemapMappingError {
                    error: ExpressionError::Interrupted.to_string(),
                    event_dropped: true,
                });
            }
            Err(reason) => {
                let (reason, error, drop) = match reason {
                    Terminate::Abort(error) => ("abort", error, self.drop_on_abort),
                    Terminate::Error(error) => ("error", error, self.drop_on_error),
                    Terminate::Interrupted => unreachable!("interruptions are handled above"),
                };
                let forward = !drop || self.reroute_dropped;

                // The original is only kept when the compiler says the program can fail or abort.
                // If it fails anyway, there's nothing to forward, so drop the event instead.
                if forward && original_event.is_none() {
                    emit(RemapMappingError {
                        error: format!("{error} (internal error: no original event to forward)"),
                        event_dropped: true,
                    });
                    return;
                }

                // Only skip the log and the counters when the event actually goes to `dropped`,
                // not whenever `reroute_dropped` is set.
                if !(drop && self.reroute_dropped) {
                    if reason == "abort" {
                        emit(RemapMappingAbort {
                            event_dropped: drop,
                            error: &error,
                        });
                    } else {
                        emit(RemapMappingError {
                            error: error.to_string(),
                            event_dropped: drop,
                        });
                    }
                }

                if let Some(mut event) = original_event.filter(|_| forward) {
                    if drop {
                        self.annotate_dropped(&mut event, reason, &error);
                        push_dropped(event, output);
                    } else {
                        push_default(event, output);
                    }
                }
            }
        }
    }
}

#[inline]
fn push_default(event: Event, output: &mut TransformOutputsBuf) {
    output.push(None, event);
}

#[inline]
fn push_dropped(event: Event, output: &mut TransformOutputsBuf) {
    output.push(Some(DROPPED), event);
}

#[derive(Debug, Snafu)]
pub enum BuildError {
    #[snafu(display("must provide exactly one of `source` or `file` or `files` configuration"))]
    SourceAndOrFileOrFiles,

    #[snafu(display("Could not open vrl program {:?}: {}", path, source))]
    FileOpenFailed { path: PathBuf, source: io::Error },
    #[snafu(display("Could not read vrl program {:?}: {}", path, source))]
    FileReadFailed { path: PathBuf, source: io::Error },
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        collections::{HashMap, HashSet},
        fs,
        sync::Arc,
    };

    use chrono::DateTime;
    use indoc::{formatdoc, indoc};
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use vector_lib::{config::GlobalOptions, event::EventMetadata, metric_tags};
    use vrl::{event_path, objectmap, value::kind::Collection};

    use super::*;
    use crate::{
        config::{ConfigBuilder, ConfigDiff, build_unit_tests},
        event::{
            LogEvent, Metric, TraceEvent, TraceLayout, Value,
            metric::{MetricKind, MetricValue, StatisticKind},
        },
        metrics::Controller,
        schema,
        test_util::{
            components::{
                COMPONENT_MULTIPLE_OUTPUTS_TESTS, assert_transform_compliance, init_test,
            },
            mock::{backpressure_sink, backpressure_source},
        },
        topology::builder::TopologyPiecesBuilder,
        transforms::{OutputBuffer, test::create_topology},
    };

    // These tests build synchronously on the calling test thread.
    thread_local! {
        pub(super) static COMPILATIONS: Cell<usize> = const { Cell::new(0) };
        pub(super) static TYPE_TRAVERSALS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn schema_queries_share_the_compilation_and_infer_types_lazily() {
        let config = RemapConfig {
            source: Some(".x = 42".to_owned()),
            ..Default::default()
        };
        let context = TransformContext::default();
        let compile = || {
            config
                .compile_vrl_program(
                    context.enrichment_tables.clone(),
                    context.metrics_storage.clone(),
                    context.merged_schema_definition.clone(),
                )
                .unwrap()
        };
        let first = compile();
        let (_, _, _, kinds) = first.as_ref();
        config.validate_with_context(&context).unwrap();
        assert!(kinds.get().is_none());
        config.outputs(
            &context,
            &[(OutputId::dummy(), context.merged_schema_definition.clone())],
        );
        assert!(kinds.get().is_some());
        assert!(Arc::ptr_eq(&first, &compile()));
    }

    #[tokio::test]
    async fn final_types_are_inferred_once_per_remap_during_a_build() {
        let config = |source: &str| RemapConfig {
            source: Some(source.to_owned()),
            ..Default::default()
        };
        for enabled in [false, true] {
            let mut builder = ConfigBuilder::default();
            builder.schema.enabled = enabled;
            builder.add_source("input", backpressure_source(&Arc::default()));
            // Discover branch outputs before the branches themselves are built.
            builder.add_transform("join", &["left", "right"], config(".joined = true"));
            builder.add_transform("left", &["input"], config(".side = 1"));
            builder.add_transform("right", &["input"], config(".side = 2"));
            builder.add_sink("sink", &["join"], backpressure_sink(1));
            let topology = builder.build().unwrap();
            let diff = ConfigDiff::initial(&topology);
            COMPILATIONS.set(0);
            TYPE_TRAVERSALS.set(0);
            Box::pin(TopologyPiecesBuilder::new(&topology, &diff).build())
                .await
                .unwrap();

            // Each runtime must still bind its own program.
            assert_eq!(COMPILATIONS.get(), 6);
            assert_eq!(TYPE_TRAVERSALS.get(), 3);
        }
    }

    #[test]
    fn cached_types_keep_per_input_meanings_and_namespaces() {
        let remap = RemapConfig {
            source: Some(
                r#"del(.old)
            .new = "ok"
            set_semantic_meaning(.new, "added")"#
                    .to_owned(),
            ),
            ..Default::default()
        };
        let context = TransformContext::default();
        let inputs = [LogNamespace::Legacy, LogNamespace::Vector].map(|namespace| {
            let id: OutputId = match namespace {
                LogNamespace::Legacy => "legacy".into(),
                LogNamespace::Vector => "vector".into(),
            };
            let definition =
                Definition::new_with_default_metadata(Kind::object(BTreeMap::new()), [namespace])
                    .with_event_field(&owned_value_path!("old"), Kind::bytes(), Some("removed"))
                    .with_event_field(&owned_value_path!("keep"), Kind::bytes(), Some("kept"));
            (id, definition)
        });
        TYPE_TRAVERSALS.set(0);
        for enabled in [true, false] {
            let schemas = remap.outputs(&context, &inputs)[0].schema_definitions(enabled);
            for (id, input) in &inputs {
                let output = &schemas[id];
                assert_eq!(output.log_namespaces(), input.log_namespaces());
                assert_eq!(output.meaning_path("kept"), input.meaning_path("kept"));
                assert!(output.meaning_path("added").is_some());
                assert!(output.meaning_path("removed").is_none());
            }
        }
        assert_eq!(TYPE_TRAVERSALS.get(), 1);
        remap.outputs(&context, &inputs[..1]);
        assert_eq!(TYPE_TRAVERSALS.get(), 2);
        // The clone starts empty, and populating it leaves the original cache intact.
        let mut cloned = remap.clone();
        assert!(cloned.cache.get_mut().unwrap().is_empty());
        cloned.outputs(&context, &inputs);
        remap.outputs(&context, &inputs);
        assert_eq!(TYPE_TRAVERSALS.get(), 3);
    }

    #[tokio::test]
    async fn schema_inference_does_not_bind_the_runtime_metric_store() {
        let config = RemapConfig {
            source: Some(r#".metric = get_vector_metric("test_metric")"#.to_owned()),
            ..Default::default()
        };
        let mut context = TransformContext::default();
        let set_metric = |storage: &MetricsStorage, value| {
            storage.cache.store(Arc::new(vec![Metric::new(
                "test_metric",
                MetricKind::Absolute,
                MetricValue::Gauge { value },
            )]));
        };
        set_metric(&context.metrics_storage, 1.0);
        config.outputs(
            &context,
            &[(OutputId::dummy(), context.merged_schema_definition.clone())],
        );
        context.metrics_storage = MetricsStorage::default();
        let Transform::Synchronous(transform) = config.build(&context).await.unwrap() else {
            panic!("expected synchronous remap");
        };
        set_metric(&context.metrics_storage, 2.0);
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
            1,
        );
        transform
            .create_executor()
            .transform_all(Event::from(LogEvent::from("test")).into(), &mut outputs);
        let log = outputs.drain().next().unwrap().into_log();
        assert_eq!(
            log.get(event_path!("metric", "value")),
            Some(&Value::from(2.0))
        );
    }

    #[tokio::test]
    async fn cached_output_types_do_not_hide_missing_runtime_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.vrl");
        let context = TransformContext::default();
        let inputs = [(OutputId::dummy(), context.merged_schema_definition.clone())];
        for config in [
            RemapConfig {
                file: Some(path.clone()),
                ..Default::default()
            },
            RemapConfig {
                files: Some(vec![path.clone()]),
                ..Default::default()
            },
        ] {
            fs::write(&path, ".x = true").unwrap();
            let before = config.outputs(&context, &inputs)[0].schema_definitions(true);
            fs::remove_file(&path).unwrap();
            assert!(config.build(&context).await.is_err());
            let after = config.outputs(&context, &inputs)[0].schema_definitions(true);
            assert_eq!(before, after);
            fs::write(&path, ".x = false").unwrap();
            config.build(&context).await.unwrap();
        }
    }

    fn test_default_schema_definition() -> schema::Definition {
        schema::Definition::empty_legacy_namespace().with_event_field(
            &owned_value_path!("a default field"),
            Kind::integer().or_bytes(),
            Some("default"),
        )
    }

    fn test_dropped_schema_definition() -> schema::Definition {
        schema::Definition::empty_legacy_namespace().with_event_field(
            &owned_value_path!("a dropped field"),
            Kind::boolean().or_null(),
            Some("dropped"),
        )
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "Test constructors own their configuration."
    )]
    fn remap_with_runner<Runner: VrlRunner>(config: RemapConfig) -> Result<Remap<Runner>> {
        let schema_definitions = HashMap::from([
            (
                None,
                [("source".into(), test_default_schema_definition())].into(),
            ),
            (
                Some(DROPPED.to_owned()),
                [("source".into(), test_dropped_schema_definition())].into(),
            ),
        ]);

        Remap::new(&config, &TransformContext::new_test(schema_definitions)).map(|(remap, _)| remap)
    }

    #[test]
    fn output_ports_match_outputs() {
        let sources = [
            ".foo = \"bar\"",
            // The ports must not depend on whether the program compiles.
            "this is not valid VRL",
        ];
        for reroute_dropped in [false, true] {
            for source in sources {
                let conf = RemapConfig {
                    source: Some(source.to_string()),
                    reroute_dropped,
                    ..Default::default()
                };
                let expected = conf
                    .outputs(
                        &TransformContext::default(),
                        &[(OutputId::dummy(), test_default_schema_definition())],
                    )
                    .into_iter()
                    .map(|output| (output.port, output.ty))
                    .collect::<Vec<_>>();

                assert_eq!(
                    conf.output_ports(),
                    Some(expected),
                    "reroute_dropped: {reroute_dropped}, source: {source}"
                );
            }
        }
    }

    fn remap(config: RemapConfig) -> Result<Remap<AstRunner>> {
        remap_with_runner(config)
    }

    #[derive(Default)]
    struct InterruptingRunner;

    impl VrlRunner for InterruptingRunner {
        fn run(
            &mut self,
            _: &mut VrlTarget,
            _: &Program,
            _: &TimeZone,
        ) -> std::result::Result<Value, Terminate> {
            Err(Terminate::Interrupted)
        }
    }

    /// Fails the first event, even if the program can't fail, then runs the program normally.
    #[derive(Default)]
    struct FailFirstRunner {
        failed: bool,
        runner: AstRunner,
    }

    impl VrlRunner for FailFirstRunner {
        fn run(
            &mut self,
            target: &mut VrlTarget,
            program: &Program,
            timezone: &TimeZone,
        ) -> std::result::Result<Value, Terminate> {
            if self.failed {
                self.runner.run(target, program, timezone)
            } else {
                self.failed = true;
                Err(Terminate::Error("unexpected failure".into()))
            }
        }
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<RemapConfig>();
    }

    #[test]
    fn remap_trace_scalar_root_drops_trace_layout() {
        let event = {
            let mut trace = TraceEvent::from(objectmap! {
                "host" => "a_hostname",
            });
            trace.metadata_mut().set_trace_layout(TraceLayout::Datadog);
            Event::Trace(trace)
        };
        let conf = RemapConfig {
            source: Some(r#". = "message""#.to_owned()),
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();
        let result = transform_one(&tform, &mut tform_state, event).unwrap();
        let log = result.as_log();
        assert_eq!(log.namespace(), LogNamespace::Legacy);
        assert_eq!(log.metadata().trace_layout(), None);
        assert_eq!(
            log.get(event_path!("message")),
            Some(&Value::from("message"))
        );
    }

    #[test]
    fn config_missing_source_and_file() {
        let config = RemapConfig {
            source: None,
            file: None,
            ..Default::default()
        };

        let err = remap(config).unwrap_err().to_string();
        assert_eq!(
            &err,
            "must provide exactly one of `source` or `file` or `files` configuration"
        );
    }

    #[test]
    fn config_both_source_and_file() {
        let config = RemapConfig {
            source: Some(String::new()),
            file: Some("".into()),
            ..Default::default()
        };

        let err = remap(config).unwrap_err().to_string();
        assert_eq!(
            &err,
            "must provide exactly one of `source` or `file` or `files` configuration"
        );
    }

    #[test]
    fn interrupted_execution_is_dropped() {
        for reroute_dropped in [false, true] {
            let config = RemapConfig {
                source: Some(".foo = 1".to_owned()),
                drop_on_error: false,
                reroute_dropped,
                ..Default::default()
            };
            let transform = remap_with_runner::<InterruptingRunner>(config).unwrap();
            let mut transform_state = transform.new_state();

            let output = collect_outputs(
                &transform,
                &mut transform_state,
                Event::from(LogEvent::from("message")),
            );

            assert_eq!(output.primary.len(), 0);
            assert_eq!(
                output.named.values().map(OutputBuffer::len).sum::<usize>(),
                0
            );
        }
    }

    /// Sums the counters with this name across all tag sets.
    fn counter_total(metrics: &[Metric], name: &str) -> f64 {
        metrics
            .iter()
            .filter(|metric| metric.name() == name)
            .map(|metric| match metric.value() {
                MetricValue::Counter { value } => *value,
                value => panic!("{name} is not a counter: {value:?}"),
            })
            .sum()
    }

    #[test]
    fn missing_original_event_is_dropped() {
        vector_lib::metrics::init_test();
        let controller = Controller::get().expect("no controller");

        // Forward to the default output, then to `dropped`.
        for (drop_on_error, reroute_dropped) in [(false, false), (true, true)] {
            controller.reset();
            let config = RemapConfig {
                source: Some(".foo = 1".to_owned()),
                drop_on_error,
                reroute_dropped,
                ..Default::default()
            };
            let transform = remap_with_runner::<FailFirstRunner>(config).unwrap();
            assert!(!transform.program.info().fallible);
            let mut state = transform.new_state();

            let output =
                collect_outputs(&transform, &mut state, Event::from(LogEvent::from("first")));
            assert_eq!(output.primary.len(), 0);
            assert_eq!(
                output.named.values().map(OutputBuffer::len).sum::<usize>(),
                0
            );

            let metrics = controller.capture_metrics();
            assert_eq!(counter_total(&metrics, "component_errors_total"), 1.0);
            let discarded = metrics
                .iter()
                .find(|metric| metric.name() == "component_discarded_events_total")
                .expect("dropped event is counted");
            assert_eq!(discarded.tag_value("intentional").as_deref(), Some("false"));
            assert_eq!(
                counter_total(&metrics, "component_discarded_events_total"),
                1.0
            );

            let output = collect_outputs(
                &transform,
                &mut state,
                Event::from(LogEvent::from("second")),
            );
            assert_eq!(
                output.named.values().map(OutputBuffer::len).sum::<usize>(),
                0
            );
            let events = output.primary.into_events().collect::<Vec<_>>();
            assert_eq!(events.len(), 1);
            let log = events[0].as_log();
            assert_eq!(
                log.get(event_path!("message")),
                Some(&Value::from("second"))
            );
            assert_eq!(log.get(event_path!("foo")), Some(&Value::from(1)));
        }
    }

    fn get_field_string(event: &Event, field: &str) -> String {
        event
            .as_log()
            .get(&vrl::path::parse_target_path(field).unwrap())
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn clears_runtime_after_success_error_and_abort() {
        let definition = remap(RemapConfig {
            source: Some(
                indoc! {r#"
                scratch = "value"
                if .action == "abort" { abort }
                if .action == "error" { .parsed = parse_json!(.message) }
                .scratch = scratch
            "#}
                .to_owned(),
            ),
            drop_on_error: true,
            drop_on_abort: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = definition.new_state();
        for action in ["success", "error", "success", "abort", "success"] {
            let mut log = LogEvent::from("not json");
            log.insert(event_path!("action"), action);
            let result = transform_one(&definition, &mut state, log.into());
            assert_eq!(result.is_some(), action == "success");
            assert!(
                state.runtime.is_empty(),
                "runtime retained variables after {action}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_batches_share_remap_and_keep_variables_private() {
        use crate::transforms::ErasedSyncTransform;

        let definition = Arc::new(
            remap(RemapConfig {
                source: Some("scratch = .message\n.copied = scratch".to_owned()),
                ..Default::default()
            })
            .unwrap(),
        );
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..8 {
            let shared = Arc::clone(&definition);
            tasks.spawn(async move {
                let message = format!("batch-{index}");
                let arrays = vec![
                    Event::from(LogEvent::from(message.clone())).into(),
                    Event::from(LogEvent::from(message.clone())).into(),
                ];
                let mut output = TransformOutputsBuf::new_with_capacity(
                    vec![TransformOutput::new(DataType::Log, HashMap::new())],
                    2,
                );
                shared.transform_batch(arrays, &mut output);
                let output = output.take_primary().into_events().collect::<Vec<_>>();
                assert_eq!(output.len(), 2);
                for event in output {
                    assert_eq!(get_field_string(&event, "copied"), message);
                }
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    }

    #[test]
    fn check_remap_doesnt_share_state_between_events() {
        let conf = RemapConfig {
            source: Some(".foo = .sentinel".to_string()),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();
        assert!(tform_state.runtime.is_empty());

        let event1 = {
            let mut event1 = LogEvent::from("event1");
            event1.insert(vrl::event_path!("sentinel"), "bar");
            Event::from(event1)
        };
        let result1 = transform_one(&tform, &mut tform_state, event1).unwrap();
        assert_eq!(get_field_string(&result1, "message"), "event1");
        assert_eq!(get_field_string(&result1, "foo"), "bar");
        assert!(tform_state.runtime.is_empty());

        let event2 = {
            let event2 = LogEvent::from("event2");
            Event::from(event2)
        };
        let result2 = transform_one(&tform, &mut tform_state, event2).unwrap();
        assert_eq!(get_field_string(&result2, "message"), "event2");
        assert_eq!(result2.as_log().get(event_path!("foo")), Some(&Value::Null));
        assert!(tform_state.runtime.is_empty());
    }

    #[test]
    fn remap_return_raw_string_vector_namespace() {
        let initial_definition = Definition::default_for_namespace(&[LogNamespace::Vector].into());

        let event = {
            let mut metadata = EventMetadata::default()
                .with_schema_definition(&Arc::new(initial_definition.clone()));
            // the Vector metadata field is required for an event to correctly detect the namespace at runtime
            metadata
                .value_mut()
                .insert(&owned_value_path!("vector"), BTreeMap::new());

            let mut event = LogEvent::new_with_metadata(metadata);
            event.insert(event_path!("copy_from"), "buz");
            Event::from(event)
        };

        let conf = RemapConfig {
            source: Some(r#"  . = "root string";"#.to_string()),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf.clone()).unwrap();
        let mut tform_state = tform.new_state();
        let result = transform_one(&tform, &mut tform_state, event).unwrap();
        assert_eq!(get_field_string(&result, "."), "root string");

        let mut outputs = conf.outputs(
            &TransformContext::default(),
            &[(OutputId::dummy(), initial_definition)],
        );

        assert_eq!(outputs.len(), 1);
        let output = outputs.pop().unwrap();
        assert_eq!(output.port, None);
        let actual_schema_def = output.schema_definitions(true)[&OutputId::dummy()].clone();
        let expected_schema =
            Definition::new(Kind::bytes(), Kind::any_object(), [LogNamespace::Vector]);
        assert_eq!(actual_schema_def, expected_schema);
    }

    #[test]
    fn check_remap_adds() {
        let event = {
            let mut event = LogEvent::from("augment me");
            event.insert(event_path!("copy_from"), "buz");
            Event::from(event)
        };

        let conf = RemapConfig {
            source: Some(
                r#"  .foo = "bar"
  .bar = "baz"
  .copy = .copy_from
"#
                .to_string(),
            ),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();
        let result = transform_one(&tform, &mut tform_state, event).unwrap();
        assert_eq!(get_field_string(&result, "message"), "augment me");
        assert_eq!(get_field_string(&result, "copy_from"), "buz");
        assert_eq!(get_field_string(&result, "foo"), "bar");
        assert_eq!(get_field_string(&result, "bar"), "baz");
        assert_eq!(get_field_string(&result, "copy"), "buz");
    }

    #[test]
    fn check_remap_emits_multiple() {
        let event = {
            let mut event = LogEvent::from("augment me");
            event.insert(
                event_path!("events"),
                vec![btreemap!("message" => "foo"), btreemap!("message" => "bar")],
            );
            Event::from(event)
        };

        let conf = RemapConfig {
            source: Some(
                indoc! {r"
                . = .events
            "}
                .to_owned(),
            ),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let out = collect_outputs(&tform, &mut tform_state, event);
        assert_eq!(2, out.primary.len());
        let mut result = out.primary.into_events();

        let r = result.next().unwrap();
        assert_eq!(get_field_string(&r, "message"), "foo");
        let r = result.next().unwrap();
        assert_eq!(get_field_string(&r, "message"), "bar");
    }

    #[test]
    fn check_remap_error() {
        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event.as_mut_log().insert(event_path!("bar"), "is a string");
            event
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .foo = "foo"
                .not_an_int = int!(.bar)
                .baz = 12
            "#}),
            file: None,
            drop_on_error: false,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let event = transform_one(&tform, &mut tform_state, event).unwrap();

        assert_eq!(
            event.as_log().get(event_path!("bar")),
            Some(&Value::from("is a string"))
        );
        assert!(event.as_log().get(event_path!("foo")).is_none());
        assert!(event.as_log().get(event_path!("baz")).is_none());
    }

    #[test]
    fn check_remap_error_drop() {
        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event.as_mut_log().insert(event_path!("bar"), "is a string");
            event
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .foo = "foo"
                .not_an_int = int!(.bar)
                .baz = 12
            "#}),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        assert!(transform_one(&tform, &mut tform_state, event).is_none());
    }

    #[test]
    fn check_remap_error_infallible() {
        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event.as_mut_log().insert(event_path!("bar"), "is a string");
            event
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .foo = "foo"
                .baz = 12
            "#}),
            file: None,
            drop_on_error: false,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let event = transform_one(&tform, &mut tform_state, event).unwrap();

        assert_eq!(
            event.as_log().get(event_path!("foo")),
            Some(&Value::from("foo"))
        );
        assert_eq!(
            event.as_log().get(event_path!("bar")),
            Some(&Value::from("is a string"))
        );
        assert_eq!(
            event.as_log().get(event_path!("baz")),
            Some(&Value::from(12))
        );
    }

    #[test]
    fn check_remap_abort() {
        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event.as_mut_log().insert(event_path!("bar"), "is a string");
            event
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .foo = "foo"
                abort
                .baz = 12
            "#}),
            file: None,
            drop_on_error: false,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let event = transform_one(&tform, &mut tform_state, event).unwrap();

        assert_eq!(
            event.as_log().get(event_path!("bar")),
            Some(&Value::from("is a string"))
        );
        assert!(event.as_log().get(event_path!("foo")).is_none());
        assert!(event.as_log().get(event_path!("baz")).is_none());
    }

    #[test]
    fn check_remap_abort_drop() {
        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event.as_mut_log().insert(event_path!("bar"), "is a string");
            event
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .foo = "foo"
                abort
                .baz = 12
            "#}),
            file: None,
            drop_on_error: false,
            drop_on_abort: true,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        assert!(transform_one(&tform, &mut tform_state, event).is_none());
    }

    #[test]
    fn check_remap_abort_logs_message() {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let conf = RemapConfig {
            source: Some(r#"abort "col_ip invalid:\n" + "garbage""#.to_string()),
            drop_on_abort: true,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let mut buffer = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(buffer.try_clone().unwrap())
            .finish();
        let output = tracing::subscriber::with_default(subscriber, || {
            // Another test thread may have cached the callsite as disabled before this
            // subscriber existed.
            tracing::callsite::rebuild_interest_cache();
            transform_one(
                &tform,
                &mut tform_state,
                Event::Log(LogEvent::from("message")),
            )
        });

        assert!(output.is_none());
        let mut logs = String::new();
        buffer.seek(SeekFrom::Start(0)).unwrap();
        buffer.read_to_string(&mut logs).unwrap();
        // The message is escaped, so event data cannot break the log line.
        assert!(
            logs.contains(r#"Event mapping aborted. error="col_ip invalid:\ngarbage""#),
            "{logs}"
        );
    }

    #[test]
    fn check_remap_metric() {
        let metric = Event::Metric(Metric::new(
            "counter",
            MetricKind::Absolute,
            MetricValue::Counter { value: 1.0 },
        ));
        let metadata = metric.metadata().clone();

        let conf = RemapConfig {
            source: Some(
                r#".tags.host = "zoobub"
                       .name = "zork"
                       .namespace = "zerk"
                       .kind = "incremental""#
                    .to_string(),
            ),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let result = transform_one(&tform, &mut tform_state, metric).unwrap();
        assert_eq!(
            result,
            Event::Metric(
                Metric::new_with_metadata(
                    "zork",
                    MetricKind::Incremental,
                    MetricValue::Counter { value: 1.0 },
                    // The schema definition is set in the topology, which isn't used in this test. Setting the definition
                    // to the actual value to skip the assertion here
                    metadata
                )
                .with_namespace(Some("zerk"))
                .with_tags(Some(metric_tags! {
                    "host" => "zoobub",
                }))
            )
        );
    }

    fn gauge(value: f64) -> Event {
        Event::Metric(Metric::new(
            "queue_depth",
            MetricKind::Absolute,
            MetricValue::Gauge { value },
        ))
    }

    #[test]
    fn check_remap_metric_value_in_expression() {
        let tform = remap(RemapConfig {
            source: Some(".tags.scaled = to_string(float!(.gauge.value) * 100)".to_string()),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = tform.new_state();
        let result = transform_one(&tform, &mut state, gauge(0.5)).unwrap();
        assert_eq!(
            result.as_metric().tag_value("scaled"),
            Some("50".to_owned())
        );
        assert_eq!(
            result.as_metric().value(),
            &MetricValue::Gauge { value: 0.5 }
        );
    }

    #[test]
    fn check_remap_metric_value_write() {
        // An integer is stored as a float. `assert_eq!` tells `100` apart from `100.0`, unlike
        // `==`, so it fails if the next read sees the assigned integer instead of the stored value.
        let tform = remap(RemapConfig {
            source: Some(
                indoc! {r"
                    .gauge.value = 100
                    assert_eq!(.gauge.value, 100.0)
                "}
                .to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = tform.new_state();
        let result = transform_one(&tform, &mut state, gauge(0.5)).unwrap();
        assert_eq!(
            result.as_metric().value(),
            &MetricValue::Gauge { value: 100.0 }
        );
    }

    #[test]
    fn check_remap_metric_value_samples_write() {
        // Use `assert_eq!` to distinguish integers from floats.
        let tform = remap(RemapConfig {
            source: Some(
                indoc! {r#"
                    .distribution.samples = [{"value": 2, "rate": 1}, {"value": 4.5, "rate": 3}]
                    assert_eq!(.distribution.samples, [{"value": 2.0, "rate": 1}, {"value": 4.5, "rate": 3}])
                "#}
                .to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let distribution = Event::Metric(Metric::new(
            "observations",
            MetricKind::Incremental,
            MetricValue::Distribution {
                samples: vector_lib::samples![1.0 => 1],
                statistic: StatisticKind::Summary,
            },
        ));
        let mut state = tform.new_state();
        let result = transform_one(&tform, &mut state, distribution).unwrap();
        assert_eq!(
            result.as_metric().value(),
            &MetricValue::Distribution {
                samples: vector_lib::samples![2.0 => 1, 4.5 => 3],
                statistic: StatisticKind::Summary,
            }
        );
    }

    #[test]
    fn check_remap_metric_value_special_values() {
        // Reads of special values, and of the fields for other types.
        let tform = remap(RemapConfig {
            source: Some(
                indoc! {r"
                    .tags.json = encode_json(.gauge)
                    .tags.is_counter = to_string(exists(.counter))
                "}
                .to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = tform.new_state();
        let cases = [
            (0.5, r#"{"value":0.5}"#),
            // VRL floats can't hold NaN, so it reads as the string "NaN".
            (f64::NAN, r#"{"value":"NaN"}"#),
            // Infinity reads as a float, but `encode_json` writes non-finite floats as `null`.
            (f64::INFINITY, r#"{"value":null}"#),
        ];
        for (value, json) in cases {
            let result = transform_one(&tform, &mut state, gauge(value)).unwrap();
            let metric = result.as_metric();
            assert_eq!(metric.tag_value("json"), Some(json.to_owned()), "{value}");
            assert_eq!(metric.tag_value("is_counter"), Some("false".to_owned()));
        }
    }

    #[test]
    fn check_remap_metric_value_get() {
        // `get` with a dynamic path reads values from `.`, and `get` on another field still works.
        let tform = remap(RemapConfig {
            source: Some(
                indoc! {r#"
                    .tags.value = to_string(float!(get!(., ["gauge", "value"])))
                    .tags.copy = string!(get!(.tags, ["region"]))
                "#}
                .to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = tform.new_state();
        let metric = gauge(0.5)
            .into_metric()
            .with_tags(Some(vector_lib::metric_tags!(
                "region" => "us-east-1"
            )));
        let result = transform_one(&tform, &mut state, Event::Metric(metric)).unwrap();
        assert_eq!(
            result.as_metric().tag_value("value"),
            Some("0.5".to_owned())
        );
        assert_eq!(
            result.as_metric().tag_value("copy"),
            Some("us-east-1".to_owned())
        );
    }

    #[test]
    fn check_remap_metric_value_unnest() {
        // `unnest` keeps the other fields of the metric around each element.
        let tform = remap(RemapConfig {
            source: Some(
                indoc! {r"
                    rows = unnest!(.distribution.samples)
                    .tags.first_name = string!(rows[0].name)
                    .tags.first_value = to_string(float!(rows[0].distribution.samples.value))
                    .tags.first_type = string!(rows[0].type)
                "}
                .to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut state = tform.new_state();
        let distribution = Event::Metric(Metric::new(
            "observations",
            MetricKind::Incremental,
            MetricValue::Distribution {
                samples: vector_lib::samples![2.5 => 1, 4.0 => 1],
                statistic: StatisticKind::Histogram,
            },
        ));
        let result = transform_one(&tform, &mut state, distribution).unwrap();
        let metric = result.as_metric();
        assert_eq!(
            metric.tag_value("first_name"),
            Some("observations".to_owned())
        );
        assert_eq!(metric.tag_value("first_value"), Some("2.5".to_owned()));
        assert_eq!(
            metric.tag_value("first_type"),
            Some("distribution".to_owned())
        );
    }

    #[test]
    fn check_remap_metric_type() {
        let conf = RemapConfig {
            source: Some(
                r#"if ends_with(string!(.name), "_count") { .type = "counter" }"#.to_string(),
            ),
            drop_on_error: true,
            ..Default::default()
        };
        let tform = remap(conf).unwrap();
        let mut tform_state = tform.new_state();

        let distribution = MetricValue::Distribution {
            samples: vector_lib::samples![1.0 => 1],
            statistic: StatisticKind::Histogram,
        };
        let cases = [
            (
                "requests_count",
                MetricValue::Gauge { value: 4.5 },
                MetricValue::Counter { value: 4.5 },
            ),
            (
                "queue_depth",
                MetricValue::Gauge { value: 4.5 },
                MetricValue::Gauge { value: 4.5 },
            ),
            // Unsupported conversions are ignored rather than failing the program, so the metric
            // passes through unchanged instead of being dropped.
            ("latency_count", distribution.clone(), distribution),
        ];

        for (name, value, expected) in cases {
            let metric = Event::Metric(Metric::new(name, MetricKind::Absolute, value));
            let result = transform_one(&tform, &mut tform_state, metric).unwrap();
            let metric = result.as_metric();
            assert_eq!(metric.value(), &expected, "{name}");
            assert_eq!(metric.kind(), MetricKind::Absolute, "{name}");
        }
    }

    /// The metric rejects the string assigned to `.gauge.value`, so `upcase` fails although the
    /// compiler considers the program infallible. The tag edits before it must not reach the output.
    const REJECTED_METRIC_WRITE: &str = r#"
        .tags.env = "prod"
        del(.tags.region)
        .gauge.value = "abc"
        .tags.shout = upcase(.gauge.value)
    "#;

    fn gauge_with_region() -> Event {
        Event::Metric(
            Metric::new(
                "queue_depth",
                MetricKind::Absolute,
                MetricValue::Gauge { value: 42.0 },
            )
            .with_tags(Some(metric_tags! { "region" => "us" })),
        )
    }

    #[test]
    fn remap_metric_rejected_write_forwards_original() {
        let tform = remap(RemapConfig {
            source: Some(REJECTED_METRIC_WRITE.to_string()),
            ..Default::default()
        })
        .unwrap();
        let mut tform_state = tform.new_state();

        // Two events in a row: the transform keeps running after the first error.
        for _ in 0..2 {
            let original = gauge_with_region();
            let result = transform_one(&tform, &mut tform_state, original.clone()).unwrap();
            assert_eq!(result, original);
        }
    }

    #[test]
    fn remap_metric_rejected_write_reroutes_original() {
        let tform = remap(RemapConfig {
            source: Some(REJECTED_METRIC_WRITE.to_string()),
            drop_on_error: true,
            reroute_dropped: true,
            ..Default::default()
        })
        .unwrap();
        let mut tform_state = tform.new_state();

        let original = gauge_with_region();
        let dropped = transform_one_fallible(&tform, &mut tform_state, original.clone())
            .expect_err("the event should go to the dropped output");
        // Rerouting adds `metadata.dropped.*` tags, so check the original tags one by one.
        let tags = dropped
            .as_metric()
            .tags()
            .expect("the metric should keep its tags");
        assert_eq!(tags.get("region"), Some("us"));
        assert!(!tags.contains_key("env"));
        assert!(!tags.contains_key("shout"));
        assert_eq!(dropped.as_metric().value(), original.as_metric().value());
    }

    #[test]
    fn remap_metric_rejected_write_drops_event() {
        let tform = remap(RemapConfig {
            source: Some(REJECTED_METRIC_WRITE.to_string()),
            drop_on_error: true,
            ..Default::default()
        })
        .unwrap();
        let mut tform_state = tform.new_state();

        assert_eq!(
            transform_one(&tform, &mut tform_state, gauge_with_region()),
            None
        );
    }

    #[test]
    fn remap_timezone_fallback() {
        let error = Event::from_json_value(
            serde_json::json!({"timestamp": "2022-12-27 00:00:00"}),
            LogNamespace::Legacy,
        )
        .unwrap();
        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .timestamp = parse_timestamp!(.timestamp, format: "%Y-%m-%d %H:%M:%S")
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            ..Default::default()
        };
        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            globals: GlobalOptions {
                timezone: Some(TimeZone::parse("America/Los_Angeles").unwrap()),
                ..Default::default()
            },
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(&tform, &mut tform_state, error).unwrap();
        let log = output.as_log();
        assert_eq!(
            log["timestamp"],
            DateTime::<chrono::Utc>::from(
                DateTime::parse_from_rfc3339("2022-12-27T00:00:00-08:00").unwrap()
            )
            .into()
        );
    }

    #[test]
    fn remap_timezone_override() {
        let error = Event::from_json_value(
            serde_json::json!({"timestamp": "2022-12-27 00:00:00"}),
            LogNamespace::Legacy,
        )
        .unwrap();
        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                .timestamp = parse_timestamp!(.timestamp, format: "%Y-%m-%d %H:%M:%S")
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            timezone: Some(TimeZone::parse("America/Los_Angeles").unwrap()),
            ..Default::default()
        };
        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            globals: GlobalOptions {
                timezone: Some(TimeZone::parse("Etc/UTC").unwrap()),
                ..Default::default()
            },
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(&tform, &mut tform_state, error).unwrap();
        let log = output.as_log();
        assert_eq!(
            log["timestamp"],
            DateTime::<chrono::Utc>::from(
                DateTime::parse_from_rfc3339("2022-12-27T00:00:00-08:00").unwrap()
            )
            .into()
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Keep this operation and its cases together. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn check_remap_branching() {
        let happy =
            Event::from_json_value(serde_json::json!({"hello": "world"}), LogNamespace::Legacy)
                .unwrap();
        let abort = Event::from_json_value(
            serde_json::json!({"hello": "goodbye"}),
            LogNamespace::Legacy,
        )
        .unwrap();
        let error =
            Event::from_json_value(serde_json::json!({"hello": 42}), LogNamespace::Legacy).unwrap();

        let happy_metric = {
            let mut metric = Metric::new(
                "counter",
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            );
            metric.replace_tag("hello".into(), "world".into());
            Event::Metric(metric)
        };

        let abort_metric = {
            let mut metric = Metric::new(
                "counter",
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            );
            metric.replace_tag("hello".into(), "goodbye".into());
            Event::Metric(metric)
        };

        let error_metric = {
            let mut metric = Metric::new(
                "counter",
                MetricKind::Absolute,
                MetricValue::Counter { value: 1.0 },
            );
            metric.replace_tag("not_hello".into(), "oops".into());
            Event::Metric(metric)
        };

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                if exists(.tags) {{
                    # metrics
                    .tags.foo = "bar"
                    if string!(.tags.hello) == "goodbye" {{
                      abort
                    }}
                }} else {{
                    # logs
                    .foo = "bar"
                    if string(.hello) == "goodbye" {{
                      abort
                    }}
                }}
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            ..Default::default()
        };
        let schema_definitions = HashMap::from([
            (
                None,
                [("source".into(), test_default_schema_definition())].into(),
            ),
            (
                Some(DROPPED.to_owned()),
                [("source".into(), test_dropped_schema_definition())].into(),
            ),
        ]);
        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            schema_definitions,
            merged_schema_definition: schema::Definition::new_with_default_metadata(
                Kind::any_object(),
                [LogNamespace::Legacy],
            )
            .with_event_field(&owned_value_path!("hello"), Kind::bytes(), None),
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(&tform, &mut tform_state, happy).unwrap();
        let log = output.as_log();
        assert_eq!(log["hello"], "world".into());
        assert_eq!(log["foo"], "bar".into());
        assert!(!log.contains(event_path!("metadata")));

        let output = transform_one_fallible(&tform, &mut tform_state, abort).unwrap_err();
        let log = output.as_log();
        assert_eq!(log["hello"], "goodbye".into());
        assert!(!log.contains(event_path!("foo")));
        assert_eq!(
            log["metadata"],
            serde_json::json!({
                "dropped": {
                    "reason": "abort",
                    "message": "aborted",
                    "component_id": "remapper",
                    "component_type": "remap",
                    "component_kind": "transform",
                }
            })
            .try_into()
            .unwrap()
        );

        let output = transform_one_fallible(&tform, &mut tform_state, error).unwrap_err();
        let log = output.as_log();
        assert_eq!(log["hello"], 42.into());
        assert!(!log.contains(event_path!("foo")));
        assert_eq!(
            log["metadata"],
            serde_json::json!({
                "dropped": {
                    "reason": "error",
                    "message": "function call error for \"string\" at (160:174): expected string, got integer",
                    "component_id": "remapper",
                    "component_type": "remap",
                    "component_kind": "transform",
                }
            })
            .try_into()
            .unwrap()
        );

        let output = transform_one_fallible(&tform, &mut tform_state, happy_metric).unwrap();
        similar_asserts::assert_eq!(
            output,
            Event::Metric(
                Metric::new_with_metadata(
                    "counter",
                    MetricKind::Absolute,
                    MetricValue::Counter { value: 1.0 },
                    // The schema definition is set in the topology, which isn't used in this test. Setting the definition
                    // to the actual value to skip the assertion here
                    EventMetadata::default()
                        .with_schema_definition(output.metadata().schema_definition()),
                )
                .with_tags(Some(metric_tags! {
                    "hello" => "world",
                    "foo" => "bar",
                }))
            )
        );

        let output = transform_one_fallible(&tform, &mut tform_state, abort_metric).unwrap_err();
        similar_asserts::assert_eq!(
            output,
            Event::Metric(
                Metric::new_with_metadata(
                    "counter",
                    MetricKind::Absolute,
                    MetricValue::Counter { value: 1.0 },
                    // The schema definition is set in the topology, which isn't used in this test. Setting the definition
                    // to the actual value to skip the assertion here
                    EventMetadata::default()
                        .with_schema_definition(output.metadata().schema_definition()),
                )
                .with_tags(Some(metric_tags! {
                    "hello" => "goodbye",
                    "metadata.dropped.reason" => "abort",
                    "metadata.dropped.component_id" => "remapper",
                    "metadata.dropped.component_type" => "remap",
                    "metadata.dropped.component_kind" => "transform",
                }))
            )
        );

        let output = transform_one_fallible(&tform, &mut tform_state, error_metric).unwrap_err();
        similar_asserts::assert_eq!(
            output,
            Event::Metric(
                Metric::new_with_metadata(
                    "counter",
                    MetricKind::Absolute,
                    MetricValue::Counter { value: 1.0 },
                    // The schema definition is set in the topology, which isn't used in this test. Setting the definition
                    // to the actual value to skip the assertion here
                    EventMetadata::default()
                        .with_schema_definition(output.metadata().schema_definition()),
                )
                .with_tags(Some(metric_tags! {
                    "not_hello" => "oops",
                    "metadata.dropped.reason" => "error",
                    "metadata.dropped.component_id" => "remapper",
                    "metadata.dropped.component_type" => "remap",
                    "metadata.dropped.component_kind" => "transform",
                }))
            )
        );
    }

    #[test]
    fn check_remap_branching_assert_with_message() {
        let error_trigger_assert_custom_message =
            Event::from_json_value(serde_json::json!({"hello": 42}), LogNamespace::Legacy).unwrap();
        let error_trigger_default_assert_message =
            Event::from_json_value(serde_json::json!({"hello": 0}), LogNamespace::Legacy).unwrap();
        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                assert_eq!(.hello, 0, "custom message here")
                assert_eq!(.hello, 1)
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            ..Default::default()
        };
        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(
            &tform,
            &mut tform_state,
            error_trigger_assert_custom_message,
        )
        .unwrap_err();
        let log = output.as_log();
        assert_eq!(log["hello"], 42.into());
        assert!(!log.contains(event_path!("foo")));
        assert_eq!(
            log["metadata"],
            serde_json::json!({
                "dropped": {
                    "reason": "error",
                    "message": "custom message here",
                    "component_id": "remapper",
                    "component_type": "remap",
                    "component_kind": "transform",
                }
            })
            .try_into()
            .unwrap()
        );

        let output = transform_one_fallible(
            &tform,
            &mut tform_state,
            error_trigger_default_assert_message,
        )
        .unwrap_err();
        let log = output.as_log();
        assert_eq!(log["hello"], 0.into());
        assert!(!log.contains(event_path!("foo")));
        assert_eq!(
            log["metadata"],
            serde_json::json!({
                "dropped": {
                    "reason": "error",
                    "message": "function call error for \"assert_eq\" at (45:66): assertion failed: 0 == 1",
                    "component_id": "remapper",
                    "component_type": "remap",
                    "component_kind": "transform",
                }
            })
            .try_into()
            .unwrap()
        );
    }

    #[test]
    fn check_remap_branching_abort_with_message() {
        let error =
            Event::from_json_value(serde_json::json!({"hello": 42}), LogNamespace::Legacy).unwrap();
        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                abort "custom message here"
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            ..Default::default()
        };
        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(&tform, &mut tform_state, error).unwrap_err();
        let log = output.as_log();
        assert_eq!(log["hello"], 42.into());
        assert!(!log.contains(event_path!("foo")));
        assert_eq!(
            log["metadata"],
            serde_json::json!({
                "dropped": {
                    "reason": "abort",
                    "message": "custom message here",
                    "component_id": "remapper",
                    "component_type": "remap",
                    "component_kind": "transform",
                }
            })
            .try_into()
            .unwrap()
        );
    }

    #[test]
    fn check_remap_branching_disabled() {
        let happy =
            Event::from_json_value(serde_json::json!({"hello": "world"}), LogNamespace::Legacy)
                .unwrap();
        let abort = Event::from_json_value(
            serde_json::json!({"hello": "goodbye"}),
            LogNamespace::Legacy,
        )
        .unwrap();
        let error =
            Event::from_json_value(serde_json::json!({"hello": 42}), LogNamespace::Legacy).unwrap();

        let conf = RemapConfig {
            source: Some(formatdoc! {r#"
                if exists(.tags) {{
                    # metrics
                    .tags.foo = "bar"
                    if string!(.tags.hello) == "goodbye" {{
                      abort
                    }}
                }} else {{
                    # logs
                    .foo = "bar"
                    if string!(.hello) == "goodbye" {{
                      abort
                    }}
                }}
            "#}),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: false,
            ..Default::default()
        };

        let schema_definition = schema::Definition::new_with_default_metadata(
            Kind::any_object(),
            [LogNamespace::Legacy],
        )
        .with_event_field(&owned_value_path!("foo"), Kind::any(), None)
        .with_event_field(&owned_value_path!("tags"), Kind::any(), None);

        assert_eq!(
            conf.outputs(
                &TransformContext::default(),
                &[(
                    "test".into(),
                    schema::Definition::new_with_default_metadata(
                        Kind::any_object(),
                        [LogNamespace::Legacy]
                    )
                )],
            ),
            vec![TransformOutput::new(
                DataType::all_bits(),
                [("test".into(), schema_definition)].into()
            )]
        );

        let context = TransformContext {
            key: Some(ComponentKey::from("remapper")),
            ..Default::default()
        };
        let tform = Remap::new_ast(&conf, &context).unwrap().0;
        let mut tform_state = tform.new_state();

        let output = transform_one_fallible(&tform, &mut tform_state, happy).unwrap();
        let log = output.as_log();
        assert_eq!(log["hello"], "world".into());
        assert_eq!(log["foo"], "bar".into());
        assert!(!log.contains(event_path!("metadata")));

        let out = collect_outputs(&tform, &mut tform_state, abort);
        assert!(out.primary.is_empty());
        assert!(out.named[DROPPED].is_empty());

        let out = collect_outputs(&tform, &mut tform_state, error);
        assert!(out.primary.is_empty());
        assert!(out.named[DROPPED].is_empty());
    }

    #[tokio::test]
    async fn check_remap_branching_metrics_with_output() {
        init_test();

        let config: ConfigBuilder = serde_yaml::from_str(indoc! {"
            transforms:
              foo:
                inputs: []
                type: remap
                drop_on_abort: true
                reroute_dropped: true
                source: abort
            tests:
              - name: metric output
                input:
                  insert_at: foo
                  value: none
                outputs:
                  - extract_from: foo.dropped
                    conditions:
                      - type: vrl
                        source: \"true\"
        "})
        .unwrap();

        let mut tests = build_unit_tests(config).await.unwrap();
        assert_eq!(
            tests.remove(0).run().await.errors,
            [] as [std::string::String; 0]
        );
        // Check that metrics were emitted with output tag
        COMPONENT_MULTIPLE_OUTPUTS_TESTS.assert(&["output"]);
    }

    struct CollectedOutput {
        primary: OutputBuffer,
        named: HashMap<String, OutputBuffer>,
    }

    fn collect_outputs<T: StatefulTransform>(
        ft: &T,
        state: &mut T::State,
        event: Event,
    ) -> CollectedOutput {
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![
                TransformOutput::new(DataType::all_bits(), HashMap::new()),
                TransformOutput::new(DataType::all_bits(), HashMap::new()).with_port(DROPPED),
            ],
            1,
        );

        ft.transform(state, event, &mut outputs);

        CollectedOutput {
            primary: outputs.take_primary(),
            named: outputs.take_all_named(),
        }
    }

    fn transform_one<T: StatefulTransform>(
        ft: &T,
        state: &mut T::State,
        event: Event,
    ) -> Option<Event> {
        let out = collect_outputs(ft, state, event);
        assert_eq!(0, out.named.values().map(OutputBuffer::len).sum::<usize>());
        assert!(out.primary.len() <= 1);
        out.primary.into_events().next()
    }

    fn transform_one_fallible<T: StatefulTransform>(
        ft: &T,
        state: &mut T::State,
        event: Event,
    ) -> std::result::Result<Event, Event> {
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![
                TransformOutput::new(DataType::all_bits(), HashMap::new()),
                TransformOutput::new(DataType::all_bits(), HashMap::new()).with_port(DROPPED),
            ],
            1,
        );

        ft.transform(state, event, &mut outputs);

        let mut buf = outputs.drain().collect::<Vec<_>>();
        let mut err_buf = outputs.drain_named(DROPPED).collect::<Vec<_>>();

        assert!(buf.len() < 2);
        assert!(err_buf.len() < 2);
        match (buf.pop(), err_buf.pop()) {
            (Some(good), None) => Ok(good),
            (None, Some(bad)) => Err(bad),
            (a, b) => panic!("expected output xor error output, got {a:?} and {b:?}"),
        }
    }

    #[tokio::test]
    async fn emits_internal_events() {
        Box::pin(assert_transform_compliance(async move {
            let config = RemapConfig {
                source: Some("abort".to_owned()),
                drop_on_abort: true,
                ..Default::default()
            };

            let (tx, rx) = mpsc::channel(1);
            let (topology, mut out) = create_topology(ReceiverStream::new(rx), config).await;

            let log = LogEvent::from("hello world");
            tx.send(log.into()).await.unwrap();

            drop(tx);
            topology.stop().await;
            assert_eq!(out.recv().await, None);
        }))
        .await;
    }

    #[test]
    fn test_combined_transforms_simple() {
        // Make sure that when getting the definitions from one transform and
        // passing them to another the correct definition is still produced.

        // Transform 1 sets a simple value.
        let transform1 = RemapConfig {
            source: Some(r#".thing = "potato""#.to_string()),
            ..Default::default()
        };

        let transform2 = RemapConfig {
            source: Some(".thang = .thing".to_string()),
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[("in".into(), schema::Definition::default_legacy_namespace())],
        );

        assert_eq!(
            vec![TransformOutput::new(
                DataType::all_bits(),
                // The `never` definition should have been passed on to the end.
                [(
                    "in".into(),
                    Definition::default_legacy_namespace().with_event_field(
                        &owned_value_path!("thing"),
                        Kind::bytes(),
                        None
                    ),
                )]
                .into()
            )],
            outputs1
        );

        let outputs2 = transform2.outputs(
            &TransformContext::default(),
            &[(
                "in1".into(),
                outputs1[0].schema_definitions(true)[&"in".into()].clone(),
            )],
        );

        assert_eq!(
            vec![TransformOutput::new(
                DataType::all_bits(),
                [(
                    "in1".into(),
                    Definition::default_legacy_namespace()
                        .with_event_field(&owned_value_path!("thing"), Kind::bytes(), None)
                        .with_event_field(&owned_value_path!("thang"), Kind::bytes(), None),
                )]
                .into(),
            )],
            outputs2
        );
    }

    #[test]
    fn test_combined_transforms_unnest() {
        // Make sure that when getting the definitions from one transform and
        // passing them to another the correct definition is still produced.

        // Transform 1 sets a simple value.
        let transform1 = RemapConfig {
            source: Some(
                indoc! {
                r#"
                .thing = [{"cabbage": 32}, {"parsnips": 45}]
                . = unnest(.thing)
                "#
                }
                .to_string(),
            ),
            ..Default::default()
        };

        let transform2 = RemapConfig {
            source: Some(r#".thang = .thing.cabbage || "beetroot""#.to_string()),
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Legacy],
                ),
            )],
        );

        assert_eq!(
            vec![TransformOutput::new(
                DataType::all_bits(),
                [(
                    "in".into(),
                    Definition::new_with_default_metadata(
                        Kind::any_object(),
                        [LogNamespace::Legacy]
                    )
                    .with_event_field(
                        &owned_value_path!("thing"),
                        Kind::object(Collection::from(BTreeMap::from([
                            ("cabbage".into(), Kind::integer().or_undefined(),),
                            ("parsnips".into(), Kind::integer().or_undefined(),)
                        ]))),
                        None
                    ),
                )]
                .into(),
            )],
            outputs1
        );

        let outputs2 = transform2.outputs(
            &TransformContext::default(),
            &[(
                "in1".into(),
                outputs1[0].schema_definitions(true)[&"in".into()].clone(),
            )],
        );

        assert_eq!(
            vec![TransformOutput::new(
                DataType::all_bits(),
                [(
                    "in1".into(),
                    Definition::default_legacy_namespace()
                        .with_event_field(
                            &owned_value_path!("thing"),
                            Kind::object(Collection::from(BTreeMap::from([
                                ("cabbage".into(), Kind::integer().or_undefined(),),
                                ("parsnips".into(), Kind::integer().or_undefined(),)
                            ]))),
                            None
                        )
                        .with_event_field(
                            &owned_value_path!("thang"),
                            Kind::integer().or_null(),
                            None
                        ),
                )]
                .into(),
            )],
            outputs2
        );
    }

    #[test]
    fn test_transform_abort() {
        // An abort should not change the typedef.

        let transform1 = RemapConfig {
            source: Some(r"abort".to_string()),
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Legacy],
                ),
            )],
        );

        assert_eq!(
            vec![TransformOutput::new(
                DataType::all_bits(),
                [(
                    "in".into(),
                    Definition::new_with_default_metadata(
                        Kind::any_object(),
                        [LogNamespace::Legacy]
                    ),
                )]
                .into(),
            )],
            outputs1
        );
    }

    #[test]
    fn test_error_outputs() {
        // Even if we fail to compile the VRL it should still output
        // the correct ports. This may change if we separate the
        // `outputs` function into one returning outputs and a separate
        // returning schema definitions.
        let transform1 = RemapConfig {
            // This enrichment table does not exist.
            source: Some(r#". |= get_enrichment_table_record("carrot", {"id": .id})"#.to_string()),
            reroute_dropped: true,
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Legacy],
                ),
            )],
        );

        assert_eq!(
            HashSet::from([None, Some("dropped".to_string())]),
            outputs1
                .into_iter()
                .map(|output| output.port)
                .collect::<HashSet<_>>()
        );
    }

    #[test]
    fn test_non_object_events() {
        let transform1 = RemapConfig {
            // This enrichment table does not exist.
            source: Some(r#". = "fish" "#.to_string()),
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Legacy],
                ),
            )],
        );

        let wanted = schema::Definition::new_with_default_metadata(
            Kind::object(Collection::from_unknown(Kind::undefined())),
            [LogNamespace::Legacy],
        )
        .with_event_field(&owned_value_path!("message"), Kind::bytes(), None);

        assert_eq!(
            HashMap::from([(OutputId::from("in"), wanted)]),
            outputs1[0].schema_definitions(true),
        );
    }

    #[test]
    fn test_array_and_non_object_events() {
        let transform1 = RemapConfig {
            source: Some(
                indoc! {r#"
                    if .lizard == true {
                        .thing = [{"cabbage": 42}];
                        . = unnest(.thing)
                    } else {
                      . = "fish"
                    }
                    "#}
                .to_string(),
            ),
            ..Default::default()
        };

        let outputs1 = transform1.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Legacy],
                ),
            )],
        );

        let wanted = schema::Definition::new_with_default_metadata(
            Kind::any_object(),
            [LogNamespace::Legacy],
        )
        .with_event_field(&owned_value_path!("message"), Kind::any(), None)
        .with_event_field(
            &owned_value_path!("thing"),
            Kind::object(Collection::from(BTreeMap::from([(
                "cabbage".into(),
                Kind::integer(),
            )])))
            .or_undefined(),
            None,
        );

        assert_eq!(
            HashMap::from([(OutputId::from("in"), wanted)]),
            outputs1[0].schema_definitions(true),
        );
    }

    #[test]
    fn check_remap_array_vector_namespace() {
        let event = {
            let mut event = LogEvent::from("input");
            // mark the event as a "Vector" namespaced log
            event
                .metadata_mut()
                .value_mut()
                .insert(vrl::path!("vector"), BTreeMap::new());
            Event::from(event)
        };

        let conf = RemapConfig {
            source: Some(
                r". = [null]
"
                .to_string(),
            ),
            file: None,
            drop_on_error: true,
            drop_on_abort: false,
            ..Default::default()
        };
        let tform = remap(conf.clone()).unwrap();
        let mut tform_state = tform.new_state();
        let result = transform_one(&tform, &mut tform_state, event).unwrap();

        // Legacy namespace nests this under "message", Vector should set it as the root
        assert_eq!(result.as_log().get(event_path!()), Some(&Value::Null));

        let outputs1 = conf.outputs(
            &TransformContext::default(),
            &[(
                "in".into(),
                schema::Definition::new_with_default_metadata(
                    Kind::any_object(),
                    [LogNamespace::Vector],
                ),
            )],
        );

        let wanted =
            schema::Definition::new_with_default_metadata(Kind::null(), [LogNamespace::Vector]);

        assert_eq!(
            HashMap::from([(OutputId::from("in"), wanted)]),
            outputs1[0].schema_definitions(true),
        );
    }

    fn assert_no_metrics(source: String) {
        vector_lib::metrics::init_test();

        let config = RemapConfig {
            source: Some(source),
            drop_on_error: true,
            drop_on_abort: true,
            reroute_dropped: true,
            ..Default::default()
        };
        let ast_runner = remap(config).unwrap();
        let mut ast_runner_state = ast_runner.new_state();
        let input_event =
            Event::from_json_value(serde_json::json!({"a": 42}), LogNamespace::Vector).unwrap();
        let dropped_event =
            transform_one_fallible(&ast_runner, &mut ast_runner_state, input_event).unwrap_err();
        let dropped_log = dropped_event.as_log();
        assert_eq!(dropped_log.get(event_path!("a")), Some(&Value::from(42)));

        let controller = Controller::get().expect("no controller");
        let metrics = controller
            .capture_metrics()
            .into_iter()
            .map(|metric| (metric.name().to_string(), metric))
            .collect::<BTreeMap<String, Metric>>();
        assert_eq!(metrics.get("component_discarded_events_total"), None);
        assert_eq!(metrics.get("component_errors_total"), None);
    }
    #[test]
    fn do_not_emit_metrics_when_dropped() {
        assert_no_metrics("abort".to_string());
    }

    #[test]
    fn do_not_emit_metrics_when_errored() {
        assert_no_metrics("parse_key_value!(.message)".to_string());
    }

    #[test]
    fn errors_are_reported_unless_rerouted() {
        vector_lib::metrics::init_test();
        let controller = Controller::get().expect("no controller");

        // (drop_on_error, reroute_dropped, events on the default output, events on `dropped`,
        // errors counted, events counted as discarded)
        let cases = [
            (false, false, 1, 0, 1.0, 0.0),
            (false, true, 1, 0, 1.0, 0.0),
            (true, false, 0, 0, 1.0, 1.0),
            (true, true, 0, 1, 0.0, 0.0),
        ];
        for (drop_on_error, reroute_dropped, primary, dropped, errors, discarded) in cases {
            controller.reset();
            let transform = remap(RemapConfig {
                source: Some("parse_json!(.message)".to_owned()),
                drop_on_error,
                reroute_dropped,
                ..Default::default()
            })
            .unwrap();
            let mut state = transform.new_state();

            let output = collect_outputs(
                &transform,
                &mut state,
                Event::from(LogEvent::from("not json")),
            );
            let case =
                format!("drop_on_error: {drop_on_error}, reroute_dropped: {reroute_dropped}");
            assert_eq!(output.primary.len(), primary, "{case}");
            assert_eq!(
                output.named.get(DROPPED).map_or(0, OutputBuffer::len),
                dropped,
                "{case}"
            );

            let metrics = controller.capture_metrics();
            assert_eq!(
                counter_total(&metrics, "component_errors_total"),
                errors,
                "{case}"
            );
            assert_eq!(
                counter_total(&metrics, "component_discarded_events_total"),
                discarded,
                "{case}"
            );
        }
    }
}
