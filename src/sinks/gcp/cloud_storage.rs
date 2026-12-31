use std::{collections::HashMap, convert::TryFrom, io};

use bytes::Bytes;
use chrono::{FixedOffset, Utc};
use http::header::{HeaderName, HeaderValue};
use indoc::indoc;
use snafu::{ResultExt, Snafu};
use tower::ServiceBuilder;
use uuid::Uuid;
use vector_common::sensitive_string::SensitiveString;
#[cfg(feature = "codecs-parquet")]
use vector_lib::codecs::BatchEncoder;
#[cfg(feature = "codecs-parquet")]
use vector_lib::codecs::encoding::{
    BatchSerializerConfig,
    format::{ParquetSchemaMode, ParquetSerializerConfig},
};
use vector_lib::{
    TimeZone,
    codecs::{EncoderKind, encoding::Framer},
    configurable::configurable_component,
    event::{EventFinalizers, Finalizable},
    request_metadata::RequestMetadata,
    stream::BatcherSettings,
};

use crate::{
    codecs::{Encoder, EncodingConfigWithFraming, SinkType, Transformer},
    config::{
        AcknowledgementsConfig, DataType, GenerateConfig, Input, SinkConfig, SinkContext,
        ValidatedSink,
    },
    event::Event,
    gcp::{GcpAuthenticator, GcpCredentialsConfig, Scope},
    http::{HttpClient, get_http_scheme_from_uri},
    serde::json::to_string,
    sinks::{
        Healthcheck, VectorSink,
        gcs_common::{
            config::{
                GcsPredefinedAcl, GcsRetryLogic, GcsStorageClass, build_healthcheck,
                default_endpoint,
            },
            service::{GcsRequest, GcsRequestSettings, GcsService},
            sink::GcsSink,
        },
        util::{
            BulkSizeBasedDefaultBatchSettings, Compression, HttpEndpoint, RequestBuilder,
            ServiceBuilderExt, TowerRequestConfig,
            batch::BatchConfig,
            metadata::RequestMetadataBuilder,
            partitioner::KeyPartitioner,
            request_builder::{EncodeResult, RequestParts},
            service::TowerRequestConfigDefaults,
            timezone_to_offset,
        },
    },
    template::{ConfinedTemplate, ConfinementConfig, Template, TemplateParseError},
    tls::{TlsConfig, TlsSettings},
};
use tracing::warn;

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum GcsHealthcheckError {
    #[snafu(display("key_prefix template parse error: {}", source))]
    KeyPrefixTemplate { source: TemplateParseError },
}

#[derive(Clone, Copy, Debug)]
pub struct GcsTowerRequestConfigDefaults;

impl TowerRequestConfigDefaults for GcsTowerRequestConfigDefaults {
    const RATE_LIMIT_NUM: u64 = 1_000;
}

/// Batch encoding configuration for the `gcp_cloud_storage` sink.
#[cfg(feature = "codecs-parquet")]
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "codec", rename_all = "snake_case")]
#[configurable(metadata(
    docs::enum_tag_description = "The codec to use for batch encoding events."
))]
pub enum GcsBatchEncoding {
    /// Encodes events in [Apache Parquet][apache_parquet] columnar format.
    ///
    /// [apache_parquet]: https://parquet.apache.org/
    Parquet(ParquetSerializerConfig),
}

