use std::{any::Any, cell::RefCell, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::Serialize;
use serde_with::serde_as;
use stream_cancel::Tripwire;
use vector_lib::{
    buffers::{BufferConfig, BufferType},
    config::{AcknowledgementsConfig, GlobalOptions, Input},
    configurable::{
        Configurable, GenerateError, Metadata, NamedComponent,
        attributes::CustomAttribute,
        configurable_component,
        schema::{SchemaGenerator, SchemaObject},
    },
    id::Inputs,
    sink::VectorSink,
};
use vector_vrl_metrics::MetricsStorage;

use super::{
    ComponentKey, DynValidatedSink, ProxyConfig, Resource, dot_graph::GraphConfig, schema,
};
use vector_lib::extra_context::ExtraContext;

use crate::sinks::{Healthcheck, util::UriSerde};

/// A shared sink configuration.
///
/// Configurations are immutable once loaded, so the components that reference
/// one share it instead of cloning it.
#[derive(Clone)]
pub struct SharedSink(Arc<dyn SinkConfig>);

impl SharedSink {
    /// Creates a shared sink configuration.
    pub fn new<T: SinkConfig + 'static>(config: T) -> Self {
        Self(Arc::new(config))
    }
}

impl std::ops::Deref for SharedSink {
    type Target = dyn SinkConfig;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl AsRef<dyn SinkConfig> for SharedSink {
    fn as_ref(&self) -> &(dyn SinkConfig + 'static) {
        &*self.0
    }
}

impl std::fmt::Debug for SharedSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, formatter)
    }
}

impl Serialize for SharedSink {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SharedSink {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Self(Arc::from(Box::<dyn SinkConfig>::deserialize(
            deserializer,
        )?)))
    }
}

impl Configurable for SharedSink {
    fn referenceable_name() -> Option<&'static str> {
        Some("vector::sinks::Sinks")
    }

    fn metadata() -> Metadata {
        let mut metadata = Metadata::default();
        metadata.set_description("Configurable sinks in Vector.");
        metadata.add_custom_attribute(CustomAttribute::kv("docs::enum_tagging", "internal"));
        metadata.add_custom_attribute(CustomAttribute::kv("docs::enum_tag_field", "type"));
        metadata
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        vector_lib::configurable::component::SinkDescription::generate_schemas(generator)
    }
}

impl<T: SinkConfig + 'static> From<T> for SharedSink {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

/// Fully resolved sink component.
#[configurable_component]
#[derive(Clone, derive_more::Debug)]
pub struct SinkOuter<T>
where
    T: Configurable + Serialize + 'static,
{
    #[serde(default, skip_serializing_if = "vector_lib::serde::is_default")]
    pub graph: GraphConfig,

    pub inputs: Inputs<T>,

    /// The full URI to make HTTP healthcheck requests to.
    ///
    /// This must be a valid URI, which requires at least the scheme and host. All other
    /// components -- port, path, etc -- are allowed as well.
    #[configurable(deprecated, metadata(docs::hidden), validation(format = "uri"))]
    pub healthcheck_uri: Option<UriSerde>,

    #[serde(default, deserialize_with = "crate::serde::object_only")]
    pub healthcheck: SinkHealthcheckOptions,

    #[serde(default, skip_serializing_if = "vector_lib::serde::is_default")]
    pub buffer: BufferConfig,

    #[serde(default, skip_serializing_if = "vector_lib::serde::is_default")]
    pub proxy: ProxyConfig,

    /// Enable CPU usage metrics for this sink.
    ///
    /// When set to `true`, each poll of the sink task, and of the tasks it spawns (such as request
    /// building or HTTP connections), is timed using the OS thread CPU clock and the accumulated
    /// nanoseconds are reported as the `component_cpu_usage_ns_total` counter, tagged with
    /// `component_id`, `component_kind`, and `component_type`.
    ///
    /// Defaults to `false`. Enable only for sinks where CPU attribution is needed, as it adds a
    /// `clock_gettime` call on every future poll.
    ///
    /// CPU spent on threads or tasks that a third-party library manages on its own is not
    /// included. Notably, the `kafka` sink compresses batches and performs TLS and network I/O on
    /// librdkafka threads.
    ///
    /// On Windows, `component_cpu_usage_ns_total` is a rough estimate: thread CPU time advances
    /// only at the scheduler clock tick (typically 15.6 ms), so short polls are counted either as
    /// zero or as a whole tick.
    #[serde(default, skip_serializing_if = "vector_lib::serde::is_default")]
    pub measure_cpu_usage: bool,

    #[serde(flatten)]
    #[configurable(metadata(docs::hidden))]
    pub inner: SharedSink,

    /// Validated state, filled in during config compilation.
    ///
    /// This is the erased state produced by `ValidatedSink::validate`, retained so
    /// the topology builder can build the sink without re-validating. It is never serialized
    /// or diffed (see `#[serde(skip)]`), and is shared (via `Arc`) so enrichment-table-derived
    /// sinks can carry it without cloning the underlying value.
    #[serde(skip)]
    #[debug(skip)]
    pub(crate) validated: Option<Arc<dyn Any + Send + Sync>>,
}

