use vector_lib::{config::clone_input_definitions, configurable::configurable_component};

use super::transform::Window;
use crate::{
    conditions::AnyCondition,
    config::{
        DataType, GenerateConfig, Input, OutputId, TransformConfig, TransformContext,
        TransformOutput,
    },
    schema,
    transforms::Transform,
};

/// Configuration for the `window` transform.
#[configurable_component(transform(
    "window",
    "Apply a buffered sliding window over the stream of events and flush it based on supplied criteria"
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct WindowConfig {
    /// A condition used to pass events through the transform without buffering.
    ///
    /// If the condition resolves to `true` for an event, the event is immediately forwarded without
    /// buffering and without preserving the original order of events. Use with caution if the sink
    /// cannot handle out of order events.
    pub forward_when: Option<AnyCondition>,

    /// A condition used to flush the events.
    ///
    /// If the condition resolves to `true` for an event, the whole window is immediately flushed,
    /// including the event itself, and any following events if `num_events_after` is more than zero.
    pub flush_when: AnyCondition,

    /// The maximum number of events to keep before the event matched by the `flush_when` condition.
    #[serde(default = "default_events_before")]
    pub num_events_before: usize,

    /// The maximum number of events to keep after the event matched by the `flush_when` condition.
    #[serde(default = "default_events_after")]
    pub num_events_after: usize,
}

impl GenerateConfig for WindowConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(r#"flush_when: '.message == "value"'"#).unwrap()
    }
}

const fn default_events_before() -> usize {
    100
}

const fn default_events_after() -> usize {
    0
}

#[async_trait::async_trait]
#[typetag::serde(name = "window")]
impl TransformConfig for WindowConfig {
    async fn build(&self, context: &TransformContext) -> crate::Result<Transform> {
        Ok(Transform::stateful(
            Window::new(
                self.forward_when
                    .as_ref()
                    .map(|condition| {
                        condition.build(&context.enrichment_tables, &context.metrics_storage)
                    })
                    .transpose()?,
                self.flush_when
                    .build(&context.enrichment_tables, &context.metrics_storage)?,
                self.num_events_before,
                self.num_events_after,
            )
            .unwrap(),
        ))
    }

    fn input(&self) -> Input {
        Input::new(DataType::Log)
    }

    fn outputs(
        &self,
        _: &TransformContext,
        input_definitions: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        // The event is not modified, so the definition is passed through as-is
        vec![TransformOutput::new(
            DataType::Log,
            clone_input_definitions(input_definitions),
        )]
    }

    fn validate_with_context(
        &self,
        context: &TransformContext,
    ) -> Result<Vec<String>, Vec<String>> {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        if let Some(result) = self
            .forward_when
            .as_ref()
            .map(|c| c.validate(&context.enrichment_tables, &context.metrics_storage))
        {
            match result {
                Ok(w) => warnings.extend(w.into_iter().map(|w| format!("forward_when: {w}"))),
                Err(e) => errors.push(format!("forward_when: {e}")),
            }
        }
        match self
            .flush_when
            .validate(&context.enrichment_tables, &context.metrics_storage)
        {
            Ok(w) => warnings.extend(w.into_iter().map(|w| format!("flush_when: {w}"))),
            Err(e) => errors.push(format!("flush_when: {e}")),
        }
        if errors.is_empty() {
            Ok(warnings)
        } else {
            Err(errors)
        }
    }
}
