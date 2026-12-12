use std::{path::PathBuf, sync::Arc, time::Duration};

use futures::FutureExt;
use snafu::Snafu;
use vector_lib::sensitive_string::SensitiveString;
use ydb::{
    AccessTokenCredentials, AnonymousCredentials, ClientBuilder, Codec, Credentials,
    DescribeTopicOptionsBuilder, FromEnvCredentials, HasGrpcOptions, MetadataUrlCredentials,
    ServiceAccountCredentials, StaticCredentials, TokenInfo, YdbError, YdbResult,
};

use super::{
    service::{MAX_WRITE_BYTES, MAX_WRITE_MESSAGES, YdbTopicRetryLogic, YdbTopicService},
    sink::YdbTopicSink,
};
use crate::{config::ValidatedSink, sinks::prelude::*};

/// Batch defaults for the `ydb_topic` sink.
#[derive(Clone, Copy, Debug, Default)]
pub struct YdbTopicDefaultBatchSettings;

impl SinkBatchSettings for YdbTopicDefaultBatchSettings {
    const MAX_EVENTS: Option<usize> = Some(1000);
    // The writer separately bounds the encoded data outstanding in the SDK.
    const MAX_BYTES: Option<usize> = Some(8 * 1024 * 1024);
    const TIMEOUT_SECS: f64 = 1.0;
}

/// Compression codec applied to messages written to the topic.
///
/// All of the supported codecs can be decoded by the YDB Go SDK
/// (`ydb-go-sdk/v3/topic`) readers without registering custom decoders.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum YdbTopicCodec {
    /// Let the SDK periodically sample messages to choose between `raw` and `gzip` among the codecs allowed by the topic.
    Auto,

    /// Write messages without compression.
    ///
    /// Compression is applied to every message separately, so short messages, such as
    /// log lines, barely shrink. Writing them uncompressed saves CPU.
    #[default]
    Raw,

    /// Compress messages with gzip.
    Gzip,
}

impl YdbTopicCodec {
    pub(super) const fn selection(self) -> ydb::CodecSelection {
        match self {
            Self::Auto => ydb::CodecSelection::Auto,
            Self::Raw => ydb::CodecSelection::Fixed(Codec::RAW),
            Self::Gzip => ydb::CodecSelection::Fixed(Codec::GZIP),
        }
    }

    fn supported_by(self, codecs: &[Codec]) -> bool {
        // An empty server list imposes no restrictions.
        codecs.is_empty()
            || match self {
                Self::Raw => codecs.contains(&Codec::RAW),
                Self::Gzip => codecs.contains(&Codec::GZIP),
                Self::Auto => codecs.contains(&Codec::RAW) || codecs.contains(&Codec::GZIP),
            }
    }
}

/// Authentication settings for YDB.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "strategy")]
#[configurable(metadata(
    docs::enum_tag_description = "The authentication strategy used to connect to YDB.

See the YDB [authentication documentation][ydb_auth_docs] for details about each strategy.

[ydb_auth_docs]: https://ydb.tech/docs/en/reference/ydb-sdk/auth"
))]
pub enum YdbAuthConfig {
    /// Anonymous access (no credentials).
    Anonymous {},

    /// A static access token, such as an IAM token.
    AccessToken {
        /// The access token.
        token: SensitiveString,
    },

    /// Login and password of a YDB built-in user.
    Static {
        /// The user name.
        #[configurable(metadata(docs::examples = "root"))]
        user: String,

        /// The password.
        password: SensitiveString,
    },

    /// Authorized key file of a Yandex Cloud service account.
    ServiceAccountKey {
        /// Path to the JSON service account key file.
        #[configurable(metadata(docs::examples = "/etc/vector/sa-key.json"))]
        key_file: PathBuf,
    },

    /// Token from the Yandex Cloud virtual machine metadata service.
    Metadata {},

    /// Credentials selected from environment variables.
    ///
    /// Vector checks `YDB_SERVICE_ACCOUNT_KEY_FILE_CREDENTIALS`, `YDB_ANONYMOUS_CREDENTIALS=1`,
    /// `YDB_METADATA_CREDENTIALS=1`, then `YDB_ACCESS_TOKEN_CREDENTIALS`.
    /// If none apply, Vector uses anonymous access.
    Environment {},
}

// The Rust SDK falls back to the VM metadata service. Only delegate to it
// when an environment variable actually selects a credential provider.
pub(super) fn has_environment_credentials(get: impl Fn(&str) -> Option<String>) -> bool {
    get("YDB_SERVICE_ACCOUNT_KEY_FILE_CREDENTIALS").is_some()
        || get("YDB_ANONYMOUS_CREDENTIALS").as_deref() == Some("1")
        || get("YDB_METADATA_CREDENTIALS").as_deref() == Some("1")
        || get("YDB_ACCESS_TOKEN_CREDENTIALS").is_some()
}

