use std::{collections::HashMap, convert::TryFrom};

use futures::{FutureExt, TryFutureExt};
use vector_lib::{
    configurable::configurable_component,
    event::ObjectMap,
    internal_event::emit,
    lookup::{event_path, lookup_v2::ConfigValuePath},
    schema::Requirement,
    stream::BatcherSettings,
};
use vrl::value::Kind;

use crate::{
    codecs::Transformer,
    config::{AcknowledgementsConfig, DataType, Input, SinkConfig, SinkContext, ValidatedSink},
    event::{EventRef, LogEvent, Value},
    http::QueryParameters,
    internal_events::TemplateRenderingError,
    sinks::{
        Healthcheck, VectorSink,
        elasticsearch::{
            Distribution, ElasticsearchApiVersion, ElasticsearchAuthConfig, ElasticsearchCommon,
            ElasticsearchCommonMode, ElasticsearchMode, ParseError, VersionType,
            health::ElasticsearchHealthLogic,
            retry::ElasticsearchRetryLogic,
            service::{ElasticsearchService, HttpRequestBuilder},
            sink::ElasticsearchSink,
        },
        util::{
            BatchConfig, Compression, HttpEndpoint, RealtimeSizeBasedDefaultBatchSettings,
            TowerRequestSettings, http::RequestConfig, service::HealthConfig,
        },
    },
    template::{ConfinedTemplate, ConfinementConfig, Template, UnconfinedTemplate},
    tls::TlsConfig,
    transforms::metric_to_log::MetricToLogConfig,
};

/// The field name for the timestamp required by data stream mode
pub const DATA_STREAM_TIMESTAMP_KEY: &str = "@timestamp";

/// The Amazon OpenSearch service type, either managed or serverless; primarily, selects the
/// correct AWS service to use when calculating the AWS v4 signature + disables features
/// unsupported by serverless: Elasticsearch API version autodetection, health checks
#[configurable_component]
#[derive(Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
#[derive(Default)]
pub enum OpenSearchServiceType {
    /// Elasticsearch or OpenSearch Managed domain
    #[default]
    Managed,
    /// OpenSearch Serverless collection
    Serverless,
}

impl OpenSearchServiceType {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            OpenSearchServiceType::Managed => "es",
            OpenSearchServiceType::Serverless => "aoss",
        }
    }
}

/// Configuration for the `elasticsearch` sink.
#[configurable_component(sink("elasticsearch", "Index observability events in Elasticsearch."))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ElasticsearchConfig {
    /// The Elasticsearch endpoint to send logs to.
    ///
    /// The endpoint must contain an HTTP scheme, and may specify a
    /// hostname or IP address and port.
    #[serde(default)]
    #[configurable(
        deprecated = "This option has been deprecated, the `endpoints` option should be used instead."
    )]
    #[configurable(required_one_of = "endpoint")]
    pub endpoint: Option<HttpEndpoint>,

    /// A list of Elasticsearch endpoints to send logs to.
    ///
    /// The endpoint must contain an HTTP scheme, and may specify a
    /// hostname or IP address and port.
    /// The endpoint may include basic authentication credentials,
    /// e.g., `https://user:password@example.com`. If credentials are provided in the endpoint,
    /// they will be used to authenticate against Elasticsearch.
    ///
    /// If `auth` is specified and the endpoint contains credentials,
    /// a configuration error will be raised.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "http://10.24.32.122:9000"))]
    #[configurable(metadata(docs::examples = "https://example.com"))]
    #[configurable(metadata(docs::examples = "https://user:password@example.com"))]
    #[configurable(required_one_of = "endpoint")]
    pub endpoints: Vec<HttpEndpoint>,

    /// The [`doc_type`][doc_type] for your index data.
    ///
    /// This is only relevant for Elasticsearch <= 6.X. If you are using >= 7.0 you do not need to
    /// set this option since Elasticsearch has removed it.
    ///
    /// [doc_type]: https://www.elastic.co/guide/en/elasticsearch/reference/6.8/actions-index.html
    #[serde(default = "default_doc_type")]
    pub doc_type: String,

    /// The API version of Elasticsearch.
    ///
    /// Amazon OpenSearch Serverless requires this option to be set to `auto` (the default).
    #[serde(default)]
    pub api_version: ElasticsearchApiVersion,

    /// Whether or not to send the `type` field to Elasticsearch.
    ///
    /// The `type` field was deprecated in Elasticsearch 7.x and removed in Elasticsearch 8.x.
    ///
    /// If enabled, the `doc_type` option is ignored.
    #[serde(default)]
    #[configurable(
        deprecated = "This option has been deprecated, the `api_version` option should be used instead."
    )]
    pub suppress_type_name: bool,

    /// Whether or not to retry successful requests containing partial failures.
    ///
    /// To avoid duplicates in Elasticsearch, please use option `id_key`.
    #[serde(default)]
    pub request_retry_partial: bool,

    /// The name of the event key that should map to Elasticsearch’s [`_id` field][es_id].
    ///
    /// By default, the `_id` field is not set, which allows Elasticsearch to set this
    /// automatically. Setting your own Elasticsearch IDs can [hinder performance][perf_doc].
    ///
    /// [es_id]: https://www.elastic.co/guide/en/elasticsearch/reference/current/mapping-id-field.html
    /// [perf_doc]: https://www.elastic.co/guide/en/elasticsearch/reference/master/tune-for-indexing-speed.html#_use_auto_generated_ids
    #[serde(default)]
    #[configurable(metadata(docs::examples = "id"))]
    #[configurable(metadata(docs::examples = "_id"))]
    pub id_key: Option<ConfigValuePath>,

    /// The name of the pipeline to apply.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "pipeline-name"))]
    pub pipeline: Option<String>,

    #[serde(default)]
    pub mode: ElasticsearchMode,

    #[serde(default)]
    pub compression: Compression,

    #[serde(skip_serializing_if = "crate::serde::is_default", default)]
    pub encoding: Transformer,

    #[serde(default)]
    pub batch: BatchConfig<RealtimeSizeBasedDefaultBatchSettings>,

    #[serde(default)]
    pub request: RequestConfig,

    pub auth: Option<ElasticsearchAuthConfig>,

    /// Custom parameters to add to the query string for each HTTP request sent to Elasticsearch.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "query_examples()"))]
    pub query: Option<QueryParameters>,

    #[serde(default)]
    #[cfg(feature = "aws-core")]
    pub aws: Option<crate::aws::RegionOrEndpoint>,

    /// Amazon OpenSearch service type
    #[serde(default)]
    pub opensearch_service_type: OpenSearchServiceType,

    #[serde(default)]
    pub tls: Option<TlsConfig>,

    #[serde(default)]
    #[serde(rename = "distribution")]
    pub endpoint_health: Option<HealthConfig>,

    // TODO: `bulk` and `data_stream` are each only relevant if the `mode` is set to their
    // corresponding mode. An improvement to look into would be to extract the `BulkConfig` and
    // `DataStreamConfig` into the `mode` enum variants. Doing so would remove them from the root
    // of the config here and thus any post serde config parsing manual error prone logic.
    #[serde(alias = "normal", default)]
    pub bulk: BulkConfig,

    #[serde(default)]
    pub data_stream: Option<DataStreamConfig>,

    #[serde(default)]
    pub metrics: Option<MetricToLogConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    #[serde(flatten)]
    pub confinement: ConfinementConfig,
}

