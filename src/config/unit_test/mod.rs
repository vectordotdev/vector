// should match vector-unit-test-tests feature
#[cfg(all(
    test,
    feature = "sources-demo_logs",
    feature = "transforms-remap",
    feature = "transforms-route",
    feature = "transforms-filter",
    feature = "transforms-reduce",
    feature = "sinks-console"
))]
mod tests;
mod unit_test_components;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use indexmap::IndexMap;
use tokio::sync::{
    Mutex,
    oneshot::{self, Receiver},
};
use uuid::Uuid;
use vrl::{
    compiler::{Context, TargetValue, TimeZone, state::RuntimeState},
    diagnostic::Formatter,
    value,
};

pub use self::unit_test_components::{
    UnitTestSinkCheck, UnitTestSinkConfig, UnitTestSinkResult, UnitTestSourceConfig,
    UnitTestStreamSinkConfig, UnitTestStreamSourceConfig,
};
use super::{
    OutputId, compiler::expand_globs, graph::Graph, graph_builder,
    transform::get_transform_output_ids,
};
#[cfg(feature = "enrichment-tables-memory")]
use crate::enrichment_tables::EnrichmentTables;
use crate::{
    conditions::Condition,
    config::{
        self, ComponentKey, Config, ConfigBuilder, ConfigPath, SinkOuter, SourceOuter,
        TestDefinition, TestInput, TestOutput, enrichment_table_sinks, loading,
        loading::ConfigBuilderLoader,
    },
    event::{Event, EventMetadata, LogEvent},
    signal,
    topology::{
        RunningTopology,
        builder::{TopologyPieces, TopologyPiecesBuilder},
    },
};

pub struct UnitTest {
    pub name: String,
    config: Config,
    pieces: TopologyPieces,
    test_result_rxs: Vec<Receiver<UnitTestSinkResult>>,
}

pub struct UnitTestResult {
    pub errors: Vec<String>,
}

impl UnitTest {
    /// Runs the unit test topology to completion and collects the test sink results.
    ///
    /// # Panics
    ///
    /// Panics if the test topology fails to start, or if a test sink is dropped before
    /// reporting its result.
    pub async fn run(self) -> UnitTestResult {
        let diff = config::ConfigDiff::initial(&self.config);
        let (topology, _) = RunningTopology::start_validated(self.config, diff, self.pieces)
            .await
            .unwrap();
        topology.sources_finished().await;
        let _stop_complete = topology.stop();

        let mut in_flight = self
            .test_result_rxs
            .into_iter()
            .collect::<FuturesUnordered<_>>();

        let mut errors = Vec::new();
        while let Some(partial_result) = in_flight.next().await {
            let partial_result = partial_result.expect(
                "An unexpected error occurred while executing unit tests. Please try again.",
            );
            errors.extend(partial_result.test_errors);
        }

        UnitTestResult { errors }
    }
}

/// Loads the configuration from `paths`, resolving secrets, and builds its unit tests.
///
/// # Errors
///
/// Returns error messages if the configuration or its secret backends cannot be loaded from
/// `paths`, secrets cannot be retrieved, or any unit test fails to build.
pub async fn build_unit_tests_main(
    paths: &[ConfigPath],
    signal_handler: &mut signal::SignalHandler,
) -> Result<Vec<UnitTest>, Vec<String>> {
    let mut inputs = loading::ParsedInputs::from_paths(paths);
    inputs.interpolate_environment(loading::env_var_interpolation_enabled());
    // Establish log-schema defaults before the final deserialization, using the
    // same input snapshot for bootstrap, secret discovery, and test construction.
    let bootstrap = ConfigBuilderLoader::default().load_prepared(&inputs)?;
    vector_lib::config::init_log_schema(bootstrap.global.log_schema, false);
    let config_builder =
        loading::load_builder_from_prepared_with_secrets(inputs, signal_handler, false).await?;

    build_unit_tests(config_builder).await
}

