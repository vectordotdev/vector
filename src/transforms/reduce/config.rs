use std::{collections::HashMap, num::NonZeroUsize, time::Duration};

use indexmap::IndexMap;
use serde_with::serde_as;
use vector_lib::{configurable::configurable_component, lookup::lookup_v2::ConfigTargetPath};
use vrl::{
    path::{OwnedSegment, PathPrefix, parse_target_path},
    prelude::{Collection, KeyString, Kind},
};

use crate::{
    conditions::AnyCondition,
    config::{
        DataType, Input, OutputId, TransformConfig, TransformContext, TransformOutput, schema,
    },
    schema::Definition,
    transforms::{
        Transform,
        reduce::{
            merge_strategy::MergeStrategy,
            transform::{MAX_SHARDS, Reduce, ShardedReduce},
        },
    },
};

/// Configuration for the `reduce` transform.
#[serde_as]
#[configurable_component(transform(
    "reduce",
    "Collapse multiple log events into a single event based on a set of conditions and merge strategies.",
))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub struct ReduceConfig {
    /// The maximum period of time to wait after the last event is received, in milliseconds, before
    /// a combined event should be considered complete.
    #[serde(default = "default_expire_after_ms")]
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[derivative(Default(value = "default_expire_after_ms()"))]
    #[configurable(metadata(docs::human_name = "Expire After"))]
    pub expire_after_ms: Duration,

    /// If supplied, every time this interval elapses for a given grouping, the reduced value
    /// for that grouping is flushed. Checked every `flush_period_ms`.
    #[serde_as(as = "Option<serde_with::DurationMilliSeconds<u64>>")]
    #[derivative(Default(value = "Option::None"))]
    #[configurable(metadata(docs::human_name = "End-Every Period"))]
    pub end_every_period_ms: Option<Duration>,

    /// The interval to check for and flush any expired events, in milliseconds.
    #[serde(default = "default_flush_period_ms")]
    #[serde_as(as = "serde_with::DurationMilliSeconds<u64>")]
    #[derivative(Default(value = "default_flush_period_ms()"))]
    #[configurable(metadata(docs::human_name = "Flush Period"))]
    pub flush_period_ms: Duration,

    /// The maximum number of events to group together.
    pub max_events: Option<NonZeroUsize>,

    /// The number of parallel tasks (shards) that reduce events. Each shard reduces its own
    /// subset of groups.
    ///
    /// Groups are distributed across tasks by hashing their `group_by` values, so all events of a
    /// group are always reduced by the same task, in arrival order. Only the order of output events
    /// across different groups can differ from the input order.
    ///
    /// This option has no effect when `group_by` is empty, because all events then belong to a
    /// single group that one task reduces. The maximum value is `128`.
    ///
    /// When `expire_after_ms` and `end_every_period_ms` are at least 100 milliseconds, events
    /// reach their task in batches, so an event can arrive up to 5 milliseconds later than with a
    /// single task. Near either timeout, this can change which events end up in a group: for
    /// example, with `expire_after_ms: 100` and `flush_period_ms: 1`, an event arriving 98
    /// milliseconds after the previous one of its group can still start a new group. Below 100
    /// milliseconds, events are sent to their task without batching.
    #[serde(default = "default_concurrency")]
    #[derivative(Default(value = "default_concurrency()"))]
    #[configurable(metadata(docs::human_name = "Concurrency"))]
    #[configurable(validation(range(min = 1, max = 128)))]
    pub concurrency: NonZeroUsize,

    /// An ordered list of fields by which to group events.
    ///
    /// Each group with matching values for the specified keys is reduced independently, allowing
    /// you to keep independent event streams separate. Note that each field specified, will be reduced
    /// with the default merge strategy based on its type unless a merge strategy is explicitly defined
    /// in `merge_strategies`.
    ///
    /// This field is optional and when not specified, all events are reduced in a single group.
    ///
    /// For example, if `group_by = ["host", "region"]`, then all incoming events that have the same
    /// host and region are grouped together before being reduced.
    #[serde(default)]
    #[configurable(metadata(
        docs::examples = "request_id",
        docs::examples = "user_id",
        docs::examples = "transaction_id",
    ))]
    pub group_by: Vec<ConfigTargetPath>,

    /// A map of field names to custom merge strategies.
    ///
    /// For each field specified, the given strategy is used for combining events rather than
    /// the default behavior.
    ///
    /// The default behavior is as follows:
    ///
    /// - The first value of a string field is kept and subsequent values are discarded.
    /// - For timestamp fields the first is kept and a new field `[field-name]_end` is added with
    ///   the last received timestamp value.
    /// - Numeric values are summed.
    /// - For nested paths, the field value is retrieved and then reduced using the default strategies mentioned above (unless explicitly specified otherwise).
    #[serde(default)]
    pub merge_strategies: IndexMap<KeyString, MergeStrategy>,

    /// A condition used to distinguish the final event of a transaction.
    ///
    /// If this condition resolves to `true` for an event, the current transaction is immediately
    /// flushed with this event.
    pub ends_when: Option<AnyCondition>,

    /// A condition used to distinguish the first event of a transaction.
    ///
    /// If this condition resolves to `true` for an event, the previous transaction is flushed
    /// (without this event) and a new transaction is started.
    pub starts_when: Option<AnyCondition>,
}