fn default_doc_type() -> String {
    "_doc".to_owned()
}

fn query_examples() -> HashMap<String, String> {
    HashMap::<_, _>::from_iter([("X-Powered-By".to_owned(), "Vector".to_owned())])
}

impl Default for ElasticsearchConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            endpoints: vec![],
            doc_type: default_doc_type(),
            api_version: ElasticsearchApiVersion::default(),
            suppress_type_name: false,
            request_retry_partial: false,
            id_key: None,
            pipeline: None,
            mode: ElasticsearchMode::default(),
            compression: Compression::default(),
            encoding: Transformer::default(),
            batch: BatchConfig::default(),
            request: RequestConfig::default(),
            auth: None,
            query: None,
            #[cfg(feature = "aws-core")]
            aws: None,
            opensearch_service_type: OpenSearchServiceType::default(),
            tls: None,
            endpoint_health: None,
            bulk: BulkConfig::default(), // the default mode is Bulk
            data_stream: None,
            metrics: None,
            acknowledgements: AcknowledgementsConfig::default(),
            confinement: ConfinementConfig::default(),
        }
    }
}

impl ElasticsearchConfig {
    /// Build the render-capable [`ElasticsearchCommonMode`], confining the templated fields of the
    /// active mode. `common_mode()` ignores the inactive branch, so a leftover unused template
    /// (e.g. a `bulk.index` in a config that runs in `data_stream` mode) is never confined and
    /// cannot reject an otherwise-valid config.
    ///
    /// # Errors
    /// Returns an error if an active routing template fails confinement validation.
    pub fn common_mode(
        &self,
        component_name: &'static str,
    ) -> crate::Result<ElasticsearchCommonMode> {
        match self.mode {
            ElasticsearchMode::Bulk => Ok(ElasticsearchCommonMode::Bulk {
                // Only `index` is a routing field, so it is the only bulk template that is confined.
                // `action` and `version` are not routing values and render unconfined, hence their
                // `UnconfinedTemplate` type.
                index: self.bulk.index.clone().confine(
                    &self.confinement,
                    component_name,
                    "bulk.index",
                )?,
                template_fallback_index: self.bulk.template_fallback_index.clone(),
                action: self.bulk.action.clone(),
                version: self.bulk.version.clone(),
                version_type: self.bulk.version_type,
            }),
            ElasticsearchMode::DataStream => Ok(ElasticsearchCommonMode::DataStream(
                self.data_stream
                    .clone()
                    .unwrap_or_default()
                    .confine(&self.confinement, component_name)?,
            )),
        }
    }
}

/// Elasticsearch bulk mode configuration.
#[configurable_component]
#[derive(Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct BulkConfig {
    /// Action to use when making requests to the [Elasticsearch Bulk API][es_bulk].
    ///
    /// Only `index`, `create` and `update` actions are supported.
    ///
    /// [es_bulk]: https://www.elastic.co/guide/en/elasticsearch/reference/current/docs-bulk.html
    #[serde(default = "default_bulk_action")]
    #[configurable(metadata(docs::examples = "create"))]
    #[configurable(metadata(docs::examples = "{{ action }}"))]
    pub action: UnconfinedTemplate,

    /// The name of the index to write events to.
    #[serde(default = "default_index")]
    #[configurable(metadata(docs::examples = "application-{{ application_id }}-%Y-%m-%d"))]
    #[configurable(metadata(docs::examples = "{{ index }}"))]
    pub index: Template,

    /// The default index to write events to if the template in `bulk.index` cannot be resolved
    #[configurable(metadata(docs::examples = "test-index"))]
    pub template_fallback_index: Option<String>,

    /// Version field value.
    #[configurable(metadata(docs::examples = "{{ obj_version }}-%Y-%m-%d"))]
    #[configurable(metadata(docs::examples = "123"))]
    pub version: Option<UnconfinedTemplate>,

    /// Version type.
    ///
    /// Possible values are `internal`, `external` or `external_gt` and `external_gte`.
    ///
    /// [es_index_versioning]: https://www.elastic.co/guide/en/elasticsearch/reference/current/docs-index_.html#index-versioning
    #[serde(default = "default_version_type")]
    #[configurable(metadata(docs::examples = "internal"))]
    #[configurable(metadata(docs::examples = "external"))]
    pub version_type: VersionType,
}

fn default_bulk_action() -> UnconfinedTemplate {
    UnconfinedTemplate::try_from("index").expect("unable to parse template")
}

fn default_index() -> Template {
    Template::try_from("vector-%Y.%m.%d").expect("unable to parse template")
}

const fn default_version_type() -> VersionType {
    VersionType::Internal
}

impl Default for BulkConfig {
    fn default() -> Self {
        Self {
            action: default_bulk_action(),
            index: default_index(),
            template_fallback_index: Option::default(),
            version: Option::default(),
            version_type: default_version_type(),
        }
    }
}

/// Elasticsearch data stream mode configuration.
///
/// Template confinement checks each component separately. If a component references event fields
/// but has no literal prefix, the complete `<type>-<dataset>-<namespace>` name must provide one.
/// For example, `type: logs`, `dataset: system`, and `namespace: "{{ service }}"` use `logs-system-`
/// as the fallback boundary, including for auto-routed destinations. Existing component prefixes
/// remain enforced. Configurations that do not need this fallback retain their existing routing
/// behavior; static component values are fallbacks for auto-routing, not destination restrictions.
/// Names without a usable confinement prefix require
/// `dangerously_allow_unconfined_template_resolution: true`.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct DataStreamConfig {
    /// The data stream type used to construct the data stream at index time.
    #[serde(rename = "type", default = "DataStreamConfig::default_type")]
    #[configurable(metadata(docs::examples = "metrics"))]
    #[configurable(metadata(docs::examples = "synthetics"))]
    #[configurable(metadata(docs::examples = "{{ type }}"))]
    pub dtype: Template,

    /// The data stream dataset used to construct the data stream at index time.
    #[serde(default = "DataStreamConfig::default_dataset")]
    #[configurable(metadata(docs::examples = "generic"))]
    #[configurable(metadata(docs::examples = "nginx"))]
    #[configurable(metadata(docs::examples = "{{ service }}"))]
    pub dataset: Template,

    /// The data stream namespace used to construct the data stream at index time.
    #[serde(default = "DataStreamConfig::default_namespace")]
    #[configurable(metadata(docs::examples = "{{ environment }}"))]
    pub namespace: Template,

    /// Automatically routes events by deriving the data stream name using specific event fields.
    ///
    /// The format of the data stream name is `<type>-<dataset>-<namespace>`, where each value comes
    /// from the `data_stream` configuration field of the same name.
    ///
    /// If enabled, the value of the `data_stream.type`, `data_stream.dataset`, and
    /// `data_stream.namespace` event fields are used if they are present. Otherwise, the values
    /// set in this configuration are used.
    #[serde(default = "DataStreamConfig::default_auto_routing")]
    pub auto_routing: bool,

    /// Automatically adds and syncs the `data_stream.*` event fields if they are missing from the event.
    ///
    /// This ensures that fields match the name of the data stream that is receiving events.
    #[serde(default = "DataStreamConfig::default_sync_fields")]
    pub sync_fields: bool,
}