impl Default for YdbAuthConfig {
    fn default() -> Self {
        Self::Anonymous {}
    }
}

/// TLS settings for the connection to YDB.
///
/// TLS is enabled by using the `grpcs://` scheme in `endpoint`.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct YdbTlsConfig {
    /// Path to a PEM-encoded CA certificate used to verify the YDB server certificate.
    ///
    /// The SDK verifies each server against its own hostname. When omitted,
    /// the SDK uses the system root certificates.
    #[configurable(metadata(docs::examples = "/etc/ssl/certs/ydb-ca.pem"))]
    pub ca_file: Option<PathBuf>,
}

/// Configuration for the `ydb_topic` sink.
#[configurable_component(sink("ydb_topic", "Publish observability events to YDB topics."))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct YdbTopicSinkConfig {
    /// The YDB connection string.
    ///
    /// Uses the same format as the YDB Go SDK (`ydb.Open`): `grpc://` or `grpcs://` (TLS) scheme,
    /// host, explicit port, and an absolute database path. Set the path in the URL or in
    /// the `database` query parameter. Set credentials in `auth` and the CA certificate in `tls.ca_file`.
    #[configurable(metadata(docs::examples = "grpc://localhost:2136/local"))]
    #[configurable(metadata(
        docs::examples = "grpcs://ydb.serverless.yandexcloud.net:2135/?database=/ru-central1/b1gxxx/etnxxx"
    ))]
    pub endpoint: String,

    /// The topic path to write to.
    ///
    /// A relative path is resolved against the database.
    #[configurable(metadata(docs::examples = "vector/logs"))]
    pub topic: String,

    /// The producer ID of the write session.
    ///
    /// By default the producer ID is also the message group ID for partition routing.
    /// Omit this setting when multiple Vector instances share a configuration. The SDK
    /// generates a UUID each time it opens a writer. If set, the ID must be unique
    /// among concurrently active writers to the topic.
    pub producer_id: Option<String>,

    /// Write all messages to the given partition instead of routing them by producer ID.
    #[configurable(metadata(docs::examples = 0))]
    pub partition_id: Option<i64>,

    #[serde(default)]
    pub codec: YdbTopicCodec,

    #[serde(default)]
    pub auth: YdbAuthConfig,

    pub tls: Option<YdbTlsConfig>,

    pub encoding: EncodingConfig,

    #[serde(default)]
    pub batch: BatchConfig<YdbTopicDefaultBatchSettings>,

    #[serde(default)]
    pub request: TowerRequestConfig,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,
}

impl GenerateConfig for YdbTopicSinkConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc::indoc! {r#"
            endpoint: "grpc://localhost:2136/local"
            topic: "vector"
            encoding:
              codec: "json"
        "#})
        .unwrap()
    }
}

#[derive(Debug, Snafu)]
pub(super) enum YdbConfigError {
    #[snafu(display("invalid `endpoint`: {message}"))]
    InvalidEndpoint { message: String },
    #[snafu(display("`topic` must not be empty"))]
    EmptyTopic,
    #[snafu(display("`producer_id` must not be empty"))]
    EmptyProducerId,
    #[snafu(display("`partition_id` must not be negative"))]
    NegativePartitionId,
    #[snafu(display("`auth.token` must not be empty"))]
    EmptyAccessToken,
    #[snafu(display("`auth.user` must not be empty"))]
    EmptyUser,
    #[snafu(display("YDB topic `{topic}` does not support codec `{codec:?}`"))]
    UnsupportedCodec { topic: String, codec: YdbTopicCodec },
    #[snafu(display("YDB topic `{topic}` has no active partition {partition_id}"))]
    InactivePartition { topic: String, partition_id: i64 },
    #[snafu(display("`tls.ca_file` requires a `grpcs://` endpoint"))]
    InsecureCaFile,
}

/// Endpoint and database parsed from the connection string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ParsedEndpoint {
    /// `scheme://host:port`
    pub(super) endpoint: String,
    pub(super) database: String,
}