/// Builds a runnable unit test for each test definition in `config_builder`.
///
/// # Errors
///
/// Returns one message per failing test if a test references inputs or outputs that do not
/// exist, defines invalid input events or output conditions, has no path between its inputs
/// and outputs, or its test topology fails to compile or build.
pub async fn build_unit_tests(
    mut config_builder: ConfigBuilder,
) -> Result<Vec<UnitTest>, Vec<String>> {
    // Sanitize config by removing existing sources and sinks
    config_builder.sources = IndexMap::default();
    config_builder.sinks = IndexMap::default();

    let loading_warnings = std::mem::take(&mut config_builder.loading_warnings);
    let test_definitions = std::mem::take(&mut config_builder.tests);
    let mut tests = Vec::new();
    let mut build_errors = Vec::new();
    let metadata = UnitTestBuildMetadata::initialize(&mut config_builder)?;

    for mut test_definition in test_definitions {
        let test_name = test_definition.name.clone();
        // Move the legacy single test input into the inputs list if it exists
        let legacy_input = std::mem::take(&mut test_definition.input);
        if let Some(input) = legacy_input {
            test_definition.inputs.push(input);
        }
        match build_unit_test(&metadata, test_definition, config_builder.clone()).await {
            Ok(test) => tests.push(test),
            Err(errors) => {
                let mut test_error = errors.join("\n");
                // Indent all line breaks
                test_error = test_error.replace('\n', "\n  ");
                test_error.insert_str(0, &format!("Failed to build test '{test_name}':\n  "));
                build_errors.push(test_error);
            }
        }
    }

    if build_errors.is_empty() {
        loading::log_warnings(&loading_warnings);
        Ok(tests)
    } else {
        Err(build_errors)
    }
}

/// The receivers for the test sinks, and the test sinks keyed by component.
type HydratedSinks = (
    Vec<Receiver<UnitTestSinkResult>>,
    IndexMap<ComponentKey, SinkOuter<String>>,
);

pub struct UnitTestBuildMetadata {
    // A set of all valid insert_at targets, used to validate test inputs.
    available_insert_targets: HashSet<ComponentKey>,
    // A mapping from transform name to unit test source name.
    source_ids: HashMap<ComponentKey, String>,
    // A base setup of all necessary unit test sources that can be "hydrated"
    // with test input events to produces sources used in a particular test.
    template_sources: IndexMap<ComponentKey, UnitTestSourceConfig>,
    // A mapping from transform name to unit test sink name.
    sink_ids: HashMap<OutputId, String>,
}