impl Default for DataStreamConfig {
    fn default() -> Self {
        Self {
            dtype: Self::default_type(),
            dataset: Self::default_dataset(),
            namespace: Self::default_namespace(),
            auto_routing: Self::default_auto_routing(),
            sync_fields: Self::default_sync_fields(),
        }
    }
}

impl DataStreamConfig {
    fn default_type() -> Template {
        Template::try_from("logs").expect("couldn't build default type template")
    }

    fn default_dataset() -> Template {
        Template::try_from("generic").expect("couldn't build default dataset template")
    }

    fn default_namespace() -> Template {
        Template::try_from("default").expect("couldn't build default namespace template")
    }

    const fn default_auto_routing() -> bool {
        true
    }

    const fn default_sync_fields() -> bool {
        true
    }

    /// Confine the data stream components, producing a render-capable [`DataStreamMode`].
    ///
    /// Only components without a derivable prefix rely on the assembled name for confinement.
    /// Other components retain their individual confinement checks.
    ///
    /// # Errors
    /// Returns an error if a component fails confinement validation, or a required fallback
    /// boundary cannot be derived from the assembled name.
    pub fn confine(
        self,
        confinement: &ConfinementConfig,
        component_name: &'static str,
    ) -> crate::Result<DataStreamMode> {
        let needs_fallback = |template: &Template| {
            template.get_fields().is_some() && template.literal_prefix().is_empty()
        };
        let templates = [&self.dtype, &self.dataset, &self.namespace];
        let name = if !confinement.dangerously_allow_unconfined_template_resolution
            && templates.into_iter().any(needs_fallback)
        {
            let name = templates
                .into_iter()
                .filter(|template| !template.is_empty())
                .map(Template::get_ref)
                .collect::<Vec<_>>()
                .join("-");
            Some(Template::try_from(name)?.confine(confinement, component_name, "data_stream")?)
        } else {
            None
        };
        let confine_component = |template: Template, field| -> crate::Result<DataStreamTemplate> {
            if name.is_some() && needs_fallback(&template) {
                // The assembled name has already passed confinement validation. `index` must
                // check that boundary after resolving all component values and routing overrides.
                Ok(DataStreamTemplate::Combined(UnconfinedTemplate::try_from(
                    String::from(template),
                )?))
            } else {
                template
                    .confine(confinement, component_name, field)
                    .map(DataStreamTemplate::Individual)
            }
        };

        Ok(DataStreamMode {
            dtype: confine_component(self.dtype, "data_stream.type")?,
            dataset: confine_component(self.dataset, "data_stream.dataset")?,
            namespace: confine_component(self.namespace, "data_stream.namespace")?,
            name,
            auto_routing: self.auto_routing,
            sync_fields: self.sync_fields,
            enforce_confinement: !confinement.dangerously_allow_unconfined_template_resolution,
        })
    }
}

/// Runtime counterpart of [`DataStreamConfig`], holding the component confinement checks.
///
/// Obtained via [`DataStreamConfig::confine`]. When a component needs the combined-name fallback,
/// [`Self::index`] also checks the assembled name after resolving auto-routing overrides. When
/// `dangerously_allow_unconfined_template_resolution` is enabled, both template confinement and
/// auto-routed identifier validation are bypassed.
#[derive(Clone, Debug)]
pub struct DataStreamMode {
    dtype: DataStreamTemplate,
    dataset: DataStreamTemplate,
    namespace: DataStreamTemplate,
    name: Option<ConfinedTemplate>,
    auto_routing: bool,
    sync_fields: bool,
    enforce_confinement: bool,
}

/// A component confined individually, or by the combined-name fallback in [`DataStreamMode`].
#[derive(Clone, Debug)]
enum DataStreamTemplate {
    Individual(ConfinedTemplate),
    Combined(UnconfinedTemplate),
}

impl DataStreamTemplate {
    fn render_string<'a>(
        &self,
        event: impl Into<EventRef<'a>>,
    ) -> Result<String, crate::template::TemplateRenderingError> {
        match self {
            Self::Individual(template) => template.render_string(event),
            Self::Combined(template) => template.render_string(event),
        }
    }

    fn check_confinement(
        &self,
        value: &str,
    ) -> Result<(), crate::template::TemplateRenderingError> {
        match self {
            Self::Individual(template) => template.check_confinement(value),
            Self::Combined(_) => Ok(()),
        }
    }
}

impl DataStreamMode {
    /// If there is a `timestamp` field, rename it to the expected `@timestamp` for Elastic Common Schema.
    pub fn remap_timestamp(&self, log: &mut LogEvent) {
        if let Some(timestamp_key) = log.timestamp_path().cloned() {
            if timestamp_key.to_string() == DATA_STREAM_TIMESTAMP_KEY {
                return;
            }

            log.rename_key(&timestamp_key, event_path!(DATA_STREAM_TIMESTAMP_KEY));
        }
    }

