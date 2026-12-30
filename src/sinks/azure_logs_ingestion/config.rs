use std::sync::Arc;

use azure_core::credentials::TokenCredential;
use http::uri::PathAndQuery;

use vector_lib::{configurable::configurable_component, schema};
use vrl::value::Kind;

use crate::{
    config::ValidatedSink,
    http::{HttpClient, get_http_scheme_from_uri},
    sinks::{
        azure_common::config::AzureAuthentication,
        prelude::*,
        util::{
            HttpEndpoint, RealtimeSizeBasedDefaultBatchSettings,
            http::{HttpStatusRetryLogic, RetryStrategy},
        },
    },
};

use super::{
    compression::AzureLogsIngestionCompression,
    service::{AzureLogsIngestionResponse, AzureLogsIngestionService, request_path},
    sink::AzureLogsIngestionSink,
};

/// Max number of bytes in request body
const MAX_BATCH_SIZE: usize = 30 * 1024 * 1024;

pub(super) fn default_scope() -> String {
    "https://monitor.azure.com/.default".into()
}

pub(super) fn default_timestamp_field() -> String {
    "TimeGenerated".into()
}

/// Configuration for the `azure_logs_ingestion` sink.
#[configurable_component(sink(
    "azure_logs_ingestion",
    "Publish log events to the Azure Monitor Logs Ingestion API."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct AzureLogsIngestionConfig {
    /// The [Data collection endpoint URI][endpoint] associated with the Log Analytics workspace.
    ///
    /// [endpoint]: https://learn.microsoft.com/en-us/azure/azure-monitor/logs/logs-ingestion-api-overview
    #[configurable(metadata(
        docs::examples = "https://my-dce-5kyl.eastus-1.ingest.monitor.azure.com"
    ))]
    pub endpoint: HttpEndpoint,

    /// The [Data collection rule immutable ID][dcr_immutable_id] for the Data collection endpoint.
    ///
    /// [dcr_immutable_id]: https://learn.microsoft.com/en-us/azure/azure-monitor/logs/logs-ingestion-api-overview
    #[configurable(metadata(docs::examples = "dcr-000a00a000a00000a000000aa000a0aa"))]
    pub dcr_immutable_id: String,

    /// The [Stream name][stream_name] for the Data collection rule.
    ///
    /// [stream_name]: https://learn.microsoft.com/en-us/azure/azure-monitor/logs/logs-ingestion-api-overview
    #[configurable(metadata(docs::examples = "Custom-MyTable"))]
    pub stream_name: String,

    pub auth: AzureAuthentication,

    /// [Token scope][token_scope] for dedicated Azure regions.
    ///
    /// [token_scope]: https://learn.microsoft.com/en-us/azure/azure-monitor/logs/logs-ingestion-api-overview
    #[configurable(metadata(docs::examples = "https://monitor.azure.us/.default"))]
    #[configurable(metadata(docs::examples = "https://monitor.azure.cn/.default"))]
    #[serde(default = "default_scope")]
    pub(super) token_scope: String,

    /// The destination field (column) for the timestamp.
    ///
    /// The setting of `log_schema.timestamp_key`, usually `timestamp`, is used as the source.
    /// Most schemas use `TimeGenerated`, but some use `Timestamp` (legacy) or `EventStartTime` (ASIM) [std_columns].
    ///
    /// [std_columns]: https://learn.microsoft.com/en-us/azure/azure-monitor/logs/log-standard-columns#timegenerated
    #[configurable(metadata(docs::examples = "EventStartTime"))]
    #[configurable(metadata(docs::examples = "Timestamp"))]
    #[serde(default = "default_timestamp_field")]
    pub timestamp_field: String,

    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub encoding: Transformer,

    /// Compression to apply to log batches before sending them to Azure.
    ///
    /// Only `none` and `gzip` are supported.
    #[serde(default)]
    pub compression: AzureLogsIngestionCompression,

    #[serde(default)]
    pub batch: BatchConfig<RealtimeSizeBasedDefaultBatchSettings>,

    #[serde(default)]
    pub request: TowerRequestConfig,

    pub tls: Option<TlsConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    #[serde(default)]
    pub retry_strategy: RetryStrategy,
}

impl Default for AzureLogsIngestionConfig {
    fn default() -> Self {
        Self {
            endpoint: HttpEndpoint::parse("http://localhost:8080").unwrap(),
            dcr_immutable_id: String::new(),
            stream_name: String::new(),
            auth: AzureAuthentication::default(),
            token_scope: default_scope(),
            timestamp_field: default_timestamp_field(),
            encoding: Transformer::default(),
            compression: AzureLogsIngestionCompression::default(),
            batch: BatchConfig::default(),
            request: TowerRequestConfig::default(),
            tls: None,
            acknowledgements: AcknowledgementsConfig::default(),
            retry_strategy: RetryStrategy::default(),
        }
    }
}

impl AzureLogsIngestionConfig {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_inner(
        &self,
        cx: &SinkContext,
        validated: &ValidatedAzureLogsIngestion,
        endpoint: HttpEndpoint,
        credential: Arc<dyn TokenCredential>,
        token_scope: String,
        timestamp_field: String,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let protocol = get_http_scheme_from_uri(endpoint.as_uri()).to_string();

        let tls_settings = TlsSettings::from_options(self.tls.as_ref())?;
        let client = HttpClient::new(tls_settings.into(), &cx.proxy)?;

        let service = AzureLogsIngestionService::new(
            client,
            endpoint.into_uri(),
            validated.path_and_query.clone(),
            credential,
            token_scope,
        )?;
        let healthcheck = service.healthcheck();

        let retry_logic = HttpStatusRetryLogic::new(
            |res: &AzureLogsIngestionResponse| res.http_status,
            self.retry_strategy.clone(),
        );
        let request_settings = self.request.into_settings();
        let service = ServiceBuilder::new()
            .settings(request_settings, retry_logic)
            .service(service);

        let sink = AzureLogsIngestionSink::new(
            validated.batch_settings,
            self.encoding.clone(),
            self.compression.into(),
            service,
            timestamp_field,
            protocol,
        );

        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

impl_generate_config_from_default!(AzureLogsIngestionConfig);

#[derive(Clone, Debug)]
pub struct ValidatedAzureLogsIngestion {
    batch_settings: BatcherSettings,
    path_and_query: PathAndQuery,
}

#[async_trait::async_trait]
#[typetag::serde(name = "azure_logs_ingestion")]
impl SinkConfig for AzureLogsIngestionConfig {
    fn input(&self) -> Input {
        let requirements =
            schema::Requirement::empty().optional_meaning("timestamp", Kind::timestamp());

        Input::log().with_schema_requirement(requirements)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[async_trait::async_trait]
impl ValidatedSink for AzureLogsIngestionConfig {
    type Validated = ValidatedAzureLogsIngestion;

    fn validate(&self) -> crate::Result<ValidatedAzureLogsIngestion> {
        let batch_settings = self
            .batch
            .validate()?
            .limit_max_bytes(MAX_BATCH_SIZE)?
            .into_batcher_settings()?;

        let path_and_query = request_path(&self.dcr_immutable_id, &self.stream_name)?;

        Ok(ValidatedAzureLogsIngestion {
            batch_settings,
            path_and_query,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedAzureLogsIngestion,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let credential: Arc<dyn TokenCredential> = self.auth.credential()?;

        self.build_inner(
            &cx,
            validated,
            self.endpoint.clone(),
            credential,
            self.token_scope.clone(),
            self.timestamp_field.clone(),
        )
    }
}