impl UnitTestBuildMetadata {
    /// Attaches a test source to every transform and records the test source and sink IDs.
    ///
    /// # Errors
    ///
    /// Currently never returns an error.
    ///
    /// # Panics
    ///
    /// Panics if a transform has no generated test source ID, which cannot happen because an
    /// ID is generated for every transform.
    pub fn initialize(config_builder: &mut ConfigBuilder) -> Result<Self, Vec<String>> {
        // A unique id used to name test sources and sinks to avoid name clashes
        let random_id = Uuid::new_v4().to_string();

        let available_insert_targets = config_builder
            .transforms
            .keys()
            .cloned()
            .collect::<HashSet<_>>();

        let source_ids = available_insert_targets
            .iter()
            .map(|key| (key.clone(), format!("{key}-{}-{random_id}", "source")))
            .collect::<HashMap<_, _>>();

        // Map a test source to every transform
        let mut template_sources = IndexMap::new();
        for (key, transform) in &mut config_builder.transforms {
            let test_source_id = source_ids
                .get(key)
                .expect("Missing test source for a transform")
                .clone();
            transform.inputs.extend(Some(test_source_id));

            template_sources.insert(key.clone(), UnitTestSourceConfig::default());
        }

        let builder = config_builder.clone();
        let available_extract_targets = builder
            .transforms
            .iter()
            .flat_map(|(key, transform)| {
                get_transform_output_ids(
                    transform.inner.as_ref(),
                    key.clone(),
                    builder.schema.log_namespace(),
                )
            })
            .collect::<HashSet<_>>();

        let sink_ids = available_extract_targets
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    format!(
                        "{}-{}-{random_id}",
                        key.to_string().replace('.', "-"),
                        "sink"
                    ),
                )
            })
            .collect::<HashMap<_, _>>();

        Ok(Self {
            available_insert_targets,
            source_ids,
            template_sources,
            sink_ids,
        })
    }

    /// Convert test inputs into sources for use in a unit testing topology
    ///
    /// # Errors
    ///
    /// Returns error messages if `inputs` is empty, an input's `insert_at` is not a transform,
    /// or an input event cannot be built, such as an unknown input type, a missing required
    /// field, a VRL source that fails to compile or run, or an invalid log field path.
    ///
    /// # Panics
    ///
    /// Panics if a validated insert target has no test source, which cannot happen because
    /// [`Self::initialize`] creates one for every transform.
    pub fn hydrate_into_sources(
        &self,
        inputs: &[TestInput],
    ) -> Result<IndexMap<ComponentKey, SourceOuter>, Vec<String>> {
        let inputs = build_and_validate_inputs(inputs, &self.available_insert_targets)?;
        let mut template_sources = self.template_sources.clone();
        Ok(inputs
            .into_iter()
            .map(|(insert_at, events)| {
                let mut source_config =
                    template_sources
                        .shift_remove(&insert_at)
                        .unwrap_or_else(|| {
                            // At this point, all inputs should have been validated to
                            // correspond with valid transforms, and all valid transforms
                            // have a source attached.
                            panic!(
                                "Invalid input: cannot insert at {:?}",
                                insert_at.to_string()
                            )
                        });
                source_config.events.extend(events);
                let id: &str = self
                    .source_ids
                    .get(&insert_at)
                    .expect("Corresponding source must exist")
                    .as_ref();
                (ComponentKey::from(id), SourceOuter::new(source_config))
            })
            .collect::<IndexMap<_, _>>())
    }

    /// Convert test outputs into sinks for use in a unit testing topology
    ///
    /// # Errors
    ///
    /// Returns error messages if both `outputs` and `no_outputs_from` are empty, a test
    /// condition cannot be built, an output sets `expected_event_count` to 0 while defining
    /// conditions, or outputs with the same `extract_from` set different
    /// `expected_event_count` values.
    ///
    /// # Panics
    ///
    /// Panics if an `extract_from` or `no_outputs_from` entry is not a transform output
    /// recorded by [`Self::initialize`].
    pub fn hydrate_into_sinks(
        &self,
        test_name: &str,
        outputs: &[TestOutput],
        no_outputs_from: &[OutputId],
    ) -> Result<HydratedSinks, Vec<String>> {
        if outputs.is_empty() && no_outputs_from.is_empty() {
            return Err(vec![
                "unit test must contain at least one of `outputs` or `no_outputs_from`."
                    .to_string(),
            ]);
        }
        let outputs = build_outputs(outputs)?;

        let mut template_sinks = IndexMap::new();
        let mut test_result_rxs = Vec::new();
        // Add sinks with checks
        for (ids, built) in outputs {
            let (tx, rx) = oneshot::channel();
            let sink_ids = ids.clone();
            let sink_config = UnitTestSinkConfig {
                test_name: test_name.to_string(),
                transform_ids: ids.iter().map(std::string::ToString::to_string).collect(),
                result_tx: Arc::new(Mutex::new(Some(tx))),
                check: UnitTestSinkCheck::Checks {
                    conditions: built.conditions,
                    expected_event_count: built.expected_event_count,
                },
            };

            test_result_rxs.push(rx);
            template_sinks.insert(sink_ids, sink_config);
        }

        // Add sinks with no outputs check
        for id in no_outputs_from {
            let (tx, rx) = oneshot::channel();
            let sink_config = UnitTestSinkConfig {
                test_name: test_name.to_string(),
                transform_ids: vec![id.to_string()],
                result_tx: Arc::new(Mutex::new(Some(tx))),
                check: UnitTestSinkCheck::NoOutputs,
            };

            test_result_rxs.push(rx);
            template_sinks.insert(vec![id.clone()], sink_config);
        }

        let sinks = template_sinks
            .into_iter()
            .map(|(transform_ids, sink_config)| {
                let transform_ids_str = transform_ids
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>();
                let sink_ids = transform_ids
                    .iter()
                    .map(|transform_id| {
                        self.sink_ids
                            .get(transform_id)
                            .expect("Sink does not exist")
                            .as_str()
                    })
                    .collect::<Vec<_>>();
                let sink_id = sink_ids.join(",");
                (
                    ComponentKey::from(sink_id),
                    SinkOuter::new(transform_ids_str, sink_config),
                )
            })
            .collect::<IndexMap<_, _>>();

        Ok((test_result_rxs, sinks))
    }
}