/// Configuration for the `gcp_cloud_storage` sink.
#[configurable_component(sink(
    "gcp_cloud_storage",
    "Store observability events in GCP Cloud Storage."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct GcsSinkConfig {
    /// The GCS bucket name.
    #[configurable(metadata(docs::examples = "my-bucket"))]
    bucket: String,

    /// The Predefined ACL to apply to created objects.
    ///
    /// For more information, see [Predefined ACLs][predefined_acls].
    ///
    /// [predefined_acls]: https://cloud.google.com/storage/docs/access-control/lists#predefined-acl
    acl: Option<GcsPredefinedAcl>,

    /// The storage class for created objects.
    ///
    /// For more information, see the [storage classes][storage_classes] documentation.
    ///
    /// [storage_classes]: https://cloud.google.com/storage/docs/storage-classes
    storage_class: Option<GcsStorageClass>,

    /// The set of metadata `key:value` pairs for the created objects.
    ///
    /// For more information, see the [custom metadata][custom_metadata] documentation.
    ///
    /// [custom_metadata]: https://cloud.google.com/storage/docs/metadata#custom-metadata
    #[configurable(metadata(docs::additional_props_description = "A key/value pair."))]
    metadata: Option<HashMap<String, String>>,

    /// A prefix to apply to all object keys.
    ///
    /// Prefixes are useful for partitioning objects, such as by creating an object key that
    /// stores objects under a particular directory. If using a prefix for this purpose, it must end
    /// in `/` in order to act as a directory path. A trailing `/` is **not** automatically added.
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(
        docs::examples = "date=%F/",
        docs::examples = "date=%F/hour=%H/",
        docs::examples = "year=%Y/month=%m/day=%d/",
        docs::examples = "application_id={{ application_id }}/date=%F/"
    ))]
    key_prefix: Option<String>,

    /// The timestamp format for the time component of the object key.
    ///
    /// By default, object keys are appended with a timestamp that reflects when the objects are
    /// sent to S3, such that the resulting object key is functionally equivalent to joining the key
    /// prefix with the formatted timestamp, such as `date=2022-07-18/1658176486`.
    ///
    /// This would represent a `key_prefix` set to `date=%F/` and the timestamp of Mon Jul 18 2022
    /// 20:34:44 GMT+0000, with the `filename_time_format` being set to `%s`, which renders
    /// timestamps in seconds since the Unix epoch.
    ///
    /// Supports the common [`strftime`][chrono_strftime_specifiers] specifiers found in most
    /// languages.
    ///
    /// When set to an empty string, no timestamp is appended to the key prefix.
    ///
    /// [chrono_strftime_specifiers]: https://docs.rs/chrono/latest/chrono/format/strftime/index.html#specifiers
    #[serde(default = "default_time_format")]
    filename_time_format: String,

    /// Whether or not to append a UUID v4 token to the end of the object key.
    ///
    /// The UUID is appended to the timestamp portion of the object key, such that if the object key
    /// generated is `date=2022-07-18/1658176486`, setting this field to `true` results
    /// in an object key that looks like `date=2022-07-18/1658176486-30f6652c-71da-4f9f-800d-a1189c47c547`.
    ///
    /// This ensures there are no name collisions, and can be useful in high-volume workloads where
    /// object keys must be unique.
    #[serde(default = "crate::serde::default_true")]
    filename_append_uuid: bool,

    /// The filename extension to use in the object key.
    ///
    /// If not specified, the extension is determined by the compression scheme used.
    filename_extension: Option<String>,

    #[serde(flatten)]
    encoding: EncodingConfigWithFraming,

    /// Batch encoding configuration for columnar formats.
    ///
    /// When set, events are encoded together as a batch in a columnar format (Parquet)
    /// instead of the standard per-event framing-based encoding. The columnar format handles
    /// its own internal compression, so the top-level `compression` setting is bypassed and
    /// `content_encoding` cannot be set.
    ///
    /// The `encoding` option is still required when this is set, so provide a placeholder such as
    /// `encoding.codec: text`. The codec and `framing` are not used to encode events in this mode, but
    /// `encoding.only_fields`, `encoding.except_fields`, and `encoding.timestamp_format` still apply.
    #[cfg(feature = "codecs-parquet")]
    #[serde(default)]
    batch_encoding: Option<GcsBatchEncoding>,

    /// Compression configuration.
    ///
    /// All compression algorithms use the default compression level unless otherwise specified.
    ///
    /// Some cloud storage API clients and browsers handle decompression transparently, so
    /// depending on how they are accessed, files may not always appear to be compressed.
    #[serde(default)]
    compression: Compression,

    /// Overrides the MIME type of the created objects.
    ///
    /// Directly comparable to the `Content-Type` HTTP header.
    ///
    /// If not specified, defaults to the encoder's content type.
    #[configurable(metadata(
        docs::examples = "text/plain; charset=utf-8",
        docs::examples = "application/gzip"
    ))]
    content_type: Option<String>,

    /// Overrides what content encoding has been applied to the object.
    ///
    /// Directly comparable to the `Content-Encoding` HTTP header.
    ///
    /// If not specified, the compression scheme used dictates this value.
    ///
    /// This cannot be set when `batch_encoding` is configured.
    #[configurable(metadata(docs::examples = "gzip", docs::examples = "zstd"))]
    content_encoding: Option<String>,

    /// Sets the `Cache-Control` header for the created objects.
    ///
    /// Directly comparable to the `Cache-Control` HTTP header.
    #[configurable(metadata(docs::examples = "no-transform"))]
    cache_control: Option<String>,

    #[serde(default)]
    batch: BatchConfig<BulkSizeBasedDefaultBatchSettings>,

    /// API endpoint for Google Cloud Storage
    #[configurable(metadata(docs::examples = "http://localhost:9000"))]
    #[configurable(validation(format = "uri"))]
    #[serde(default = "default_endpoint")]
    endpoint: HttpEndpoint,

    #[serde(default)]
    request: TowerRequestConfig<GcsTowerRequestConfigDefaults>,

    #[serde(flatten)]
    auth: GcpCredentialsConfig,

    /// An [API key][gcp_api_key].
    ///
    /// [gcp_api_key]: https://cloud.google.com/docs/authentication/api-keys
    #[configurable(
        deprecated = "API keys are not supported by Google Cloud Storage; use `credentials_path` or default GCE credentials instead."
    )]
    api_key: Option<SensitiveString>,

    tls: Option<TlsConfig>,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    acknowledgements: AcknowledgementsConfig,

    #[serde(default)]
    pub timezone: Option<TimeZone>,

    #[serde(flatten)]
    pub confinement: ConfinementConfig,
}

fn default_time_format() -> String {
    "%s".to_string()
}