/// Parses a YDB connection string in the format accepted by the Go SDK.
///
/// The YDB Rust SDK panics on connection strings without an explicit port, so
/// they are rejected here with a readable error instead.
pub(super) fn parse_endpoint(endpoint: &str) -> Result<ParsedEndpoint, YdbConfigError> {
    let invalid = |message: String| YdbConfigError::InvalidEndpoint { message };

    let url = url::Url::parse(endpoint).map_err(|error| invalid(error.to_string()))?;
    match url.scheme() {
        "grpc" | "grpcs" => {}
        other => {
            return Err(invalid(format!(
                "unsupported scheme `{other}`, expected `grpc` or `grpcs`"
            )));
        }
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| invalid("missing host".to_owned()))?;
    let port = url.port().filter(|port| *port != 0).ok_or_else(|| {
        invalid("expected a non-zero port, for example `grpc://localhost:2136`".to_owned())
    })?;

    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(invalid(
            "credentials and fragments are not supported".to_owned(),
        ));
    }
    let mut database = url.path().to_owned();
    for (key, value) in url.query_pairs() {
        if key != "database" {
            return Err(invalid(
                "only the `database` query parameter is supported".to_owned(),
            ));
        }
        if !matches!(database.as_str(), "" | "/") || value.is_empty() || value == "/" {
            return Err(invalid("specify one non-empty database".to_owned()));
        }
        database = value.into_owned();
    }
    if database.is_empty() || database == "/" {
        return Err(invalid(
            "missing database, set it as the URL path or the `database` query parameter".to_owned(),
        ));
    }
    if !database.starts_with('/') {
        return Err(invalid("the database path must start with `/`".to_owned()));
    }

    Ok(ParsedEndpoint {
        endpoint: format!("{}://{host}:{port}", url.scheme()),
        database,
    })
}

#[derive(Clone, Debug)]
pub struct ValidatedYdbTopicSink {
    endpoint: ParsedEndpoint,
    batch_settings: BatcherSettings,
    pub(super) request_settings: crate::sinks::util::TowerRequestSettings,
}