/// A memory table that is also a source runs until shutdown, so a test would never finish.
/// Filtered tables are never sources, and keep their settings so they are still validated.
#[cfg(feature = "enrichment-tables-memory")]
fn disable_table_sources(config: &mut ConfigBuilder) {
    use crate::config::SourceConfig;

    let log_namespace = config.schema.log_namespace();
    let mut exports = HashSet::new();
    for table in config.enrichment_tables.values_mut() {
        if let EnrichmentTables::Memory(memory) = &mut table.inner
            && memory.filter.is_none()
            && let Some(source) = &memory.source_config
        {
            let key = &source.source_key;
            exports.extend(
                SourceConfig::outputs(memory, log_namespace)
                    .into_iter()
                    .map(|output| OutputId::from((key.clone(), output.port)).to_string()),
            );
            memory.source_config = None;
        }
    }

    // Drop the inputs that read the exports, which no longer exist.
    for table in config.enrichment_tables.values_mut() {
        table.inputs = std::mem::take(&mut table.inputs)
            .into_iter()
            .filter(|input| !exports.contains(input))
            .collect();
    }
}

// Find all components that participate in the test
fn get_relevant_test_components(
    sources: &[&ComponentKey],
    graph: &Graph,
) -> Result<HashSet<String>, Vec<String>> {
    graph.check_for_cycles().map_err(|error| vec![error])?;
    let mut errors = Vec::new();
    let mut components = HashSet::new();
    for source in sources {
        let paths = graph.paths_to_sink_from(source);
        if paths.is_empty() {
            errors.push(format!(
                "Unable to complete topology between input target '{}' and output target(s)",
                source
                    .to_string()
                    .rsplit_once("-source-")
                    .unwrap_or(("", ""))
                    .0
            ));
        } else {
            for path in paths {
                components.extend(path.into_iter().map(|key| key.to_string()));
            }
        }
    }

    if errors.is_empty() {
        Ok(components)
    } else {
        Err(errors)
    }
}

async fn build_unit_test(
    metadata: &UnitTestBuildMetadata,
    test: TestDefinition<String>,
    mut config_builder: ConfigBuilder,
) -> Result<UnitTest, Vec<String>> {
    let graph = Graph::new(
        graph_builder::nodes(&config_builder),
        config_builder.global.wildcard_matching.unwrap_or_default(),
    )?;
    let output_map = graph.output_map()?;
    let test = test.resolve_outputs(&output_map)?;

    let sources = metadata.hydrate_into_sources(&test.inputs)?;
    let (test_result_rxs, sinks) =
        metadata.hydrate_into_sinks(&test.name, &test.outputs, &test.no_outputs_from)?;

    config_builder.sources = sources;
    config_builder.sinks = sinks;
    #[cfg(feature = "enrichment-tables-memory")]
    disable_table_sources(&mut config_builder);
    expand_globs(&mut config_builder);

    // Original inputs may reference sources or transforms outside this test.
    // Inspect the connected paths before pruning those inputs; the final config
    // build below checks all remaining inputs.
    let graph = Graph::new(
        graph_builder::nodes(&config_builder),
        config_builder.global.wildcard_matching.unwrap_or_default(),
    )?;

    let mut valid_components = get_relevant_test_components(
        config_builder.sources.keys().collect::<Vec<_>>().as_ref(),
        &graph,
    )?;

    // Preserve the original unexpanded transform(s) which are valid test insertion points
    let unexpanded_transforms = valid_components
        .iter()
        .filter_map(|component| {
            component
                .split_once('.')
                .map(|(original_name, _)| original_name.to_string())
        })
        .collect::<Vec<_>>();
    valid_components.extend(unexpanded_transforms);

    // Enrichment tables consume inputs but are referenced dynamically in VRL transforms
    // (via get_enrichment_table_record). Since we can't statically analyze VRL usage,
    // we conservatively include all enrichment table inputs as valid components.
    enrichment_table_sinks(&config_builder.enrichment_tables)
        .for_each(|(_, sink)| valid_components.extend(sink.inputs));

    // Remove all transforms that are not relevant to the current test
    config_builder.transforms = config_builder
        .transforms
        .into_iter()
        .filter(|(key, _)| valid_components.contains(&key.to_string()))
        .collect();

    // Sanitize the inputs of all relevant transforms
    let graph = Graph::new(
        graph_builder::nodes(&config_builder),
        config_builder.global.wildcard_matching.unwrap_or_default(),
    )?;
    let valid_outputs = graph.output_map()?;
    for (_, transform) in &mut config_builder.transforms {
        let inputs = std::mem::take(&mut transform.inputs);
        transform.inputs = inputs
            .into_iter()
            .filter(|input| valid_outputs.contains_key(input))
            .collect();
    }

    if let Some(sink) = get_loose_end_outputs_sink(&config_builder) {
        config_builder
            .sinks
            .insert(ComponentKey::from(Uuid::new_v4().to_string()), sink);
    }
    let config = config_builder.build()?;
    let diff = config::ConfigDiff::initial(&config);
    let pieces = TopologyPiecesBuilder::new(&config, &diff).build().await?;

    Ok(UnitTest {
        name: test.name,
        config,
        pieces,
        test_result_rxs,
    })
}