#[cfg(test)]
fn default_config(encoding: EncodingConfigWithFraming) -> GcsSinkConfig {
    GcsSinkConfig {
        bucket: String::default(),
        acl: Option::default(),
        storage_class: Option::default(),
        metadata: Option::default(),
        key_prefix: Option::default(),
        filename_time_format: default_time_format(),
        filename_append_uuid: true,
        filename_extension: Option::default(),
        content_type: Option::default(),
        content_encoding: Option::default(),
        cache_control: Option::default(),
        encoding,
        #[cfg(feature = "codecs-parquet")]
        batch_encoding: Option::default(),
        compression: Compression::gzip_default(),
        batch: BatchConfig::default(),
        endpoint: default_endpoint(),
        request: TowerRequestConfig::default(),
        auth: GcpCredentialsConfig::default(),
        api_key: Option::default(),
        tls: Option::default(),
        acknowledgements: AcknowledgementsConfig::default(),
        timezone: Option::default(),
        confinement: ConfinementConfig::default(),
    }
}

impl GenerateConfig for GcsSinkConfig {
    fn generate_config() -> serde_json::Value {
        serde_yaml::from_str(indoc! {r"
            bucket: my-bucket
            credentials_path: /path/to/credentials.json
            framing:
              method: newline_delimited
            encoding:
              codec: json
        "})
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "gcp_cloud_storage")]
impl SinkConfig for GcsSinkConfig {
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.confinement)
    }