const fn default_expire_after_ms() -> Duration {
    Duration::from_secs(30)
}

const fn default_flush_period_ms() -> Duration {
    Duration::from_secs(1)
}

impl_generate_config_from_default!(ReduceConfig);

const fn default_concurrency() -> NonZeroUsize {
    NonZeroUsize::MIN
}

#[async_trait::async_trait]
#[typetag::serde(name = "reduce")]
impl TransformConfig for ReduceConfig {
    async fn build(&self, context: &TransformContext) -> crate::Result<Transform> {
        let reduce = Reduce::new(self, &context.enrichment_tables, &context.metrics_storage)?;
        Ok(if self.concurrency.get() > 1 && reduce.has_group_by() {
            Transform::event_task(ShardedReduce::new(reduce, self.concurrency))
        } else {
            Transform::event_task(reduce)
        })
    }

    fn input(&self) -> Input {
        Input::log()
    }

    fn outputs(
        &self,
        _: &TransformContext,
        input_definitions: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        // Events may be combined, so there isn't a true single "source" for events.
        // All of the definitions must be merged.
        let merged_definition: Definition = input_definitions
            .iter()
            .map(|(_output, definition)| definition.clone())
            .reduce(Definition::merge)
            .unwrap_or_else(Definition::any);

        let mut schema_definition = merged_definition;

        for (key, merge_strategy) in &self.merge_strategies {
            let Ok(key) = parse_target_path(key) else {
                continue;
            };

            let input_kind = match key.prefix {
                PathPrefix::Event => schema_definition.event_kind().at_path(&key.path),
                PathPrefix::Metadata => schema_definition.metadata_kind().at_path(&key.path),
            };

            let new_kind = match merge_strategy {
                MergeStrategy::Discard | MergeStrategy::Retain => {
                    /* does not change the type */
                    input_kind.clone()
                }
                MergeStrategy::Sum | MergeStrategy::Max | MergeStrategy::Min => {
                    // only keeps integer / float values
                    match (input_kind.contains_integer(), input_kind.contains_float()) {
                        (true, true) => Kind::float().or_integer(),
                        (true, false) => Kind::integer(),
                        (false, true) => Kind::float(),
                        (false, false) => Kind::undefined(),
                    }
                }
                MergeStrategy::Array => {
                    let unknown_kind = input_kind.clone();
                    Kind::array(Collection::empty().with_unknown(unknown_kind))
                }
                MergeStrategy::Concat => {
                    let mut new_kind = Kind::never();

                    if input_kind.contains_bytes() {
                        new_kind.add_bytes();
                    }
                    if let Some(array) = input_kind.as_array() {
                        // array elements can be either any type that the field can be, or any
                        // element of the array
                        let array_elements = array.reduced_kind().union(input_kind.without_array());
                        new_kind.add_array(Collection::empty().with_unknown(array_elements));
                    }
                    new_kind
                }
                MergeStrategy::ConcatNewline | MergeStrategy::ConcatRaw => {
                    // can only produce bytes (or undefined)
                    if input_kind.contains_bytes() {
                        Kind::bytes()
                    } else {
                        Kind::undefined()
                    }
                }
                MergeStrategy::ShortestArray | MergeStrategy::LongestArray => {
                    if let Some(array) = input_kind.as_array() {
                        Kind::array(array.clone())
                    } else {
                        Kind::undefined()
                    }
                }
                MergeStrategy::FlatUnique => {
                    let mut array_elements = input_kind.without_array().without_object();
                    if let Some(array) = input_kind.as_array() {
                        array_elements = array_elements.union(array.reduced_kind());
                    }
                    if let Some(object) = input_kind.as_object() {
                        array_elements = array_elements.union(object.reduced_kind());
                    }
                    Kind::array(Collection::empty().with_unknown(array_elements))
                }
            };

            // all of the merge strategies are optional. They won't produce a value unless a value actually exists
            let new_kind = if input_kind.contains_undefined() {
                new_kind.or_undefined()
            } else {
                new_kind
            };

            schema_definition = schema_definition.with_field(&key, new_kind, None);
        }

        // the same schema definition is used for all inputs
        let mut output_definitions = HashMap::new();
        for (output, _input) in input_definitions {
            output_definitions.insert(output.clone(), schema_definition.clone());
        }

        vec![TransformOutput::new(DataType::Log, output_definitions)]
    }