#[async_trait::async_trait]
#[typetag::serde(name = "ydb_topic")]
impl SinkConfig for YdbTopicSinkConfig {
    fn input(&self) -> Input {
        Input::new(self.encoding.config().input_type() & (DataType::Log | DataType::Metric))
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[async_trait::async_trait]
impl ValidatedSink for YdbTopicSinkConfig {
    type Validated = ValidatedYdbTopicSink;

    fn validate(&self) -> crate::Result<ValidatedYdbTopicSink> {
        let endpoint = parse_endpoint(&self.endpoint)?;
        if self.tls.as_ref().is_some_and(|tls| tls.ca_file.is_some())
            && !endpoint.endpoint.starts_with("grpcs://")
        {
            return Err(Box::new(YdbConfigError::InsecureCaFile));
        }
        if self.topic.trim().is_empty() {
            return Err(Box::new(YdbConfigError::EmptyTopic));
        }
        if self
            .producer_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(Box::new(YdbConfigError::EmptyProducerId));
        }
        if self.partition_id.is_some_and(|id| id < 0) {
            return Err(Box::new(YdbConfigError::NegativePartitionId));
        }
        match &self.auth {
            YdbAuthConfig::AccessToken { token } if token.inner().trim().is_empty() => {
                return Err(Box::new(YdbConfigError::EmptyAccessToken));
            }
            YdbAuthConfig::Static { user, .. } if user.trim().is_empty() => {
                return Err(Box::new(YdbConfigError::EmptyUser));
            }
            _ => {}
        }
        self.encoding.validate()?;

        // The SDK writer accepts one group at a time. Apply backpressure
        // before Tower starts timing the next request, including retries.
        let mut request_settings = self.request.into_settings();
        request_settings.concurrency = Some(1);
        Ok(ValidatedYdbTopicSink {
            endpoint,
            batch_settings: self.batch.into_batcher_settings()?,
            request_settings,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedYdbTopicSink,
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let ValidatedYdbTopicSink {
            endpoint,
            batch_settings,
            request_settings,
        } = validated.clone();

        let writer = self.build_writer(endpoint).await?;
        let healthcheck = healthcheck(
            writer.clone(),
            self.topic.clone(),
            self.codec,
            self.partition_id,
        )
        .boxed();
        let service = ServiceBuilder::new()
            .settings(request_settings, YdbTopicRetryLogic)
            .service(writer.clone());

        let transformer = self.encoding.transformer();
        let serializer = self.encoding.build()?;
        let encoder = Encoder::<()>::new(serializer);

        let sink = YdbTopicSink::new(service, writer, batch_settings, transformer, encoder);

        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

impl YdbTopicSinkConfig {
    pub(super) async fn build_writer(
        &self,
        endpoint: ParsedEndpoint,
    ) -> crate::Result<YdbTopicService> {
        let factory = ClientFactory {
            config: self.clone(),
            endpoint,
        };
        // Validate local credentials and certificates before starting the sink.
        factory.builder()?;
        YdbTopicService::new(
            move || factory.builder(),
            self.writer_options(),
            Duration::from_secs(self.request.timeout_secs),
        )
        .await
    }

    fn writer_options(&self) -> ydb::TopicWriterOptions {
        let partitioning = match self.partition_id {
            Some(id) => ydb::PartitioningStrategy::PartitionId(id),
            None => ydb::PartitioningStrategy::ByProducerId,
        };
        ydb::TopicWriterOptions::builder()
            .topic_path(self.topic.clone())
            .maybe_producer_id(self.producer_id.clone())
            .partitioning(partitioning)
            .codec_selector(self.codec.selection())
            // A whole group must fit before we start polling its ACKs.
            .max_inflight_messages(MAX_WRITE_MESSAGES)
            .max_inflight_bytes(MAX_WRITE_BYTES)
            .build()
    }
}

/// Creates YDB clients.
///
/// The YDB SDK runs endpoint discovery when a client is created, which fails
/// if YDB is unreachable. Clients are therefore created lazily by the service,
/// so that Vector starts even while YDB is down.
struct ClientFactory {
    config: YdbTopicSinkConfig,
    endpoint: ParsedEndpoint,
}

impl ClientFactory {
    /// Prepares a client builder. Reads local files but does not connect to YDB.
    fn builder(&self) -> crate::Result<ClientBuilder> {
        let config = &self.config;
        // Keep SDK-specific query handlers out of credential and TLS selection.
        let mut builder = ClientBuilder::new_from_connection_string(&self.endpoint.endpoint)?
            .with_database(&self.endpoint.database);

        let ca_file = config.tls.as_ref().and_then(|tls| tls.ca_file.as_ref());
        if let Some(ca_file) = ca_file {
            builder = builder.load_certificate(ca_file)?;
        }

        builder = match &config.auth {
            YdbAuthConfig::Anonymous {} => builder.with_credentials(AnonymousCredentials::new()),
            YdbAuthConfig::AccessToken { token } => {
                builder.with_credentials(AccessTokenCredentials::from(token.inner()))
            }
            YdbAuthConfig::Static { user, password } => {
                let mut credentials = StaticCredentials::new(
                    user.clone(),
                    password.inner().to_owned(),
                    self.endpoint.endpoint.parse()?,
                    self.endpoint.database.clone(),
                );
                if let Some(ca_file) = ca_file {
                    credentials = credentials.load_certificate(ca_file)?;
                }
                builder.with_credentials(StaticLogin(Arc::new(credentials)))
            }
            YdbAuthConfig::ServiceAccountKey { key_file } => {
                builder.with_credentials(ServiceAccountCredentials::from_file(key_file)?)
            }
            YdbAuthConfig::Metadata {} => builder.with_credentials(MetadataUrlCredentials::new()),
            YdbAuthConfig::Environment {} => {
                if has_environment_credentials(|name| std::env::var(name).ok()) {
                    builder.with_credentials(FromEnvCredentials::new()?)
                } else {
                    builder.with_credentials(AnonymousCredentials::new())
                }
            }
        };

        Ok(builder)
    }
}

// The SDK invokes Credentials on a blocking thread. Its default static login
// creates an independent runtime there that can outlive a cancelled writer.
// Run the RPC on the calling client's runtime instead, including on renewal.
struct StaticLogin(Arc<StaticCredentials>);

impl Credentials for StaticLogin {
    fn create_token(&self) -> YdbResult<TokenInfo> {
        let credentials = Arc::clone(&self.0);
        let runtime = tokio::runtime::Handle::current();
        let login = runtime.spawn(async move {
            tokio::time::timeout(Duration::from_secs(10), credentials.acquire_token())
                .await
                .map_err(|_| YdbError::DeadlineExceeded)?
        });
        let token = runtime.block_on(login)??;
        AccessTokenCredentials::from(token).create_token()
    }
}

async fn healthcheck(
    service: YdbTopicService,
    topic: String,
    codec: YdbTopicCodec,
    partition_id: Option<i64>,
) -> crate::Result<()> {
    let client = service.client().await?;
    let options = DescribeTopicOptionsBuilder::default().build()?;
    let description = client
        .topic_client()
        .describe_topic(topic.clone(), options)
        .await?;
    if !codec.supported_by(&description.supported_codecs) {
        return Err(Box::new(YdbConfigError::UnsupportedCodec { topic, codec }));
    }
    if let Some(partition_id) = partition_id
        && !description
            .partitions
            .iter()
            .any(|partition| partition.partition_id == partition_id && partition.active)
    {
        return Err(Box::new(YdbConfigError::InactivePartition {
            topic,
            partition_id,
        }));
    }
    Ok(())
}
