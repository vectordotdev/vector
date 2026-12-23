use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use vector_lib::{
    config::{DataType, Input, TransformOutput},
    configurable::configurable_component,
    event::Event,
    schema,
    transform::{FunctionTransform, OutputBuffer, Transform},
};

use crate::config::{OutputId, TransformConfig, TransformContext};

pub type Recorded = Arc<Mutex<HashMap<String, Option<i64>>>>;

/// Configuration for the `test_basic` transform.
#[configurable_component(transform("test_recording", "Test (recordibf timestamps)"))]
#[derive(Clone, Debug, Default)]
pub struct RecordingTransformConfig {
    #[serde(skip)]
    pub(crate) recorded: Recorded,
}

impl_generate_config_from_default!(RecordingTransformConfig);

impl RecordingTransformConfig {
    #[must_use]
    pub const fn new(recorded: Recorded) -> Self {
        Self { recorded }
    }
}

#[async_trait]
#[typetag::serde(name = "test_recording")]
impl TransformConfig for RecordingTransformConfig {
    async fn build(&self, _globals: &TransformContext) -> crate::Result<Transform> {
        Ok(Transform::stateless(RecordingTransform {
            recorded: Arc::clone(&self.recorded),
        }))
    }

    fn input(&self) -> Input {
        Input::all()
    }

    fn outputs(
        &self,
        _: &TransformContext,
        definitions: &[(OutputId, schema::Definition)],
    ) -> Vec<TransformOutput> {
        vec![TransformOutput::new(
            DataType::all_bits(),
            definitions
                .iter()
                .map(|(output, definition)| (output.clone(), definition.clone()))
                .collect(),
        )]
    }
}

#[derive(Clone, Debug)]
struct RecordingTransform {
    recorded: Recorded,
}

impl FunctionTransform for RecordingTransform {
    fn transform(&self, output: &mut OutputBuffer, event: Event) {
        if let Event::Log(log) = &event {
            self.recorded.lock().unwrap().insert(
                log.get_message().unwrap().to_string_lossy().into_owned(),
                log.metadata().get_arrival_timestamp_millis(),
            );
        }
        output.push(event);
    }
}