    pub fn dtype<'a>(&self, event: impl Into<EventRef<'a>>) -> Option<String> {
        self.dtype
            .render_string(event)
            .map_err(|error| {
                emit(TemplateRenderingError {
                    error,
                    field: Some("data_stream.type"),
                    drop_event: true,
                });
            })
            .ok()
    }

    pub fn dataset<'a>(&self, event: impl Into<EventRef<'a>>) -> Option<String> {
        self.dataset
            .render_string(event)
            .map_err(|error| {
                emit(TemplateRenderingError {
                    error,
                    field: Some("data_stream.dataset"),
                    drop_event: true,
                });
            })
            .ok()
    }

    pub fn namespace<'a>(&self, event: impl Into<EventRef<'a>>) -> Option<String> {
        self.namespace
            .render_string(event)
            .map_err(|error| {
                emit(TemplateRenderingError {
                    error,
                    field: Some("data_stream.namespace"),
                    drop_event: true,
                });
            })
            .ok()
    }

    /// Fills missing data stream fields from the configured templates.
    ///
    /// # Panics
    /// Panics if an existing `data_stream` field is not an object and field sync is enabled.
    pub fn sync_fields(&self, log: &mut LogEvent) {
        if !self.sync_fields {
            return;
        }

        let dtype = self.dtype(&*log);
        let dataset = self.dataset(&*log);
        let namespace = self.namespace(&*log);

        if log.as_map().is_none() {
            *log.value_mut() = Value::Object(ObjectMap::new());
        }
        let existing = log
            .as_map_mut()
            .expect("must be a map")
            .entry("data_stream".into())
            .or_insert_with(|| Value::Object(ObjectMap::new()))
            .as_object_mut_unwrap();

        if let Some(dtype) = dtype {
            existing
                .entry("type".into())
                .or_insert_with(|| dtype.into());
        }
        if let Some(dataset) = dataset {
            existing
                .entry("dataset".into())
                .or_insert_with(|| dataset.into());
        }
        if let Some(namespace) = namespace {
            existing
                .entry("namespace".into())
                .or_insert_with(|| namespace.into());
        }
    }

    #[must_use]
    pub fn index(&self, log: &LogEvent) -> Option<String> {
        let (dtype, dataset, namespace) = if self.auto_routing {
            let data_stream = log
                .get(event_path!("data_stream"))
                .and_then(|ds| ds.as_object());
            let dtype = self.auto_routed_value(
                data_stream,
                "type",
                &self.dtype,
                "data_stream.type",
                || self.dtype(log),
            )?;
            let dataset = self.auto_routed_value(
                data_stream,
                "dataset",
                &self.dataset,
                "data_stream.dataset",
                || self.dataset(log),
            )?;
            let namespace = self.auto_routed_value(
                data_stream,
                "namespace",
                &self.namespace,
                "data_stream.namespace",
                || self.namespace(log),
            )?;
            (dtype, dataset, namespace)
        } else {
            (self.dtype(log)?, self.dataset(log)?, self.namespace(log)?)
        };

        let name = [dtype, dataset, namespace]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");

        if let Some(template) = &self.name {
            template
                .check_confinement(&name)
                .map_err(|error| {
                    emit(TemplateRenderingError {
                        error,
                        field: Some("data_stream"),
                        drop_event: true,
                    });
                })
                .ok()?;
        }
        Some(name)
    }

    /// Prefer the event's `data_stream.<key>` field, checking its component confinement and
    /// identifier validity when confinement is enabled. Fall back to normal template rendering
    /// when it is missing. When a component relies on combined-name confinement,
    /// [`DataStreamMode::index`] enforces that additional boundary.
    fn auto_routed_value<F>(
        &self,
        data_stream: Option<&vector_lib::event::ObjectMap>,
        key: &str,
        template: &DataStreamTemplate,
        field: &'static str,
        fallback: F,
    ) -> Option<String>
    where
        F: FnOnce() -> Option<String>,
    {
        match data_stream.and_then(|ds| ds.get(key)) {
            Some(value) => {
                let s = value.to_string_lossy().into_owned();
                if self.enforce_confinement {
                    template
                        .check_confinement(&s)
                        .map_err(|error| {
                            emit(TemplateRenderingError {
                                error,
                                field: Some(field),
                                drop_event: true,
                            });
                        })
                        .ok()?;
                    if !is_valid_data_stream_component(&s, field) {
                        emit(TemplateRenderingError {
                            error: crate::template::TemplateRenderingError::Confined {
                                rendered_preview: crate::template::confined_preview(&s),
                                rendered_len: s.len(),
                                message: format!(
                                    "auto-routed {field} value is not a valid data-stream identifier"
                                ),
                            },
                            field: Some(field),
                            drop_event: true,
                        });
                        return None;
                    }
                }
                Some(s)
            }
            None => fallback(),
        }
    }
}

/// Baseline sanity check for auto-routed `data_stream.*` values pulled off
/// events. Rejects anything Elasticsearch itself would reject at ingest, so
/// that attacker-controlled values can't slip past Vector's drop guard and
/// blow up later in the request pipeline.
///
/// Rules (from the Elasticsearch data-stream / index naming spec):
///
/// - No control characters, NUL bytes, or the characters
///   `\ / * ? " < > | , # : <space>` (forbidden in any index or
///   data-stream name).
/// - No exact `.` or `.._` path segments (traversal).
/// - Cannot start with `- _ + .` (reserved leading characters).
/// - Combined `type-dataset-namespace` is capped at 100 bytes by
///   Elasticsearch, so each part must be well under that. We use 100
///   here as a per-part cap — cheap and conservative.
/// - `dataset` and `namespace` additionally forbid `-` because `-` is
///   the separator between the three parts of a data-stream name.
///
/// Empty is legitimate — `DataStreamConfig::index` filters empty parts
/// out of the joined name, so an event field explicitly overriding one
/// part to `""` just skips it.
fn is_valid_data_stream_component(s: &str, field: &str) -> bool {
    // Forbidden anywhere in the string.
    const FORBIDDEN: &[char] = &[
        '\0', '/', '\\', '*', '?', '"', '<', '>', '|', ',', '#', ':', ' ',
    ];
    if s.is_empty() {
        return true;
    }
    if s.len() > 100 {
        return false;
    }
    if s.contains(FORBIDDEN) {
        return false;
    }
    // Reserved leading characters.
    if let Some(first) = s.chars().next()
        && matches!(first, '-' | '_' | '+' | '.')
    {
        return false;
    }
    // Path-traversal segments — belt-and-braces even though `/` and `\`
    // are already forbidden.
    if s == "." || s == ".." {
        return false;
    }
    // Control characters have no place in a routing identifier.
    if s.chars().any(char::is_control) {
        return false;
    }
    // `-` is the separator inside the composed data-stream name
    // (`{type}-{dataset}-{namespace}`), so `dataset` and `namespace`
    // must not contain it. `type` values (`logs`, `metrics`, …) also
    // conventionally don't contain `-`, but we accept it there for
    // forward compatibility with custom types.
    if (field == "data_stream.dataset" || field == "data_stream.namespace") && s.contains('-') {
        return false;
    }
    true
}