    fn input(&self) -> Input {
        Input::new(self.encoding.config().1.input_type() & DataType::Log)
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[async_trait::async_trait]
impl ValidatedSink for GcsSinkConfig {
    type Validated = ValidatedGcsSink;

    fn validate(&self) -> crate::Result<ValidatedGcsSink> {
        self.encoding.validate()?;
        #[cfg(feature = "codecs-parquet")]
        self.validate_batch_encoding()?;
        let base_url = self.endpoint.append_path(&format!("{}/", self.bucket))?;
        let batch_settings = self.batch.into_batcher_settings()?;
        let key_prefix_template = self.key_prefix_template()?;

        Ok(ValidatedGcsSink {
            base_url,
            batch_settings,
            key_prefix_template,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedGcsSink,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        if self.api_key.is_some() {
            warn!(
                "DEPRECATED: The `api_key` option is deprecated and not supported by Google Cloud Storage. See https://vector.dev/deprecations/#gcp_cloud_storage_api_key for migration instructions."
            );
        }

        let ValidatedGcsSink { base_url, .. } = validated;

        let auth = self
            .auth
            .build(Scope::DevStorageReadWrite, self.api_key.as_ref())
            .await?;

        let tls = TlsSettings::from_options(self.tls.as_ref())?;
        let client = HttpClient::new(tls.into(), cx.proxy())?;
        let healthcheck = build_healthcheck(
            self.bucket.clone(),
            client.clone(),
            base_url.clone(),
            auth.clone(),
        );
        auth.spawn_regenerate_token();
        let sink = self.build_sink(client, base_url.clone(), auth, &cx, validated)?;
        Ok((sink, healthcheck))
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedGcsSink {
    base_url: HttpEndpoint,
    batch_settings: BatcherSettings,
    key_prefix_template: ConfinedTemplate,
}

impl GcsSinkConfig {
    fn build_sink(
        &self,
        client: HttpClient,
        base_url: HttpEndpoint,
        auth: GcpAuthenticator,
        cx: &SinkContext,
        validated: &ValidatedGcsSink,
    ) -> crate::Result<VectorSink> {
        let request = self.request.into_settings();

        let partitioner = KeyPartitioner::new(validated.key_prefix_template.clone(), None);

        let protocol = get_http_scheme_from_uri(base_url.as_uri());

        let svc = ServiceBuilder::new()
            .settings(request, GcsRetryLogic::default())
            .service(GcsService::new(client, base_url, auth));

        let request_settings = RequestSettings::new(self, cx)?;

        let sink = GcsSink::new(
            svc,
            request_settings,
            partitioner,
            validated.batch_settings,
            protocol,
        );

        Ok(VectorSink::from_event_streamsink(sink))
    }

    #[cfg(test)]
    fn key_partitioner(&self) -> crate::Result<KeyPartitioner> {
        let tpl = self.key_prefix_template()?;
        Ok(KeyPartitioner::new(tpl, None))
    }

    fn key_prefix_template(&self) -> crate::Result<ConfinedTemplate> {
        let tpl = Template::try_from(self.key_prefix.as_deref().unwrap_or("date=%F/"))
            .context(KeyPrefixTemplateSnafu)?;
        tpl.confine(&self.confinement, Self::NAME, "key_prefix")
    }

    /// Checks the batch encoding options that can be verified without reading the schema file.
    #[cfg(feature = "codecs-parquet")]
    fn validate_batch_encoding(&self) -> crate::Result<()> {
        let Some(GcsBatchEncoding::Parquet(parquet_config)) = &self.batch_encoding else {
            return Ok(());
        };

        // Parquet compresses data within the file, so the object itself is never encoded. Labeling
        // it otherwise makes Cloud Storage and HTTP clients try to decompress it.
        if self.content_encoding.is_some() {
            return Err("`content_encoding` cannot be set when `batch_encoding` is configured; use `batch_encoding.compression` to compress Parquet files".into());
        }

        if parquet_config.schema_mode != ParquetSchemaMode::AutoInfer
            && parquet_config.schema_file.is_none()
        {
            return Err("`batch_encoding.schema_file` is required unless `batch_encoding.schema_mode` is `auto_infer`".into());
        }

        Ok(())
    }

    fn encoder_settings(&self) -> crate::Result<EncoderSettings> {
        #[cfg(feature = "codecs-parquet")]
        if let Some(GcsBatchEncoding::Parquet(parquet_config)) = &self.batch_encoding {
            let batch_serializer =
                BatchSerializerConfig::Parquet(parquet_config.clone()).build_batch_serializer()?;
            let encoder = BatchEncoder::new(batch_serializer);

            if self.compression != Compression::None {
                warn!("Top level compression setting ignored when batch_encoding set to parquet.");
            }

            return Ok(EncoderSettings {
                content_type: encoder.content_type().unwrap_or("application/octet-stream"),
                extension: "parquet",
                // Batch formats handle their own compression internally
                compression: Compression::None,
                encoder: EncoderKind::Batch(encoder),
            });
        }

        let (framer, serializer) = self.encoding.build(SinkType::MessageBased)?;
        let encoder = Encoder::<Framer>::new(framer, serializer);

        Ok(EncoderSettings {
            content_type: encoder.content_type(),
            extension: self.compression.extension(),
            compression: self.compression,
            encoder: EncoderKind::Framed(Box::new(encoder)),
        })
    }
}

// The encoder, along with the object settings that are derived from it unless
// they are overridden in the configuration.
struct EncoderSettings {
    encoder: EncoderKind,
    compression: Compression,
    content_type: &'static str,
    extension: &'static str,
}

// Settings required to produce a request that do not change per
// request. All possible values are pre-computed for direct use in
// producing a request.
#[derive(Clone, Debug)]
struct RequestSettings {
    acl: Option<HeaderValue>,
    content_type: HeaderValue,
    content_encoding: Option<HeaderValue>,
    storage_class: HeaderValue,
    cache_control: Option<HeaderValue>,
    headers: Vec<(HeaderName, HeaderValue)>,
    extension: String,
    time_format: String,
    append_uuid: bool,
    encoder: (Transformer, EncoderKind),
    compression: Compression,
    tz_offset: Option<FixedOffset>,
}

impl RequestBuilder<(String, Vec<Event>)> for RequestSettings {
    type Metadata = String;
    type Events = Vec<Event>;
    type Encoder = (Transformer, EncoderKind);
    type Payload = Bytes;
    type Request = GcsRequest;
    type Error = io::Error;

    fn compression(&self) -> Compression {
        self.compression
    }

    fn encoder(&self) -> &Self::Encoder {
        &self.encoder
    }

    fn split_input(
        &self,
        input: (String, Vec<Event>),
    ) -> RequestParts<Self::Metadata, Self::Events> {
        let (partition_key, mut events) = input;
        let finalizers = events.take_finalizers();
        let builder = RequestMetadataBuilder::from_events(&events);

        RequestParts {
            metadata: partition_key,
            request_metadata_builder: builder,
            events,
            finalizers,
        }
    }

    fn build_request(
        &self,
        key: Self::Metadata,
        finalizers: EventFinalizers,
        metadata: RequestMetadata,
        payload: EncodeResult<Self::Payload>,
    ) -> Self::Request {
        // TODO: pull the seconds from the last event
        let filename = {
            let seconds = match self.tz_offset {
                Some(offset) => Utc::now().with_timezone(&offset).format(&self.time_format),
                None => Utc::now()
                    .with_timezone(&chrono::Utc)
                    .format(&self.time_format),
            };

            if self.append_uuid {
                let uuid = Uuid::new_v4();
                format!("{seconds}-{}", uuid.hyphenated())
            } else {
                seconds.to_string()
            }
        };

        let key = format!("{key}{filename}.{}", self.extension);
        let body = payload.into_payload();

        GcsRequest {
            key,
            body,
            finalizers,
            settings: GcsRequestSettings {
                acl: self.acl.clone(),
                content_type: self.content_type.clone(),
                content_encoding: self.content_encoding.clone(),
                storage_class: self.storage_class.clone(),
                cache_control: self.cache_control.clone(),
                headers: self.headers.clone(),
            },
            metadata,
        }
    }
}

impl RequestSettings {
    fn new(config: &GcsSinkConfig, cx: &SinkContext) -> crate::Result<Self> {
        let transformer = config.encoding.transformer();
        let EncoderSettings {
            encoder,
            compression,
            content_type: default_content_type,
            extension: default_extension,
        } = config.encoder_settings()?;
        let acl = config
            .acl
            .map(|acl| HeaderValue::from_str(&to_string(acl)).unwrap());
        let content_type_str = config
            .content_type
            .as_deref()
            .unwrap_or(default_content_type);
        let content_type = HeaderValue::from_str(content_type_str)?;
        let content_encoding = match &config.content_encoding {
            Some(ce) => Some(HeaderValue::from_str(ce)?),
            None => compression
                .content_encoding()
                .map(|ce| HeaderValue::from_str(&to_string(ce)).unwrap()),
        };
        let storage_class = config.storage_class.unwrap_or_default();
        let storage_class = HeaderValue::from_str(&to_string(storage_class)).unwrap();
        let cache_control = config
            .cache_control
            .as_ref()
            .map(|cc| HeaderValue::from_str(cc))
            .transpose()?;
        let metadata = config.metadata.as_ref().map_or_else(
            || Ok(vec![]),
            |metadata| {
                metadata
                    .iter()
                    .map(make_header)
                    .collect::<Result<Vec<_>, _>>()
            },
        )?;
        let extension = config
            .filename_extension
            .clone()
            .unwrap_or_else(|| default_extension.into());
        let time_format = config.filename_time_format.clone();
        let append_uuid = config.filename_append_uuid;
        let offset = config
            .timezone
            .or(cx.globals.timezone)
            .and_then(timezone_to_offset);

        Ok(Self {
            acl,
            content_type,
            content_encoding,
            storage_class,
            cache_control,
            headers: metadata,
            extension,
            time_format,
            append_uuid,
            compression,
            encoder: (transformer, encoder),
            tz_offset: offset,
        })
    }
}

// Make a header pair from a key-value string pair
fn make_header((name, value): (&String, &String)) -> crate::Result<(HeaderName, HeaderValue)> {
    Ok((
        HeaderName::from_bytes(name.as_bytes())?,
        HeaderValue::from_str(value)?,
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{StreamExt as _, future::ready, stream};
    use vector_lib::{
        EstimatedJsonEncodedSizeOf,
        codecs::{
            JsonSerializerConfig, NewlineDelimitedEncoderConfig, TextSerializerConfig,
            encoding::FramingConfig,
        },
        event::{BatchNotifier, BatchStatus},
        partition::{PartitionDecision, Partitioner},
        request_metadata::GroupedCountByteSize,
    };
    use vrl::event_path;

    use super::*;
    use crate::{
        event::LogEvent,
        sinks::util::test::build_test_server,
        template::{ConfinementConfig, Template},
        test_util::{
            addr::next_addr,
            components::{SINK_TAGS, run_and_assert_sink_compliance},
            http::{always_200_response, spawn_blackhole_http_server},
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<GcsSinkConfig>();
    }

    #[test]
    fn validate_produces_usable_values() {
        use crate::config::ValidatedSink;

        let config = GcsSinkConfig {
            bucket: "my-bucket".into(),
            key_prefix: Some("date=%F/".into()),
            endpoint: HttpEndpoint::parse("https://storage.googleapis.com")
                .expect("valid endpoint"),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };
        let validated = config.validate().expect("validation should succeed");
        assert_eq!(
            validated.base_url.to_string(),
            "https://storage.googleapis.com/my-bucket/"
        );
        assert_eq!(validated.key_prefix_template.to_string(), "date=%F/");
    }

    #[tokio::test]
    async fn component_spec_compliance() {
        let mock_endpoint = spawn_blackhole_http_server(always_200_response).await;

        let context = SinkContext::default();

        let tls = TlsSettings::from_options(None).expect("should not fail to create TLS settings");
        let client = HttpClient::new(tls.into(), context.proxy())
            .expect("should not fail to create HTTP client");

        let config = GcsSinkConfig {
            endpoint: HttpEndpoint::new(mock_endpoint.clone()).expect("valid mock endpoint"),
            ..default_config((None::<FramingConfig>, JsonSerializerConfig::default()).into())
        };
        let validated = config.validate().expect("validation should succeed");
        let sink = config
            .build_sink(
                client,
                HttpEndpoint::new(mock_endpoint).expect("valid mock endpoint"),
                GcpAuthenticator::None,
                &context,
                &validated,
            )
            .expect("failed to build sink");

        let event = Event::Log(LogEvent::from("simple message"));
        run_and_assert_sink_compliance(sink, stream::once(ready(event)), &SINK_TAGS).await;
    }

    #[tokio::test]
    async fn retries_on_no_connection() {
        let (_guard, addr) = next_addr();

        let context = SinkContext::default();
        let tls = TlsSettings::from_options(None).expect("should not fail to create TLS settings");
        let client = HttpClient::new(tls.into(), context.proxy())
            .expect("should not fail to create HTTP client");
        let endpoint = HttpEndpoint::parse(&format!("http://{addr}")).expect("valid mock endpoint");
        let config = GcsSinkConfig {
            endpoint: endpoint.clone(),
            ..default_config((None::<FramingConfig>, JsonSerializerConfig::default()).into())
        };
        let validated = config.validate().expect("validation should succeed");
        let sink = config
            .build_sink(
                client,
                endpoint,
                GcpAuthenticator::None,
                &context,
                &validated,
            )
            .expect("failed to build sink");

        let (batch, mut receiver) = BatchNotifier::new_with_receiver();
        let event = Event::Log(LogEvent::from("simple message").with_batch_notifier(&batch));
        drop(batch);
        let pump = tokio::spawn(sink.run_events(vec![event]));

        // Start the server only after the sink has failed to connect at least once.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (mut rx, trigger, server) = build_test_server(addr);
        tokio::spawn(server);

        pump.await.unwrap().unwrap();
        drop(trigger);

        assert_eq!(receiver.try_recv(), Ok(BatchStatus::Delivered));
        let (parts, _) = rx.next().await.expect("server should receive the request");
        assert_eq!(parts.method, http::Method::PUT);
    }

    #[test]
    fn gcs_encode_event_apply_rules() {
        crate::test_util::trace_init();

        let message = "hello world".to_string();
        let mut event = LogEvent::from(message);
        event.insert(event_path!("key"), "value");

        let sink_config = GcsSinkConfig {
            key_prefix: Some("key: {{ key }}".into()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };
        let PartitionDecision::Route(key) = sink_config
            .key_partitioner()
            .unwrap()
            .partition(&Event::Log(event))
            .expect("key wasn't provided")
        else {
            panic!("expected the event to route");
        };

        assert_eq!(key, "key: value");
    }

    fn request_settings(sink_config: &GcsSinkConfig, context: &SinkContext) -> RequestSettings {
        RequestSettings::new(sink_config, context).expect("Could not create request settings")
    }

    fn build_request(extension: Option<&str>, uuid: bool, compression: Compression) -> GcsRequest {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            key_prefix: Some("key/".into()),
            filename_time_format: "date".into(),
            filename_extension: extension.map(Into::into),
            filename_append_uuid: uuid,
            compression,
            ..default_config(
                (
                    Some(NewlineDelimitedEncoderConfig::new()),
                    JsonSerializerConfig::default(),
                )
                    .into(),
            )
        };
        let log = LogEvent::default().into();
        let PartitionDecision::Route(key) = sink_config
            .key_partitioner()
            .unwrap()
            .partition(&log)
            .expect("key wasn't provided")
        else {
            panic!("expected the event to route");
        };

        let mut byte_size = GroupedCountByteSize::new_untagged();
        byte_size.add_event(&log, log.estimated_json_encoded_size_of());

        let request_settings = request_settings(&sink_config, &context);
        let RequestParts {
            metadata,
            request_metadata_builder: metadata_request_builder,
            finalizers,
            ..
        } = request_settings.split_input((key, vec![log]));
        let payload = EncodeResult::uncompressed(Bytes::new(), byte_size);
        let request_metadata = metadata_request_builder.build(&payload);

        request_settings.build_request(metadata, finalizers, request_metadata, payload)
    }

    #[test]
    fn gcs_build_request() {
        let req = build_request(Some("ext"), false, Compression::None);
        assert_eq!(req.key, "key/date.ext".to_string());

        let req = build_request(None, false, Compression::None);
        assert_eq!(req.key, "key/date.log".to_string());

        let req = build_request(None, false, Compression::gzip_default());
        assert_eq!(req.key, "key/date.log.gz".to_string());

        let req = build_request(None, true, Compression::gzip_default());
        assert_ne!(req.key, "key/date.log.gz".to_string());
    }

    #[test]
    fn gcs_content_type_default() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            content_type: None,
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should default to encoder's content type which is "text/plain" for text codec
        assert_eq!(
            request_settings.content_type.to_str().unwrap(),
            "text/plain"
        );
    }

    #[test]
    fn gcs_content_type_custom() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            content_type: Some("text/plain; charset=utf-8".to_string()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should use custom content type
        assert_eq!(
            request_settings.content_type.to_str().unwrap(),
            "text/plain; charset=utf-8"
        );
    }

    #[test]
    fn gcs_content_type_invalid() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            // Invalid header value with newline character
            content_type: Some("text/plain\nInvalid".to_string()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let result = RequestSettings::new(&sink_config, &context);
        // Should return an error, not panic
        assert!(result.is_err());
    }

    #[test]
    fn gcs_content_encoding_default() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            content_encoding: None,
            compression: Compression::gzip_default(),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should default to compression's content encoding which is "gzip"
        assert_eq!(
            request_settings.content_encoding.unwrap().to_str().unwrap(),
            "gzip"
        );
    }

    #[test]
    fn gcs_content_encoding_none_when_no_compression() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            content_encoding: None,
            compression: Compression::None,
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should be None when compression is None
        assert!(request_settings.content_encoding.is_none());
    }

    #[test]
    fn gcs_content_encoding_custom() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            content_encoding: Some("gzip".to_string()),
            compression: Compression::None,
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should use custom content encoding
        assert_eq!(
            request_settings.content_encoding.unwrap().to_str().unwrap(),
            "gzip"
        );
    }

    #[test]
    fn gcs_content_encoding_invalid() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            // Invalid header value with newline character
            content_encoding: Some("gzip\nInvalid".to_string()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let result = RequestSettings::new(&sink_config, &context);
        // Should return an error, not panic
        assert!(result.is_err());
    }

    #[test]
    fn gcs_content_encoding_empty() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            // Empty string to disable content encoding header even with compression
            content_encoding: Some(String::new()),
            compression: Compression::gzip_default(),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should use empty content encoding (overriding the compression default)
        assert_eq!(
            request_settings.content_encoding.unwrap().to_str().unwrap(),
            ""
        );
    }

    #[test]
    fn gcs_cache_control_default() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            cache_control: None,
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        // Should be None by default
        assert!(request_settings.cache_control.is_none());
    }

    #[test]
    fn gcs_cache_control_custom() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            cache_control: Some("no-transform".to_string()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let request_settings = request_settings(&sink_config, &context);
        assert_eq!(
            request_settings.cache_control.unwrap().to_str().unwrap(),
            "no-transform"
        );
    }

    #[test]
    fn gcs_cache_control_invalid() {
        let context = SinkContext::default();
        let sink_config = GcsSinkConfig {
            // Invalid header value with newline character
            cache_control: Some("no-cache\nInvalid".to_string()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };

        let result = RequestSettings::new(&sink_config, &context);
        // Should return an error, not panic
        assert!(result.is_err());
    }

    /// `batch_encoding` accepts the `parquet` codec with its schema and compression options.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_batch_encoding_parses() {
        use vector_lib::codecs::encoding::format::ParquetCompression;

        let config: GcsSinkConfig = serde_yaml::from_str(indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
              schema_mode: auto_infer
              compression:
                algorithm: snappy
        "})
        .expect("correct batch_encoding shape should parse");

        let batch_enc = config
            .batch_encoding
            .expect("batch_encoding should be Some");
        let GcsBatchEncoding::Parquet(ref p) = batch_enc;
        assert_eq!(p.schema_mode, ParquetSchemaMode::AutoInfer);
        assert_eq!(p.compression, ParquetCompression::Snappy);
    }

    #[cfg(feature = "codecs-parquet")]
    fn parquet_sink_config() -> GcsSinkConfig {
        use vector_lib::codecs::encoding::format::ParquetCompression;

        let parquet_config = ParquetSerializerConfig {
            schema_mode: ParquetSchemaMode::AutoInfer,
            compression: ParquetCompression::Snappy,
            ..Default::default()
        };

        GcsSinkConfig {
            batch_encoding: Some(GcsBatchEncoding::Parquet(parquet_config)),
            compression: Compression::None,
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        }
    }

    /// Content-Type must be auto-detected as `application/vnd.apache.parquet`
    /// when `batch_encoding` is set and `content_type` is not explicitly provided.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_content_type_auto_detected() {
        let request_settings = request_settings(&parquet_sink_config(), &SinkContext::default());
        assert_eq!(
            request_settings.content_type.to_str().unwrap(),
            "application/vnd.apache.parquet",
            "Content-Type must be auto-detected for Parquet"
        );
    }

    /// When user explicitly sets `content_type`, the auto-detection must not override it.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_content_type_user_override_preserved() {
        let sink_config = GcsSinkConfig {
            content_type: Some("application/octet-stream".to_string()),
            ..parquet_sink_config()
        };
        let request_settings = request_settings(&sink_config, &SinkContext::default());
        assert_eq!(
            request_settings.content_type.to_str().unwrap(),
            "application/octet-stream",
            "User-specified Content-Type must not be overridden"
        );
    }

    /// The filename extension defaults to `parquet` when `batch_encoding` is set.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_filename_extension_default() {
        let request_settings = request_settings(&parquet_sink_config(), &SinkContext::default());
        assert_eq!(request_settings.extension, "parquet");
    }

    /// An explicit `filename_extension` overrides the `.parquet` default.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_filename_extension_user_override() {
        let sink_config = GcsSinkConfig {
            filename_extension: Some("pq".to_string()),
            ..parquet_sink_config()
        };
        let request_settings = request_settings(&sink_config, &SinkContext::default());
        assert_eq!(request_settings.extension, "pq");
    }

