use vector_lib::configurable::configurable_component;

mod basic;
pub use self::basic::BasicTransformConfig;

mod noop;
pub use self::noop::NoopTransformConfig;
pub(crate) use self::noop::busy_spin;

mod error_definitions;
pub use self::error_definitions::ErrorDefinitionTransformConfig;

mod recording;
pub use self::recording::Recorded;
pub use self::recording::RecordingTransformConfig;

/// Transform types.
#[configurable_component]
#[derive(Clone, Debug)]
pub enum TransformType {
    /// Transforms an individual event.
    Function,

    /// Transforms an individual event, but can send the transformed event(s) to different
    /// downstream outputs.
    Synchronous,

    /// Transforms events in an asynchronous iterator.
    Task,
}