#[async_trait::async_trait]
#[typetag::serde(name = "elasticsearch")]
impl SinkConfig for ElasticsearchConfig {
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.confinement)
    }

    fn input(&self) -> Input {
        let requirements = Requirement::empty().optional_meaning("timestamp", Kind::timestamp());

        Input::new(DataType::Metric | DataType::Log).with_schema_requirement(requirements)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedElasticsearch {
    request_limits: TowerRequestSettings,
    health_config: HealthConfig,
    batch_settings: BatcherSettings,
}

#[async_trait::async_trait]
impl ValidatedSink for ElasticsearchConfig {
    type Validated = ValidatedElasticsearch;

    fn validate(&self) -> crate::Result<ValidatedElasticsearch> {
        self.validate_with_distribution(Distribution::Elasticsearch)
    }

    async fn build(
        &self,
        validated: &ValidatedElasticsearch,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        self.build_with_distribution(validated, cx, Distribution::Elasticsearch)
            .await
    }
}

impl ElasticsearchConfig {
    pub(crate) fn validate_with_distribution(
        &self,
        distribution: Distribution,
    ) -> crate::Result<ValidatedElasticsearch> {
        // Mirror the pure endpoint-required/exclusive checks from
        // `ElasticsearchCommon::parse_many` so configs that deterministically
        // fail at build time are rejected here instead.
        match (&self.endpoint, self.endpoints.is_empty()) {
            (Some(_), false) => return Err(ParseError::EndpointsExclusive.into()),
            (None, true) => return Err(ParseError::EndpointRequired.into()),
            _ => {}
        }

        // `HttpEndpoint` validates the scheme (http/https, defaulting a
        // missing scheme to https) and rejects host-less endpoints at load
        // time, so the manual checks are no longer needed here.

        // Mirror the pure Serverless checks from `ElasticsearchCommon::parse_config`
        // (auth strategy, region, and API-version) so configs that deterministically
        // fail at build time are rejected here instead.
        if self.opensearch_service_type == OpenSearchServiceType::Serverless {
            match &self.auth {
                #[cfg(feature = "aws-core")]
                Some(ElasticsearchAuthConfig::Aws(_)) => (),
                _ => return Err(ParseError::OpenSearchServerlessRequiresAwsAuth.into()),
            }
        }
        if self.opensearch_service_type == OpenSearchServiceType::Serverless
            && self.api_version != ElasticsearchApiVersion::Auto
        {
            return Err(ParseError::ServerlessElasticsearchApiVersionMustBeAuto.into());
        }

        // Mirror the pure region check from `ElasticsearchCommon::extract_auth` so
        // AWS auth configs without a region are rejected during validation instead
        // of failing at build time.
        #[cfg(feature = "aws-core")]
        if matches!(self.auth, Some(ElasticsearchAuthConfig::Aws(_)))
            && self
                .aws
                .as_ref()
                .and_then(crate::aws::region::RegionOrEndpoint::region)
                .is_none()
        {
            return Err(ParseError::RegionRequired.into());
        }

        // Run the pure routing-template confinement check for the active mode
        // so unconfined `bulk.index` / `data_stream.*` templates are rejected
        // here. The confined mode itself is reconstructed during build (inside
        // `ElasticsearchCommon::parse_many`).
        self.common_mode(distribution.component_name())?;

        // Mirror the pure batch-settings and versioning checks from
        // `ElasticsearchCommon::parse_config` so configs that deterministically
        // fail at build time are rejected here instead.
        let batch_settings = self.batch.into_batcher_settings()?;

        if self.bulk.version.is_some() && self.bulk.version_type == VersionType::Internal {
            return Err(ParseError::ExternalVersionIgnoredWithInternalVersioning.into());
        }
        if self.bulk.version.is_some()
            && (self.bulk.version_type == VersionType::External
                || self.bulk.version_type == VersionType::ExternalGte)
            && self.id_key.is_none()
        {
            return Err(ParseError::ExternalVersioningWithoutDocumentID.into());
        }
        if self.bulk.version.is_none()
            && (self.bulk.version_type == VersionType::External
                || self.bulk.version_type == VersionType::ExternalGte)
        {
            return Err(ParseError::ExternalVersioningWithoutVersion.into());
        }

        let request_limits = self.request.tower.into_settings();
        let health_config = self.endpoint_health.clone().unwrap_or_else(|| {
            let mut health_config = HealthConfig::default();
            // With a single endpoint there is nothing to fail over to, so waiting longer than the
            // regular retries do would only delay recovery.
            if self.endpoint.is_some() || self.endpoints.len() == 1 {
                health_config.retry_max_duration_secs = health_config
                    .retry_max_duration_secs
                    .min(request_limits.retry_max_duration);
            }
            health_config
        });

        Ok(ValidatedElasticsearch {
            request_limits,
            health_config,
            batch_settings,
        })
    }

    pub(crate) async fn build_with_distribution(
        &self,
        validated: &ValidatedElasticsearch,
        cx: SinkContext,
        distribution: Distribution,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        // Confinement of the active mode's routing templates happens in
        // [`ElasticsearchConfig::common_mode`], which each `ElasticsearchCommon` calls while
        // parsing (which performs I/O: AWS credential resolution and API-version autodetection).
        // The pure request/health settings were resolved during `validate`.
        // One client serves the API-version probe, the healthchecks and the bulk requests.
        let client = ElasticsearchCommon::build_client(self, cx.proxy())?;
        let commons =
            ElasticsearchCommon::parse_many(self, distribution, cx.proxy(), &client).await?;
        let common = commons[0].clone();

        let health_config = validated.health_config.clone();

        let services = commons
            .iter()
            .map(|common| {
                let endpoint = common.base_url.clone();

                let http_request_builder = HttpRequestBuilder::new(common, self);
                let service = ElasticsearchService::new(client.clone(), http_request_builder);

                (endpoint, service)
            })
            .collect::<Vec<_>>();

        let service = validated.request_limits.clone().distributed_service(
            &ElasticsearchRetryLogic {
                retry_partial: self.request_retry_partial,
            },
            services,
            &health_config,
            &ElasticsearchHealthLogic,
            1,
        );

        let sink = ElasticsearchSink::new(&common, self, service, validated.batch_settings);

        let stream = VectorSink::from_event_streamsink(sink);

        let healthcheck = futures::future::select_ok(
            commons
                .into_iter()
                .map(move |common| common.healthcheck(client.clone()).boxed()),
        )
        .map_ok(|((), _)| ())
        .boxed();
        Ok((stream, healthcheck))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::{ConfinementConfig, Template};

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<ElasticsearchConfig>();
    }

    #[test]
    fn single_endpoint_caps_health_backoff_at_request_backoff() {
        use std::time::Duration;

        use crate::config::ValidatedSink;

        let max_backoff = |config: &str| {
            serde_yaml::from_str::<ElasticsearchConfig>(config)
                .unwrap()
                .validate()
                .unwrap()
                .health_config
                .retry_max_duration_secs
        };

        assert_eq!(
            max_backoff(r#"endpoints: ["http://a:9200"]"#),
            Duration::from_secs(30)
        );
        assert_eq!(
            max_backoff(r#"{endpoints: ["http://a:9200"], request: {retry_max_duration_secs: 5}}"#),
            Duration::from_secs(5)
        );
        // The cap only ever shortens the default.
        assert_eq!(
            max_backoff(
                r#"{endpoints: ["http://a:9200"], request: {retry_max_duration_secs: 7200}}"#
            ),
            Duration::from_hours(1)
        );
        // Explicit settings win, and several endpoints keep the long default.
        assert_eq!(
            max_backoff(
                r#"{endpoints: ["http://a:9200"], distribution: {retry_max_duration_secs: 60}}"#
            ),
            Duration::from_secs(60)
        );
        assert_eq!(
            max_backoff(r#"endpoints: ["http://a:9200", "http://b:9200"]"#),
            Duration::from_hours(1)
        );
    }

    #[test]
    fn validate_rejects_missing_endpoints() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str("{}").unwrap();
        let err = config
            .validate()
            .expect_err("an endpoint or endpoints list is required");
        assert!(
            err.to_string()
                .contains("Endpoints option must be specified"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_endpoint_and_endpoints() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoint: "http://localhost:9200"
            endpoints: ["http://localhost:9200"]
            "#,
        )
        .unwrap();
        let err = config
            .validate()
            .expect_err("endpoint and endpoints are mutually exclusive");
        assert!(
            err.to_string().contains("mutually exclusive"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_accepts_endpoints() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            "#,
        )
        .unwrap();
        config.validate().expect("endpoints should validate");
    }

    #[test]
    fn validate_rejects_endpoint_without_host() {
        // `HttpEndpoint` rejects host-less endpoints at deserialization time.
        let err = serde_yaml::from_str::<ElasticsearchConfig>(
            r#"
            endpoints: ["/path"]
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("is not a valid URI"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_non_http_endpoint() {
        // `HttpEndpoint` rejects non-http(s) schemes at deserialization time.
        let err = serde_yaml::from_str::<ElasticsearchConfig>(
            r#"
            endpoints: ["ftp://elasticsearch.example.com"]
            "#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("must be an absolute http(s) URL"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_invalid_batch_settings() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            batch:
              max_events: 0
            "#,
        )
        .unwrap();
        config
            .validate()
            .expect_err("invalid batch settings should fail validation");
    }

    #[test]
    fn validate_rejects_external_versioning_without_version() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            bulk:
              version_type: external
            "#,
        )
        .unwrap();
        let err = config
            .validate()
            .expect_err("external versioning without a version should fail validation");
        assert!(
            err.to_string().contains("version"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_external_versioning_without_id_key() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            bulk:
              version: "{{ obj_version }}"
              version_type: external
            "#,
        )
        .unwrap();
        let err = config
            .validate()
            .expect_err("external versioning without an id_key should fail validation");
        assert!(
            err.to_string().contains("document ID"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_serverless_without_aws_auth() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: serverless
            api_version: auto
            "#,
        )
        .unwrap();
        let err = config.validate().expect_err("serverless requires AWS auth");
        assert!(
            err.to_string().contains("auth.strategy"),
            "unexpected error: {err}"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_rejects_serverless_with_non_auto_api_version() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: serverless
            auth:
              strategy: aws
            api_version: v8
            "#,
        )
        .unwrap();
        let err = config
            .validate()
            .expect_err("serverless requires api_version auto");
        assert!(
            err.to_string().contains("api_version"),
            "unexpected error: {err}"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_rejects_aws_auth_without_region() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            auth:
              strategy: aws
            "#,
        )
        .unwrap();
        let err = config.validate().expect_err("AWS auth requires aws.region");
        assert!(
            err.to_string().contains("aws.region"),
            "unexpected error: {err}"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_accepts_serverless_with_aws_auth_and_auto_api_version() {
        use crate::config::ValidatedSink;
        let config: ElasticsearchConfig = serde_yaml::from_str(
            r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: serverless
            auth:
              strategy: aws
            aws:
              region: us-east-1
            api_version: auto
            "#,
        )
        .unwrap();
        config
            .validate()
            .expect("valid serverless config should validate");
    }

    #[test]
    fn is_valid_data_stream_component_accepts_normal_identifiers() {
        // `-` allowed for `type` (custom types), forbidden for
        // dataset/namespace where it collides with the separator.
        assert!(is_valid_data_stream_component("logs", "data_stream.type"));
        assert!(is_valid_data_stream_component(
            "metrics-prod",
            "data_stream.type"
        ));
        assert!(is_valid_data_stream_component(
            "app.errors",
            "data_stream.dataset"
        ));
        assert!(is_valid_data_stream_component(
            "tenant_42",
            "data_stream.namespace"
        ));
        // Empty is accepted — filtered out of the joined name downstream.
        assert!(is_valid_data_stream_component("", "data_stream.dataset"));
    }

    #[test]
    fn is_valid_data_stream_component_rejects_traversal_and_injection() {
        // Path traversal / separators.
        assert!(!is_valid_data_stream_component("..", "data_stream.dataset"));
        assert!(!is_valid_data_stream_component(".", "data_stream.dataset"));
        assert!(!is_valid_data_stream_component(
            "../evil",
            "data_stream.dataset"
        ));
        assert!(!is_valid_data_stream_component(
            "logs/tenant",
            "data_stream.type"
        ));
        assert!(!is_valid_data_stream_component(
            "logs\\tenant",
            "data_stream.type"
        ));
        // Elasticsearch-forbidden characters.
        for bad in [
            "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a,b", "a#b", "a:b", "a b",
        ] {
            assert!(
                !is_valid_data_stream_component(bad, "data_stream.type"),
                "should reject {bad:?}"
            );
        }
        // Reserved leading characters.
        for bad in ["-logs", "_logs", "+logs", ".logs"] {
            assert!(
                !is_valid_data_stream_component(bad, "data_stream.type"),
                "should reject {bad:?}"
            );
        }
        // Length cap (Elasticsearch caps the joined name at 100 bytes; we
        // apply per-part to stay safely under).
        assert!(!is_valid_data_stream_component(
            &"x".repeat(101),
            "data_stream.type"
        ));
        // NUL + control chars.
        assert!(!is_valid_data_stream_component(
            "logs\0",
            "data_stream.type"
        ));
        assert!(!is_valid_data_stream_component(
            "logs\n",
            "data_stream.type"
        ));
    }

    #[test]
    fn is_valid_data_stream_component_rejects_hyphen_in_dataset_and_namespace() {
        // `-` separates the three parts of a data-stream name, so it
        // must not appear inside dataset or namespace.
        assert!(!is_valid_data_stream_component(
            "app-errors",
            "data_stream.dataset"
        ));
        assert!(!is_valid_data_stream_component(
            "prod-us",
            "data_stream.namespace"
        ));
        // Same string is accepted for `type` (custom types may contain `-`).
        assert!(is_valid_data_stream_component(
            "app-errors",
            "data_stream.type"
        ));
    }

    #[test]
    fn confinement_rejects_unconfined_index() {
        let template = Template::try_from("{{ index }}").unwrap();
        let config = ConfinementConfig::default();
        let result = template.confine(&config, "elasticsearch", "bulk.index");
        assert!(result.is_err());
    }

    #[test]
    fn confinement_opt_out_allows_unconfined_index() {
        let template = Template::try_from("{{ index }}").unwrap();
        let config = ConfinementConfig {
            dangerously_allow_unconfined_template_resolution: true,
        };
        let result = template.confine(&config, "elasticsearch", "bulk.index");
        assert!(result.is_ok());
    }

    #[test]
    fn confinement_allows_prefixed_index() {
        let template = Template::try_from("events-{{ env }}").unwrap();
        let config = ConfinementConfig::default();
        let result = template.confine(&config, "elasticsearch", "bulk.index");
        assert!(result.is_ok());
    }

    #[test]
    fn data_stream_confinement_allows_dynamic_components() {
        for (dtype, dataset, namespace, expected) in [
            ("logs", "system", "{{ service }}", "logs-system-checkout"),
            (
                "logs",
                "{{ service }}",
                "{{ environment }}",
                "logs-checkout-prod",
            ),
            ("", "system", "{{ service }}", "system-checkout"),
            ("logs", "", "{{ service }}", "logs-checkout"),
        ] {
            for auto_routing in [false, true] {
                let config = DataStreamConfig {
                    dtype: Template::try_from(dtype).unwrap(),
                    dataset: Template::try_from(dataset).unwrap(),
                    namespace: Template::try_from(namespace).unwrap(),
                    auto_routing,
                    ..Default::default()
                };
                let mode = config
                    .confine(&ConfinementConfig::default(), "elasticsearch")
                    .unwrap();
                let mut log = LogEvent::from("test");
                log.insert(event_path!("service"), "checkout");
                log.insert(event_path!("environment"), "prod");
                assert_eq!(mode.index(&log).as_deref(), Some(expected));
            }
        }
    }

    #[test]
    fn data_stream_confinement_checks_auto_routed_name() {
        let config = DataStreamConfig {
            dataset: Template::try_from("system").unwrap(),
            namespace: Template::try_from("{{ service }}").unwrap(),
            ..Default::default()
        };
        let mode = config
            .confine(&ConfinementConfig::default(), "elasticsearch")
            .unwrap();

        // A routing override does not need the fallback template's event field.
        let mut log = LogEvent::from("test");
        log.insert(event_path!("data_stream", "namespace"), "production");
        assert_eq!(mode.index(&log).as_deref(), Some("logs-system-production"));

        for (field, value) in [
            ("type", "metrics"),
            ("dataset", "payments"),
            ("dataset", ""),
            ("namespace", ""),
            ("namespace", "../../other"),
        ] {
            let mut log = log.clone();
            log.insert(event_path!("data_stream", field), value);
            assert_eq!(mode.index(&log), None, "{field}={value:?}");
        }
    }

    #[test]
    fn data_stream_confinement_preserves_existing_routing() {
        let config = DataStreamConfig {
            dataset: Template::try_from("system").unwrap(),
            namespace: Template::try_from("prod_{{ service }}").unwrap(),
            ..Default::default()
        };
        let mode = config
            .confine(&ConfinementConfig::default(), "elasticsearch")
            .unwrap();
        let mut log = LogEvent::from("test");
        log.insert(event_path!("service"), "checkout");
        assert_eq!(
            mode.index(&log).as_deref(),
            Some("logs-system-prod_checkout")
        );

        for (field, value, expected) in [
            ("type", "metrics", Some("metrics-system-prod_checkout")),
            ("dataset", "billing", Some("logs-billing-prod_checkout")),
            ("namespace", "prod_other", Some("logs-system-prod_other")),
            ("namespace", "sandbox", None),
        ] {
            let mut log = log.clone();
            log.insert(event_path!("data_stream", field), value);
            assert_eq!(mode.index(&log).as_deref(), expected, "{field}={value:?}");
        }
    }

    #[test]
    fn data_stream_confinement_preserves_static_and_strftime_routing() {
        for (dtype, namespace) in [
            ("logs", "prod"),
            ("logs", "prod_%Y"),
            // There is no usable combined prefix, but both components were already supported.
            ("%Y", "prod_{{ service }}"),
        ] {
            let config = DataStreamConfig {
                dtype: Template::try_from(dtype).unwrap(),
                dataset: Template::try_from("system").unwrap(),
                namespace: Template::try_from(namespace).unwrap(),
                ..Default::default()
            };
            let mode = config
                .confine(&ConfinementConfig::default(), "elasticsearch")
                .unwrap();
            let mut log = LogEvent::from("test");
            log.insert(event_path!("data_stream", "type"), "metrics");
            log.insert(event_path!("data_stream", "dataset"), "billing");
            log.insert(event_path!("data_stream", "namespace"), "prod_other");
            assert_eq!(
                mode.index(&log).as_deref(),
                Some("metrics-billing-prod_other")
            );
        }
    }

    #[test]
    fn data_stream_confinement_preserves_component_prefixes() {
        // The namespace restriction must survive both the original component checks and the
        // new combined-name fallback for a prefixless dataset.
        for (dataset, rendered_dataset) in [
            ("svc_{{ service }}", "svc_checkout"),
            ("{{ service }}", "checkout"),
        ] {
            let config = DataStreamConfig {
                dataset: Template::try_from(dataset).unwrap(),
                namespace: Template::try_from("tenanta_{{ environment }}").unwrap(),
                ..Default::default()
            };
            let mode = config
                .confine(&ConfinementConfig::default(), "elasticsearch")
                .unwrap();
            let mut log = LogEvent::from("test");
            log.insert(event_path!("service"), "checkout");
            log.insert(event_path!("environment"), "prod");
            assert_eq!(
                mode.index(&log),
                Some(format!("logs-{rendered_dataset}-tenanta_prod"))
            );

            log.insert(event_path!("data_stream", "namespace"), "tenantb_prod");
            assert_eq!(mode.index(&log), None);
            log.insert(event_path!("data_stream", "namespace"), "tenanta_other");
            assert_eq!(
                mode.index(&log),
                Some(format!("logs-{rendered_dataset}-tenanta_other"))
            );

            log.insert(event_path!("data_stream", "dataset"), "other");
            let expected =
                (dataset == "{{ service }}").then(|| "logs-other-tenanta_other".to_owned());
            assert_eq!(mode.index(&log), expected);
        }
    }

    #[test]
    fn data_stream_confinement_preserves_component_render_checks() {
        for dataset in ["svc_{{ service }}", "{{ service }}"] {
            let config = DataStreamConfig {
                dataset: Template::try_from(dataset).unwrap(),
                namespace: Template::try_from("tenanta_{{ environment }}").unwrap(),
                auto_routing: false,
                ..Default::default()
            };
            let mode = config
                .confine(&ConfinementConfig::default(), "elasticsearch")
                .unwrap();
            let mut log = LogEvent::from("test");
            log.insert(event_path!("service"), "checkout");
            for environment in ["../..", "bad\0name", &"x".repeat(1024)] {
                log.insert(event_path!("environment"), environment);
                assert_eq!(mode.index(&log), None);
            }
        }
    }

    #[test]
    fn data_stream_confinement_fallback_preserves_other_build_errors() {
        for namespace in ["prod", "{{ environment }}"] {
            let config = DataStreamConfig {
                dataset: Template::try_from("/{{ service }}").unwrap(),
                namespace: Template::try_from(namespace).unwrap(),
                ..Default::default()
            };
            let error = config
                .confine(&ConfinementConfig::default(), "elasticsearch")
                .unwrap_err();
            assert!(error.to_string().contains("namespace root"), "{error}");
        }
    }

    #[test]
    fn data_stream_confinement_rejects_names_without_prefix() {
        let config = DataStreamConfig {
            dtype: Template::try_from("{{ type }}").unwrap(),
            ..Default::default()
        };
        assert!(
            config
                .confine(&ConfinementConfig::default(), "elasticsearch")
                .is_err()
        );
    }

    #[test]
    fn data_stream_confinement_opt_out() {
        for (dtype, dataset, namespace) in [
            ("logs", "system", "{{ service }}"),
            ("{{ type }}", "system", "{{ service }}"),
            ("logs", "{{ service }}", "tenanta_{{ environment }}"),
            ("logs", "svc_{{ service }}", "tenanta_{{ environment }}"),
        ] {
            let config = DataStreamConfig {
                dtype: Template::try_from(dtype).unwrap(),
                dataset: Template::try_from(dataset).unwrap(),
                namespace: Template::try_from(namespace).unwrap(),
                ..Default::default()
            };
            let mode = config
                .confine(&ConfinementConfig::unconfined(), "elasticsearch")
                .unwrap();
            let mut log = LogEvent::from("test");
            log.insert(event_path!("data_stream", "type"), "metrics");
            log.insert(event_path!("data_stream", "dataset"), "payments");
            log.insert(event_path!("data_stream", "namespace"), "prod");
            assert_eq!(mode.index(&log).as_deref(), Some("metrics-payments-prod"));
        }
    }

    #[test]
    fn data_stream_auto_routed_validation_enforced_by_default() {
        let config = DataStreamConfig {
            dtype: Template::try_from("logs").unwrap(),
            dataset: Template::try_from("fallback").unwrap(),
            namespace: Template::try_from("default").unwrap(),
            ..Default::default()
        };
        let mode = config
            .confine(&ConfinementConfig::default(), "elasticsearch")
            .unwrap();

        let mut valid_log = LogEvent::from("test");
        valid_log.insert(event_path!("data_stream", "dataset"), "example");
        valid_log.insert(event_path!("data_stream", "namespace"), "default");
        assert_eq!(
            mode.index(&valid_log).as_deref(),
            Some("logs-example-default")
        );

        for (field, value) in [
            ("dataset", "example-test"),
            ("namespace", "prod-us"),
            ("dataset", "_internal"),
            ("type", "../evil"),
        ] {
            let mut log = LogEvent::from("test");
            log.insert(event_path!("data_stream", field), value);
            assert_eq!(
                mode.index(&log),
                None,
                "expected strict auto-routed validation to reject {field}={value:?}"
            );
        }
    }

    #[test]
    fn data_stream_auto_routed_validation_bypassed_when_unconfined() {
        let config = DataStreamConfig {
            dtype: Template::try_from("logs").unwrap(),
            dataset: Template::try_from("fallback").unwrap(),
            namespace: Template::try_from("default").unwrap(),
            ..Default::default()
        };
        let mode = config
            .confine(&ConfinementConfig::unconfined(), "elasticsearch")
            .unwrap();

        // Hyphenated auto-routed dataset (issue #27405 repro).
        let mut log = LogEvent::from("test");
        log.insert(event_path!("data_stream", "type"), "logs");
        log.insert(event_path!("data_stream", "dataset"), "example-test");
        log.insert(event_path!("data_stream", "namespace"), "default");
        assert_eq!(
            mode.index(&log).as_deref(),
            Some("logs-example-test-default")
        );

        // Hyphenated auto-routed namespace.
        let mut log = LogEvent::from("test");
        log.insert(event_path!("data_stream", "namespace"), "prod-us");
        assert_eq!(mode.index(&log).as_deref(), Some("logs-fallback-prod-us"));

        // Both hyphenated dataset and namespace.
        let mut log = LogEvent::from("test");
        log.insert(event_path!("data_stream", "dataset"), "example-test");
        log.insert(event_path!("data_stream", "namespace"), "prod-us");
        assert_eq!(
            mode.index(&log).as_deref(),
            Some("logs-example-test-prod-us")
        );

        // Other values rejected by `is_valid_data_stream_component` (e.g. leading `_`) are also
        // allowed under the full opt-out.
        let mut log = LogEvent::from("test");
        log.insert(event_path!("data_stream", "dataset"), "_internal");
        assert_eq!(mode.index(&log).as_deref(), Some("logs-_internal-default"));
    }

    #[test]
    fn data_stream_config_flag_controls_auto_routed_validation() {
        for (unconfined, expected) in [(false, None), (true, Some("logs-example-test-prod-us"))] {
            let config: ElasticsearchConfig = serde_yaml::from_str(&format!(
                r#"
                endpoints: ["http://127.0.0.1:9200"]
                mode: data_stream
                dangerously_allow_unconfined_template_resolution: {unconfined}
                data_stream:
                  type: "logs"
                  dataset: "fallback"
                  namespace: "default"
                "#
            ))
            .unwrap();
            let ElasticsearchCommonMode::DataStream(mode) =
                config.common_mode("elasticsearch").unwrap()
            else {
                panic!("expected DataStream mode");
            };
            let mut log = LogEvent::from("test");
            log.insert(event_path!("data_stream", "type"), "logs");
            log.insert(event_path!("data_stream", "dataset"), "example-test");
            log.insert(event_path!("data_stream", "namespace"), "prod-us");
            assert_eq!(
                mode.index(&log).as_deref(),
                expected,
                "unconfined={unconfined}"
            );
        }
    }

    #[test]
    fn data_stream_confinement_rejects_invalid_rendered_name() {
        let config = DataStreamConfig {
            namespace: Template::try_from("{{ service }}").unwrap(),
            auto_routing: false,
            ..Default::default()
        };
        let mode = config
            .confine(&ConfinementConfig::default(), "elasticsearch")
            .unwrap();
        let mut log = LogEvent::from("test");
        for value in [
            "../../other".to_owned(),
            "bad\0name".to_owned(),
            "x".repeat(1024),
        ] {
            log.insert(event_path!("service"), value);
            assert_eq!(mode.index(&log), None);
        }
        log.remove(event_path!("service"));
        assert_eq!(mode.index(&log), None);
    }

    #[test]
    fn validate_produces_request_limits_and_health() {
        use crate::config::ValidatedSink;
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
        "#})
        .unwrap();
        let validated = config.validate().expect("validation should succeed");
        // Default request limits and health settings are resolved during validation.
        assert_eq!(validated.request_limits.concurrency, None);
        assert!(validated.request_limits.timeout.as_secs() > 0);
        assert!(validated.health_config.retry_initial_backoff_secs > 0);
    }

    #[test]
    fn parse_aws_auth() {
        serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            auth:
              strategy: aws
              assume_role: role
        "#})
        .unwrap();

        serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            auth:
              strategy: aws
        "#})
        .unwrap();
    }

    #[test]
    fn parse_mode() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            mode: data_stream
            data_stream:
              type: synthetics
        "#})
        .unwrap();
        assert!(matches!(config.mode, ElasticsearchMode::DataStream));
        assert!(config.data_stream.is_some());
    }

    #[test]
    fn parse_distribution() {
        serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200", "http://localhost:9201"]
            distribution:
              retry_initial_backoff_secs: 10
        "#})
        .unwrap();
    }

    #[test]
    fn parse_version() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            api_version: v7
        "#})
        .unwrap();
        assert_eq!(config.api_version, ElasticsearchApiVersion::V7);
    }

    #[test]
    fn parse_version_auto() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            api_version: auto
        "#})
        .unwrap();
        assert_eq!(config.api_version, ElasticsearchApiVersion::Auto);
    }

    #[test]
    fn parse_default_bulk() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
        "#})
        .unwrap();
        assert_eq!(config.mode, ElasticsearchMode::Bulk);
        assert_eq!(config.bulk, BulkConfig::default());
    }

    #[test]
    fn parse_opensearch_service_type_managed() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: managed
        "#})
        .unwrap();
        assert_eq!(
            config.opensearch_service_type,
            OpenSearchServiceType::Managed
        );
    }

    #[test]
    fn parse_opensearch_service_type_serverless() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: serverless
            auth:
              strategy: aws
            api_version: auto
        "#})
        .unwrap();
        assert_eq!(
            config.opensearch_service_type,
            OpenSearchServiceType::Serverless
        );
    }

    #[test]
    fn parse_opensearch_service_type_default() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
        "#})
        .unwrap();
        assert_eq!(
            config.opensearch_service_type,
            OpenSearchServiceType::Managed
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn parse_opensearch_serverless_with_aws_auth() {
        let config = serde_yaml::from_str::<ElasticsearchConfig>(indoc::indoc! {r#"
            endpoints: ["http://localhost:9200"]
            opensearch_service_type: serverless
            auth:
              strategy: aws
            api_version: auto
        "#})
        .unwrap();
        assert_eq!(
            config.opensearch_service_type,
            OpenSearchServiceType::Serverless
        );
        assert!(matches!(config.auth, Some(ElasticsearchAuthConfig::Aws(_))));
        assert_eq!(config.api_version, ElasticsearchApiVersion::Auto);
    }
}