/// Near the end of building a unit test, it's possible that we've included a
/// transform(s) with multiple outputs where at least one of its output is
/// consumed but its other outputs are left unconsumed.
///
/// To avoid warning logs that occur when building such topologies, we construct
/// a `NoOp` sink here whose sole purpose is to consume any "loose end" outputs.
fn get_loose_end_outputs_sink(config: &ConfigBuilder) -> Option<SinkOuter<String>> {
    let config = config.clone();
    let transform_ids = config.transforms.iter().flat_map(|(key, transform)| {
        get_transform_output_ids(
            transform.inner.as_ref(),
            key.clone(),
            config.schema.log_namespace(),
        )
        .map(|output| output.to_string())
        .collect::<Vec<_>>()
    });

    let mut loose_end_outputs = Vec::new();
    for id in transform_ids {
        if !config
            .transforms
            .iter()
            .any(|(_, transform)| transform.inputs.contains(&id))
            && !config
                .sinks
                .iter()
                .any(|(_, sink)| sink.inputs.contains(&id))
        {
            loose_end_outputs.push(id);
        }
    }

    if loose_end_outputs.is_empty() {
        None
    } else {
        let noop_sink = UnitTestSinkConfig {
            test_name: String::new(),
            transform_ids: vec![],
            result_tx: Arc::new(Mutex::new(None)),
            check: UnitTestSinkCheck::NoOp,
        };
        Some(SinkOuter::new(loose_end_outputs, noop_sink))
    }
}

fn build_and_validate_inputs(
    test_inputs: &[TestInput],
    available_insert_targets: &HashSet<ComponentKey>,
) -> Result<HashMap<ComponentKey, Vec<Event>>, Vec<String>> {
    let mut inputs = HashMap::new();
    let mut errors = Vec::new();
    if test_inputs.is_empty() {
        errors.push("must specify at least one input.".to_string());
        return Err(errors);
    }

    for (index, input) in test_inputs.iter().enumerate() {
        if available_insert_targets.contains(&input.insert_at) {
            match build_input_event(input) {
                Ok(input_event) => {
                    inputs
                        .entry(input.insert_at.clone())
                        .and_modify(|events: &mut Vec<Event>| {
                            events.push(input_event.clone());
                        })
                        .or_insert_with(|| vec![input_event]);
                }
                Err(error) => errors.push(error),
            }
        } else {
            errors.push(format!(
                "inputs[{index}]: unable to locate target transform '{}'",
                input.insert_at
            ));
        }
    }

    if errors.is_empty() {
        Ok(inputs)
    } else {
        Err(errors)
    }
}