    /// Top-level compression is bypassed when `batch_encoding` is set, since
    /// Parquet handles compression internally.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_top_level_compression_bypassed() {
        let sink_config = GcsSinkConfig {
            // Even with gzip requested, Parquet encoding bypasses it.
            compression: Compression::gzip_default(),
            ..parquet_sink_config()
        };
        let request_settings = request_settings(&sink_config, &SinkContext::default());
        assert_eq!(request_settings.compression, Compression::None);
        // No outer Content-Encoding since compression is bypassed.
        assert!(request_settings.content_encoding.is_none());
    }

    /// Parquet files are not compressed as a whole, so any `Content-Encoding` would mislabel them.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_rejects_content_encoding() {
        let config = GcsSinkConfig {
            compression: Compression::gzip_default(),
            content_encoding: Some("gzip".to_string()),
            ..parquet_sink_config()
        };

        let err = config.validate().unwrap_err();
        assert!(
            err.to_string()
                .contains("`content_encoding` cannot be set when `batch_encoding` is configured"),
            "unexpected error: {err}"
        );
    }

    /// A missing `schema_file` is reported by validation, which does not read the file itself.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_schema_file_required_unless_inferred() {
        let config = |schema_mode, schema_file: Option<&str>| GcsSinkConfig {
            batch_encoding: Some(GcsBatchEncoding::Parquet(ParquetSerializerConfig {
                schema_mode,
                schema_file: schema_file.map(Into::into),
                ..Default::default()
            })),
            ..parquet_sink_config()
        };

        for schema_mode in [ParquetSchemaMode::Relaxed, ParquetSchemaMode::Strict] {
            let err = config(schema_mode, None).validate().unwrap_err();
            assert!(
                err.to_string()
                    .contains("`batch_encoding.schema_file` is required"),
                "unexpected error for {schema_mode:?}: {err}"
            );
            config(schema_mode, Some("/does/not/exist.schema"))
                .validate()
                .expect("validation should not read the schema file");
        }

        config(ParquetSchemaMode::AutoInfer, None)
            .validate()
            .expect("inferred schemas should not need a schema file");
    }

    /// Codecs other than `parquet` must be rejected at parse time, since
    /// `GcsBatchEncoding` only exposes the `parquet` variant.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_batch_encoding_rejects_unsupported_codec() {
        let err = serde_yaml::from_str::<GcsSinkConfig>(indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: arrow_stream
        "})
        .unwrap_err();

        assert!(
            err.to_string().contains("arrow_stream"),
            "expected error to mention the offending codec, got: {err}"
        );
    }

    /// `schema_mode` defaults to `relaxed` when not specified.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_schema_mode_defaults_to_relaxed() {
        let config: GcsSinkConfig = serde_yaml::from_str(indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
        "})
        .unwrap();

        let GcsBatchEncoding::Parquet(p) = config.batch_encoding.unwrap();
        assert_eq!(p.schema_mode, ParquetSchemaMode::Relaxed);
    }

    /// Encodes ten log events through the sink's request builder, returning the row count and
    /// column names read back from the resulting Parquet file.
    #[cfg(feature = "codecs-parquet")]
    fn encode_parquet(sink_config: &GcsSinkConfig) -> (usize, Vec<String>) {
        use parquet::{
            file::reader::{FileReader, SerializedFileReader},
            record::reader::RowIter,
        };

        let events: Vec<Event> = (0..10)
            .map(|i| {
                let mut log = LogEvent::from(format!("message_{i}"));
                log.insert(event_path!("host"), format!("host_{}", i % 3));
                Event::from(log)
            })
            .collect();

        let body = request_settings(sink_config, &SinkContext::default())
            .encode_events(events)
            .expect("parquet encoding should succeed")
            .into_payload();
        assert!(
            body.starts_with(b"PAR1"),
            "output is missing the Parquet magic bytes"
        );

        let reader = SerializedFileReader::new(body).expect("output should be a Parquet file");
        let columns = reader
            .metadata()
            .file_metadata()
            .schema_descr()
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect();
        let rows = RowIter::from_file_into(Box::new(reader)).count();

        (rows, columns)
    }

    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_encodes_valid_file() {
        let (rows, columns) = encode_parquet(&parquet_sink_config());

        assert_eq!(rows, 10);
        assert!(columns.contains(&"message".to_string()), "{columns:?}");
        assert!(columns.contains(&"host".to_string()), "{columns:?}");
    }

    /// The `encoding` codec is unused in batch mode, but its field filtering still applies.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_applies_encoding_field_filters() {
        let config: GcsSinkConfig = serde_yaml::from_str(indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
              except_fields: [host]
            batch_encoding:
              codec: parquet
              schema_mode: auto_infer
        "})
        .unwrap();

        let (rows, columns) = encode_parquet(&config);

        assert_eq!(rows, 10);
        assert!(columns.contains(&"message".to_string()), "{columns:?}");
        assert!(!columns.contains(&"host".to_string()), "{columns:?}");
    }

    #[test]
    fn confinement_rejects_unconfined_key_prefix() {
        let config = GcsSinkConfig {
            key_prefix: Some("{{ tenant }}".into()),
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };
        match config.key_partitioner() {
            Err(err) => assert!(
                err.to_string().contains("no literal string prefix"),
                "unexpected error: {err}"
            ),
            Ok(_) => panic!("expected confinement error"),
        }
    }

    #[test]
    fn confinement_opt_out_allows_unconfined_key_prefix() {
        let config = GcsSinkConfig {
            key_prefix: Some("{{ tenant }}".into()),
            confinement: ConfinementConfig {
                dangerously_allow_unconfined_template_resolution: true,
            },
            ..default_config((None::<FramingConfig>, TextSerializerConfig::default()).into())
        };
        assert!(config.key_partitioner().is_ok());
    }

    #[test]
    fn confinement_blocks_dotdot_escape_at_render() {
        use crate::event::Event;

        let template: Template = "safe/{{ tenant }}/".try_into().unwrap();
        let template = template
            .confine(
                &ConfinementConfig::default(),
                "gcp_cloud_storage",
                "key_prefix",
            )
            .unwrap();
        let mut event = Event::Log(LogEvent::from("x"));
        event
            .as_mut_log()
            .insert(event_path!("tenant"), "../../escape");
        assert!(template.render_string(&event).is_err());
    }
}