impl<T> SinkOuter<T>
where
    T: Configurable + Serialize,
{
    /// Builds the sink from the retained validated state.
    ///
    /// Every sink participates in the validated lifecycle, so the validated state is
    /// always present (filled in during config compilation) and the sink is built
    /// through the `DynValidatedSink` boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if the sink or its healthcheck cannot be built, for example when an
    /// HTTP client, credentials, or other environment-dependent resources cannot be set up.
    ///
    /// # Panics
    ///
    /// Panics if the validated state is missing because the sink was not validated during
    /// config compilation, or if its type does not match the sink's expected validated state type.
    pub async fn build(&self, cx: SinkContext) -> crate::Result<(VectorSink, Healthcheck)> {
        let validated = self
            .validated
            .as_ref()
            .expect("validated state missing for migrated sink");
        let dyn_sink: &dyn DynValidatedSink = self.inner.as_ref();
        dyn_sink.build_dyn(validated.as_ref(), cx).await
    }
    pub fn new<I, IS>(inputs: I, inner: IS) -> SinkOuter<T>
    where
        I: IntoIterator<Item = T>,
        IS: Into<SharedSink>,
    {
        SinkOuter {
            inputs: Inputs::from_iter(inputs),
            buffer: BufferConfig::default(),
            healthcheck: SinkHealthcheckOptions::default(),
            healthcheck_uri: None,
            inner: inner.into(),
            proxy: ProxyConfig::default(),
            measure_cpu_usage: false,
            graph: GraphConfig::default(),
            validated: None,
        }
    }

    pub fn resources(&self, id: &ComponentKey) -> Vec<Resource> {
        let mut resources = self.inner.resources();
        for stage in self.buffer.stages() {
            match stage {
                BufferType::Memory { .. } => {}
                BufferType::DiskV2 { .. } => resources.push(Resource::DiskBuffer(id.to_string())),
            }
        }
        resources
    }

    pub fn healthcheck(&self) -> SinkHealthcheckOptions {
        if self.healthcheck_uri.is_some() && self.healthcheck.uri.is_some() {
            warn!(
                "Both `healthcheck.uri` and `healthcheck_uri` options are specified. Using value of `healthcheck.uri`."
            );
        } else if self.healthcheck_uri.is_some() {
            warn!(
                "The `healthcheck_uri` option has been deprecated, use `healthcheck.uri` instead."
            );
        }
        SinkHealthcheckOptions {
            uri: self
                .healthcheck
                .uri
                .clone()
                .or_else(|| self.healthcheck_uri.clone()),
            ..self.healthcheck.clone()
        }
    }

    pub const fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }

    pub(super) fn map_inputs<U>(self, f: impl Fn(&T) -> U) -> SinkOuter<U>
    where
        U: Configurable + Serialize,
    {
        let inputs = self.inputs.iter().map(f).collect::<Vec<_>>();
        self.with_inputs(inputs)
    }

    pub(crate) fn with_inputs<I, U>(self, inputs: I) -> SinkOuter<U>
    where
        I: IntoIterator<Item = U>,
        U: Configurable + Serialize,
    {
        SinkOuter {
            inputs: Inputs::from_iter(inputs),
            inner: self.inner,
            buffer: self.buffer,
            healthcheck: self.healthcheck,
            healthcheck_uri: self.healthcheck_uri,
            proxy: self.proxy,
            measure_cpu_usage: self.measure_cpu_usage,
            graph: self.graph,
            validated: self.validated,
        }
    }
}

/// Healthcheck configuration.
#[serde_as]
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(default)]
pub struct SinkHealthcheckOptions {
    /// Whether or not to check the health of the sink when Vector starts up.
    pub enabled: bool,

    /// Timeout duration for healthcheck in seconds.
    #[serde_as(as = "serde_with::DurationSecondsWithFrac<f64>")]
    #[serde(
        default = "default_healthcheck_timeout",
        skip_serializing_if = "is_default_healthcheck_timeout"
    )]
    pub timeout: Duration,

    /// The full URI to make HTTP healthcheck requests to.
    ///
    /// This must be a valid URI, which requires at least the scheme and host. All other
    /// components -- port, path, etc -- are allowed as well.
    #[configurable(validation(format = "uri"))]
    pub uri: Option<UriSerde>,
}