    fn validate_structure(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if self.ends_when.is_some() && self.starts_when.is_some() {
            errors.push("only one of `ends_when` and `starts_when` can be provided".to_string());
        }

        if self.concurrency.get() > MAX_SHARDS {
            errors.push(format!("`concurrency` must be at most {MAX_SHARDS}"));
        }

        for (path, _) in &self.merge_strategies {
            match parse_target_path(path) {
                Err(_) => errors.push(format!("Could not parse path: `{path}`")),
                Ok(parsed) if parsed.path.segments.iter().any(OwnedSegment::is_index) => {
                    errors.push(format!(
                        "Merge strategies with indexes are currently not supported. Path: `{path}`"
                    ));
                }
                Ok(_) => {}
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn validate_with_context(&self, context: &TransformContext) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if let Some(Err(e)) = self
            .ends_when
            .as_ref()
            .map(|c| c.validate(&context.enrichment_tables, &context.metrics_storage))
        {
            errors.push(format!("ends_when: {e}"));
        }
        if let Some(Err(e)) = self
            .starts_when
            .as_ref()
            .map(|c| c.validate(&context.enrichment_tables, &context.metrics_storage))
        {
            errors.push(format!("starts_when: {e}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn validates_group_by_paths() {
        let valid = serde_yaml::from_str::<ReduceConfig>(
            "group_by:\n  - .request_id\n  - \"%metadata[0]\"\n",
        );
        assert!(valid.is_ok());

        let invalid = serde_yaml::from_str::<ReduceConfig>("group_by:\n  - .request_id.\n");
        assert!(invalid.is_err());

        let empty = serde_yaml::from_str::<ReduceConfig>("{}").unwrap();
        assert_eq!(empty.group_by, Vec::new());
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<ReduceConfig>();
    }

    #[test]
    fn concurrency_is_capped() {
        let config = |concurrency: usize| {
            serde_yaml::from_str::<ReduceConfig>(&format!("concurrency: {concurrency}\n")).unwrap()
        };

        assert_eq!(config(128).validate_structure(), Ok(()));
        assert_eq!(
            config(129).validate_structure(),
            Err(vec!["`concurrency` must be at most 128".to_string()])
        );
    }
}