#[derive(Default)]
pub(super) struct BuiltOutput {
    pub(super) expected_event_count: Option<usize>,
    pub(super) conditions: Vec<Vec<Condition>>,
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::default_trait_access,
    reason = "Preserve inferred default types"
)]
fn build_outputs(
    test_outputs: &[TestOutput],
) -> Result<IndexMap<Vec<OutputId>, BuiltOutput>, Vec<String>> {
    let mut outputs: IndexMap<Vec<OutputId>, BuiltOutput> = IndexMap::new();
    let mut errors = Vec::new();

    for output in test_outputs {
        let mut conditions = Vec::new();
        for (index, condition) in output
            .conditions
            .clone()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            match condition.build(&Default::default(), &Default::default()) {
                Ok(condition) => conditions.push(condition),
                Err(error) => errors.push(format!(
                    "failed to create test condition '{index}': {error}"
                )),
            }
        }

        let expected_event_count = output.expected_event_count;
        if expected_event_count == Some(0) && !conditions.is_empty() {
            errors.push(format!(
                "output for {:?} has expected_event_count of 0 but also defines conditions; \
                 conditions cannot be evaluated when no events are expected",
                output.extract_from
            ));
        }
        outputs
            .entry(output.extract_from.clone().to_vec())
            .and_modify(|existing| {
                if let (Some(prev), Some(new)) =
                    (existing.expected_event_count, expected_event_count)
                {
                    if prev != new {
                        errors.push(format!(
                            "conflicting expected_event_count for extract_from {:?}: {prev} vs {new}",
                            output.extract_from));
                    }
                } else if existing.expected_event_count.is_none() {
                    existing.expected_event_count = expected_event_count;
                }
                existing.conditions.push(conditions.clone());
            })
            .or_insert_with(|| BuiltOutput {
                expected_event_count,
                conditions: vec![conditions.clone()],
            });
    }

    // Post-merge validation: after merging entries that share the same
    // extract_from, reject any that ended up with expected_event_count of 0 and
    // non-empty conditions (which would pass vacuously against zero events).
    for (extract_from, built) in &outputs {
        if built.expected_event_count == Some(0) && built.conditions.iter().any(|c| !c.is_empty()) {
            errors.push(format!(
                "output for {extract_from:?} has expected_event_count of 0 but also defines conditions; \
                 conditions cannot be evaluated when no events are expected",
            ));
        }
    }

    if errors.is_empty() {
        Ok(outputs)
    } else {
        Err(errors)
    }
}

fn build_input_event(input: &TestInput) -> Result<Event, String> {
    match input.type_str.as_ref() {
        "raw" => match input.value.as_ref() {
            Some(v) => Ok(Event::Log(LogEvent::from_str_legacy(v.clone()))),
            None => Err("input type 'raw' requires the field 'value'".to_string()),
        },
        "vrl" => {
            if let Some(source) = &input.source {
                let result = vrl::compiler::compile(source, &vector_vrl_functions::all())
                    .map_err(|e| Formatter::new(source, e).to_string())?;

                let mut target = TargetValue {
                    value: value!({}),
                    metadata: value::Value::Object(value::ObjectMap::new()),
                    secrets: value::Secrets::default(),
                };

                let mut state = RuntimeState::default();
                let timezone = TimeZone::default();
                let mut ctx = Context::new(&mut target, &mut state, &timezone);

                result
                    .program
                    .resolve(&mut ctx)
                    .map(|_| {
                        Event::Log(LogEvent::from_parts(
                            target.value.clone(),
                            EventMetadata::default_with_value(target.metadata.clone()),
                        ))
                    })
                    .map_err(|e| e.to_string())
            } else {
                Err("input type 'vrl' requires the field 'source'".to_string())
            }
        }
        "log" => {
            if let Some(log_fields) = &input.log_fields {
                let mut event = LogEvent::from_str_legacy("");
                for (path, value) in log_fields {
                    event
                        .parse_path_and_insert(path, value.clone())
                        .map_err(|e| e.to_string())?;
                }
                Ok(event.into())
            } else {
                Err("input type 'log' requires the field 'log_fields'".to_string())
            }
        }
        "metric" => {
            if let Some(metric) = &input.metric {
                Ok(Event::Metric(metric.clone()))
            } else {
                Err("input type 'metric' requires the field 'metric'".to_string())
            }
        }
        _ => Err(format!(
            "unrecognized input type '{}', expected one of: 'raw', 'log' or 'metric'",
            input.type_str
        )),
    }
}