const fn default_healthcheck_timeout() -> Duration {
    Duration::from_secs(10)
}

fn is_default_healthcheck_timeout(timeout: &Duration) -> bool {
    timeout == &default_healthcheck_timeout()
}

impl Default for SinkHealthcheckOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            uri: None,
            timeout: default_healthcheck_timeout(),
        }
    }
}

impl From<UriSerde> for SinkHealthcheckOptions {
    fn from(uri: UriSerde) -> Self {
        Self {
            uri: Some(uri),
            ..Default::default()
        }
    }
}

/// Generalized interface for describing and building sink components.
#[async_trait]
#[typetag::serde(tag = "type")]
pub trait SinkConfig: NamedComponent + core::fmt::Debug + Send + Sync + DynValidatedSink {
    /// Builds the sink with the given context.
    ///
    /// This default validates the sink structure on the fly and builds from the
    /// validated state. The topology normally uses `SinkOuter::build`, which builds
    /// from the validated state retained during config compilation.
    ///
    /// # Errors
    ///
    /// If an error occurs while building the sink, an error variant explaining the issue is
    /// returned.
    async fn build(&self, cx: SinkContext) -> crate::Result<(VectorSink, Healthcheck)> {
        let validated = self.validate_dyn()?;
        self.build_dyn(&*validated, cx).await
    }

    /// Gets the input configuration for this sink.
    fn input(&self) -> Input;

    /// Gets the files to watch to trigger reload
    fn files_to_watch(&self) -> Vec<&PathBuf> {
        Vec::new()
    }

    /// Gets the list of resources, if any, used by this sink.
    ///
    /// Resources represent dependencies -- network ports, file descriptors, and so on -- that
    /// cannot be shared between components at runtime. This ensures that components can not be
    /// configured in a way that would deadlock the spawning of a topology, and as well, allows
    /// Vector to determine the correct order for rebuilding a topology during configuration reload
    /// when resources must first be reclaimed before being reassigned, and so on.
    fn resources(&self) -> Vec<Resource> {
        Vec::new()
    }

    /// Returns this sink's template-confinement config, if it supports confinement.
    ///
    /// The topology uses this to own the `vector_security_confinement_disabled`
    /// gauge for the sink's lifetime. `None` (the default) means the sink does
    /// not participate in template confinement and emits no gauge.
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        None
    }

    /// Gets the acknowledgements configuration for this sink.
    fn acknowledgements(&self) -> &AcknowledgementsConfig;
}

#[derive(Clone, Debug)]
pub struct SinkContext {
    pub healthcheck: SinkHealthcheckOptions,
    pub globals: GlobalOptions,
    pub enrichment_tables: vector_lib::enrichment::TableRegistry,
    pub metrics_storage: MetricsStorage,
    pub proxy: ProxyConfig,
    pub schema: schema::Options,
    pub app_name: String,
    pub app_name_slug: String,

    /// Extra context data provided by the running app and shared across all components. This can be
    /// used to pass shared settings or other data from outside the components.
    pub extra_context: ExtraContext,

    /// Resolves to `true` when the topology detaches this sink's input to replace the sink, for
    /// example when a configuration reload reuses the sink's buffer.
    ///
    /// The detached input also ends, but a sink cannot tell that apart from a normal end of input
    /// (for example during shutdown), and it cannot see the end at all while it still holds a
    /// prefetched event. Sinks that retry failed sends indefinitely can watch this to stop
    /// retrying against a destination that is being reconfigured. `None` when the sink is not
    /// run by a topology.
    pub input_detach: Option<Tripwire>,
}

impl Default for SinkContext {
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::default_trait_access,
        reason = "Preserve inferred default types"
    )]
    fn default() -> Self {
        Self {
            healthcheck: SinkHealthcheckOptions::default(),
            globals: GlobalOptions::default(),
            enrichment_tables: Default::default(),
            metrics_storage: MetricsStorage::default(),
            proxy: ProxyConfig::default(),
            schema: Default::default(),
            app_name: crate::get_app_name().to_string(),
            app_name_slug: crate::get_slugified_app_name(),
            extra_context: ExtraContext::default(),
            input_detach: None,
        }
    }
}

impl SinkContext {
    pub const fn globals(&self) -> &GlobalOptions {
        &self.globals
    }

    pub const fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }
}
