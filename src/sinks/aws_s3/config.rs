use aws_sdk_s3::Client as S3Client;
use tower::ServiceBuilder;
use vector_lib::codecs::BatchEncoder;
#[cfg(feature = "codecs-parquet")]
use vector_lib::codecs::encoding::format::ParquetSerializerConfig;
use vector_lib::codecs::encoding::{BatchSerializerConfig, format::AvroOcfSerializerConfig};
use vector_lib::{
    TimeZone,
    codecs::{
        EncoderKind, TextSerializerConfig,
        encoding::{Framer, FramingConfig},
    },
    configurable::configurable_component,
    sink::VectorSink,
    stream::BatcherSettings,
};

use super::sink::S3RequestOptions;
use crate::{
    aws::{AwsAuthentication, RegionOrEndpoint},
    codecs::{Encoder, EncodingConfigWithFraming, SinkType},
    config::{
        AcknowledgementsConfig, DataType, GenerateConfig, Input, ProxyConfig, SinkConfig,
        SinkContext, ValidatedSink,
    },
    sinks::{
        Healthcheck,
        s3_common::{
            self,
            config::{RetryStrategy, S3Options},
            partitioner::S3KeyPartitioner,
            service::S3Service,
            sink::S3Sink,
        },
        util::{
            BatchConfig, BulkSizeBasedDefaultBatchSettings, Compression, ServiceBuilderExt,
            TowerRequestConfig, timezone_to_offset,
        },
    },
    template::{ConfinedTemplate, ConfinementConfig, Template},
    tls::TlsConfig,
};

/// Batch encodings explicitly supported by the `aws_s3` sink.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(tag = "codec", rename_all = "snake_case")]
#[configurable(metadata(
    docs::enum_tag_description = "The codec to use for batch encoding events."
))]
pub enum S3BatchEncoding {
    /// Encodes events as a complete Avro Object Container File (OCF).
    #[serde(rename = "avro_ocf")]
    AvroOcf(AvroOcfSerializerConfig),

    /// Encodes events in Apache Parquet columnar format.
    #[cfg(feature = "codecs-parquet")]
    Parquet(ParquetSerializerConfig),
}

impl S3BatchEncoding {
    fn serializer_config(&self) -> BatchSerializerConfig {
        match self {
            Self::AvroOcf(config) => BatchSerializerConfig::AvroOcf(config.clone()),
            #[cfg(feature = "codecs-parquet")]
            Self::Parquet(config) => BatchSerializerConfig::Parquet(config.clone()),
        }
    }

    fn input_type(&self) -> DataType {
        self.serializer_config().input_type()
    }

    const fn filename_extension(&self) -> &'static str {
        match self {
            Self::AvroOcf(_) => "avro",
            #[cfg(feature = "codecs-parquet")]
            Self::Parquet(_) => "parquet",
        }
    }
}

/// Configuration for the `aws_s3` sink.
#[configurable_component(sink(
    "aws_s3",
    "Store observability events in the AWS S3 object storage system."
))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct S3SinkConfig {
    /// The S3 bucket name.
    ///
    /// This must not include a leading `s3://` or a trailing `/`.
    #[configurable(metadata(docs::examples = "my-bucket"))]
    pub bucket: String,

    /// A prefix to apply to all object keys.
    ///
    /// Prefixes are useful for partitioning objects, such as by creating an object key that
    /// stores objects under a particular directory. If using a prefix for this purpose, it must end
    /// in `/` to act as a directory path. A trailing `/` is **not** automatically added.
    #[serde(default = "default_key_prefix")]
    #[configurable(metadata(docs::templateable))]
    #[configurable(metadata(docs::examples = "date=%F/hour=%H"))]
    #[configurable(metadata(docs::examples = "year=%Y/month=%m/day=%d"))]
    #[configurable(metadata(docs::examples = "application_id={{ application_id }}/date=%F"))]
    pub key_prefix: String,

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
    #[serde(default = "default_filename_time_format")]
    pub filename_time_format: String,

    /// Whether or not to append a UUID v4 token to the end of the object key.
    ///
    /// The UUID is appended to the timestamp portion of the object key, such that if the object key
    /// generated is `date=2022-07-18/1658176486`, setting this field to `true` results
    /// in an object key that looks like `date=2022-07-18/1658176486-30f6652c-71da-4f9f-800d-a1189c47c547`.
    ///
    /// This ensures there are no name collisions, and can be useful in high-volume workloads where
    /// object keys must be unique.
    #[serde(default = "crate::serde::default_true")]
    #[configurable(metadata(docs::human_name = "Append UUID to Filename"))]
    pub filename_append_uuid: bool,

    /// The filename extension to use in the object key.
    ///
    /// This overrides setting the extension based on the configured `compression`.
    #[configurable(metadata(docs::examples = "json"))]
    pub filename_extension: Option<String>,

    #[serde(flatten)]
    pub options: S3Options,

    #[serde(flatten)]
    pub region: RegionOrEndpoint,

    #[serde(flatten)]
    pub encoding: EncodingConfigWithFraming,

    /// Batch encoding configuration for columnar or file-based formats.
    ///
    /// Supports `avro_ocf` (Avro Object Container File) and `parquet` codecs.
    /// When set, each batch of events is written as a single self-contained file in the
    /// chosen format. The top-level `compression` setting is bypassed for batch formats.
    ///
    /// Avro OCF supports `none`, `snappy`, and `deflate`. Parquet supports `none`,
    /// `snappy`, `gzip`, `zstd`, and `lz4`. Both default to `snappy`.
    #[serde(default)]
    pub batch_encoding: Option<S3BatchEncoding>,

    /// Compression configuration.
    ///
    /// All compression algorithms use the default compression level unless otherwise specified.
    ///
    /// Some cloud storage API clients and browsers handle decompression transparently, so
    /// depending on how they are accessed, files may not always appear to be compressed.
    #[serde(default = "Compression::gzip_default")]
    pub compression: Compression,

    #[serde(default)]
    pub batch: BatchConfig<BulkSizeBasedDefaultBatchSettings>,

    #[serde(default)]
    pub request: TowerRequestConfig,

    pub tls: Option<TlsConfig>,

    #[serde(default)]
    pub auth: AwsAuthentication,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    #[serde(default)]
    pub timezone: Option<TimeZone>,

    /// Specifies which addressing style to use.
    ///
    /// This controls if the bucket name is in the hostname or part of the URL.
    #[serde(default = "crate::serde::default_true")]
    pub force_path_style: bool,

    /// Specifies retry strategy for failed requests.
    ///
    /// By default, the sink only retries attempts it deems possible to retry.
    /// These settings extend the default behavior.
    #[serde(default, skip_serializing_if = "vector_lib::serde::is_default")]
    pub retry_strategy: RetryStrategy,

    #[serde(flatten)]
    pub confinement: ConfinementConfig,
}

pub(super) fn default_key_prefix() -> String {
    "date=%F".to_string()
}

pub(super) fn default_filename_time_format() -> String {
    "%s".to_string()
}

impl GenerateConfig for S3SinkConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self {
            bucket: String::new(),
            key_prefix: default_key_prefix(),
            filename_time_format: default_filename_time_format(),
            filename_append_uuid: true,
            filename_extension: None,
            options: S3Options::default(),
            region: RegionOrEndpoint::default(),
            encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            batch_encoding: None,
            compression: Compression::gzip_default(),
            batch: BatchConfig::default(),
            request: TowerRequestConfig::default(),
            tls: Some(TlsConfig::default()),
            auth: AwsAuthentication::default(),
            acknowledgements: AcknowledgementsConfig::default(),
            timezone: None,
            force_path_style: false,
            retry_strategy: RetryStrategy::default(),
            confinement: ConfinementConfig::default(),
        })
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "aws_s3")]
impl SinkConfig for S3SinkConfig {
    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.confinement)
    }

    fn input(&self) -> Input {
        if let Some(batch_encoding) = &self.batch_encoding {
            return Input::new(batch_encoding.input_type());
        }
        Input::new(self.encoding.config().1.input_type())
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedAwsS3 {
    batch_settings: BatcherSettings,
    key_prefix: ConfinedTemplate,
    ssekms_key_id: Option<ConfinedTemplate>,
}

#[async_trait::async_trait]
impl ValidatedSink for S3SinkConfig {
    type Validated = ValidatedAwsS3;

    fn validate(&self) -> crate::Result<ValidatedAwsS3> {
        self.encoding.validate()?;
        match &self.batch_encoding {
            Some(S3BatchEncoding::AvroOcf(config)) => {
                config.build()?;
            }
            #[cfg(feature = "codecs-parquet")]
            Some(S3BatchEncoding::Parquet(config)) => config.validate()?,
            None => {}
        }
        let batch_settings = self.batch.into_batcher_settings()?;

        let key_prefix = Template::try_from(self.key_prefix.clone())?.confine(
            &self.confinement,
            Self::NAME,
            "key_prefix",
        )?;

        let ssekms_key_id = self
            .options
            .ssekms_key_id
            .as_deref()
            .map(Template::try_from)
            .transpose()?
            .map(|t| t.confine(&self.confinement, Self::NAME, "ssekms_key_id"))
            .transpose()?;

        Ok(ValidatedAwsS3 {
            batch_settings,
            key_prefix,
            ssekms_key_id,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedAwsS3,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let service = self.create_service(&cx.proxy).await?;
        let healthcheck = self.build_healthcheck(service.client());
        let sink = self.build_processor(service, &cx, validated)?;
        Ok((sink, healthcheck))
    }
}

impl S3SinkConfig {
    /// Builds the S3 event processor.
    ///
    /// # Errors
    /// Returns an error if the configured framing or serializer cannot be built.
    pub fn build_processor(
        &self,
        service: S3Service,
        cx: &SinkContext,
        validated: &ValidatedAwsS3,
    ) -> crate::Result<VectorSink> {
        // Build our S3 client/service, which is what we'll ultimately feed
        // requests into in order to ship files to S3.  We build this here in
        // order to configure the client/service with retries, concurrency
        // limits, rate limits, and whatever else the client should have.
        let request_limits = self.request.into_settings();
        let retry_strategy = self.retry_strategy.clone();
        let service = ServiceBuilder::new()
            .settings(request_limits, retry_strategy)
            .service(service);

        let offset = self
            .timezone
            .or(cx.globals.timezone)
            .and_then(timezone_to_offset);

        // Configure our partitioning/batching.
        let batch_settings = validated.batch_settings;

        let key_prefix = validated.key_prefix.clone().with_tz_offset(offset);
        let ssekms_key_id = validated
            .ssekms_key_id
            .clone()
            .map(|t| t.with_tz_offset(offset));

        let partitioner = S3KeyPartitioner::new(key_prefix, ssekms_key_id, None);

        let transformer = self.encoding.transformer();

        // When batch_encoding is configured (e.g., AvroOcf, Parquet), use batch mode
        // with internal structure and appropriate file extension.
        if let Some(batch_config) = &self.batch_encoding {
            let batch_serializer = batch_config.serializer_config().build_batch_serializer()?;
            let batch_encoder = BatchEncoder::new(batch_serializer);

            // Auto-detect Content-Type from batch format. Users can still
            // override via `options.content_type`; we only set it when unset.
            let mut api_options = self.options.clone();
            if api_options.content_type.is_none() {
                api_options.content_type = batch_encoder.content_type().map(str::to_string);
            }

            let encoder = EncoderKind::Batch(batch_encoder);

            // Auto-detect file extension from the explicitly supported S3 batch format.
            let filename_extension = self
                .filename_extension
                .clone()
                .or_else(|| Some(batch_config.filename_extension().to_owned()));

            if self.compression != Compression::None {
                warn!("Top level compression setting ignored when batch_encoding is set.");
            }

            let request_options = S3RequestOptions {
                bucket: self.bucket.clone(),
                api_options,
                filename_extension,
                filename_time_format: self.filename_time_format.clone(),
                filename_append_uuid: self.filename_append_uuid,
                encoder: (transformer, encoder),
                // Batch formats handle their own compression internally
                compression: Compression::None,
                filename_tz_offset: offset,
            };

            let sink = S3Sink::new(service, request_options, partitioner, batch_settings);
            return Ok(VectorSink::from_event_streamsink(sink));
        }

        let (framer, serializer) = self.encoding.build(SinkType::MessageBased)?;
        let encoder = EncoderKind::Framed(Box::new(Encoder::<Framer>::new(framer, serializer)));

        let request_options = S3RequestOptions {
            bucket: self.bucket.clone(),
            api_options: self.options.clone(),
            filename_extension: self.filename_extension.clone(),
            filename_time_format: self.filename_time_format.clone(),
            filename_append_uuid: self.filename_append_uuid,
            encoder: (transformer, encoder),
            compression: self.compression,
            filename_tz_offset: offset,
        };

        let sink = S3Sink::new(service, request_options, partitioner, batch_settings);

        Ok(VectorSink::from_event_streamsink(sink))
    }

    /// Builds the future that checks access to the configured bucket.
    pub fn build_healthcheck(&self, client: S3Client) -> Healthcheck {
        s3_common::config::build_healthcheck(self.bucket.clone(), client)
    }

    /// Creates the S3 service.
    ///
    /// # Errors
    /// Returns an error if region resolution, authentication, or HTTP client configuration fails.
    pub async fn create_service(&self, proxy: &ProxyConfig) -> crate::Result<S3Service> {
        s3_common::config::create_service(
            &self.region,
            &self.auth,
            proxy,
            self.tls.as_ref(),
            self.force_path_style,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "codecs-parquet")]
    use vector_lib::codecs::{
        TextSerializerConfig,
        encoding::{
            BatchSerializerConfig, FramingConfig,
            format::{ParquetCompression, ParquetSchemaMode, ParquetSerializerConfig},
        },
    };
    use vector_lib::event::LogEvent;
    use vrl::event_path;

    use super::S3SinkConfig;
    #[cfg(feature = "codecs-parquet")]
    use crate::{
        aws::AwsAuthentication,
        config::AcknowledgementsConfig,
        sinks::{
            s3_common::config::{RetryStrategy, S3Options},
            util::{
                BatchConfig, BulkSizeBasedDefaultBatchSettings, Compression, TowerRequestConfig,
            },
        },
    };
    use crate::{
        config::ValidatedSink,
        event::Event,
        template::{ConfinementConfig, Template},
    };

    #[test]
    fn prepares_valid_config() {
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
        "})
        .unwrap();

        let validated = config.validate().expect("preparation should succeed");
        assert_eq!(validated.key_prefix.to_string(), "date=%F");
        assert!(validated.ssekms_key_id.is_none());
    }

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<S3SinkConfig>();
    }

    /// Correct TOML shape: `batch_encoding.codec = "parquet"` with `schema_mode = "auto_infer"`.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_batch_encoding_correct_toml_shape() {
        use vector_lib::codecs::encoding::format::{ParquetCompression, ParquetSchemaMode};
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              schema_mode: auto_infer
              codec: parquet
              compression:
                algorithm: snappy
            "})
        .expect("correct batch_encoding shape should parse");

        let batch_enc = config
            .batch_encoding
            .expect("batch_encoding should be Some");
        let super::S3BatchEncoding::Parquet(ref p) = batch_enc else {
            panic!("expected Parquet batch encoding");
        };
        assert_eq!(p.schema_mode, ParquetSchemaMode::AutoInfer);
        assert_eq!(p.compression, ParquetCompression::Snappy);
    }

    /// Content-Type must be auto-detected as `application/vnd.apache.parquet`
    /// when `batch_encoding` is set and `content_type` is not explicitly provided.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_content_type_auto_detected() {
        let parquet_config = ParquetSerializerConfig {
            schema_mode: ParquetSchemaMode::AutoInfer,
            compression: ParquetCompression::Snappy,
            ..Default::default()
        };

        let config = S3SinkConfig {
            bucket: "test".to_string(),
            key_prefix: super::default_key_prefix(),
            filename_time_format: super::default_filename_time_format(),
            filename_append_uuid: true,
            filename_extension: None,
            options: S3Options::default(),
            region: crate::aws::RegionOrEndpoint::with_both("us-east-1", "http://localhost:4566"),
            encoding: (None::<FramingConfig>, TextSerializerConfig::default()).into(),
            batch_encoding: Some(super::S3BatchEncoding::Parquet(parquet_config)),
            compression: Compression::None,
            batch: BatchConfig::<BulkSizeBasedDefaultBatchSettings>::default(),
            request: TowerRequestConfig::default(),
            tls: None,
            auth: AwsAuthentication::default(),
            acknowledgements: AcknowledgementsConfig::default(),
            timezone: None,
            force_path_style: true,
            retry_strategy: RetryStrategy::default(),
            confinement: ConfinementConfig::default(),
        };

        let super::S3BatchEncoding::Parquet(p) = config.batch_encoding.as_ref().unwrap() else {
            panic!("expected Parquet batch encoding");
        };
        let batch_config = BatchSerializerConfig::Parquet(p.clone());
        let batch_serializer = batch_config.build_batch_serializer().unwrap();
        let batch_encoder = vector_lib::codecs::BatchEncoder::new(batch_serializer);

        let mut api_options = config.options.clone();
        if api_options.content_type.is_none() {
            api_options.content_type = batch_encoder.content_type().map(str::to_string);
        }

        assert_eq!(
            api_options.content_type.as_deref(),
            Some("application/vnd.apache.parquet"),
            "Content-Type must be auto-detected for Parquet"
        );
    }

    /// When user explicitly sets `content_type`, the auto-detection must not override it.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_content_type_user_override_preserved() {
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r#"
            bucket: test-bucket
            compression: none
            content_type: "application/octet-stream"
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
              schema_mode: auto_infer
              compression:
                algorithm: gzip
                level: 9
            "#})
        .unwrap();

        let super::S3BatchEncoding::Parquet(p) = config.batch_encoding.as_ref().unwrap() else {
            panic!("expected Parquet batch encoding");
        };
        let batch_config = vector_lib::codecs::encoding::BatchSerializerConfig::Parquet(p.clone());
        let batch_serializer = batch_config.build_batch_serializer().unwrap();
        let batch_encoder = vector_lib::codecs::BatchEncoder::new(batch_serializer);

        let mut api_options = config.options.clone();
        if api_options.content_type.is_none() {
            api_options.content_type = batch_encoder.content_type().map(str::to_string);
        }

        assert_eq!(
            api_options.content_type.as_deref(),
            Some("application/octet-stream"),
            "User-specified Content-Type must not be overridden"
        );
    }

    /// Codecs other than `parquet` must be rejected at parse time, since
    /// `S3BatchEncoding` only exposes the `parquet` variant.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_batch_encoding_rejects_unsupported_codec() {
        let err = serde_yaml::from_str::<S3SinkConfig>(
            r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: arrow_stream
            ",
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("arrow_stream"),
            "expected error to mention the offending codec, got: {err}"
        );
    }

    /// Explicit `filename_extension` overrides the `.parquet` default.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_filename_extension_user_override() {
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            filename_extension: pq
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
              schema_mode: auto_infer
            "})
        .unwrap();

        assert_eq!(config.filename_extension.as_deref(), Some("pq"));
    }

    /// `schema_mode` defaults to `relaxed` when not specified.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_schema_mode_defaults_to_relaxed() {
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
            "})
        .unwrap();

        let super::S3BatchEncoding::Parquet(p) = config.batch_encoding.unwrap() else {
            panic!("expected Parquet batch encoding");
        };
        assert_eq!(p.schema_mode, ParquetSchemaMode::Relaxed);
    }

    #[test]
    fn avro_ocf_batch_encoding_correct_toml_shape() {
        let config: S3SinkConfig = toml::from_str(
            r#"
            bucket = "test-bucket"
            compression = "none"

            [encoding]
            codec = "text"

            [batch_encoding]
            codec = "avro_ocf"
            schema = '{"type":"record","name":"test","fields":[{"name":"message","type":"string"}]}'
            "#,
        )
        .expect("avro_ocf batch_encoding shape should parse");

        assert!(
            matches!(
                config.batch_encoding,
                Some(super::S3BatchEncoding::AvroOcf(_))
            ),
            "expected AvroOcf variant"
        );
    }

    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_validation_does_not_read_schema_file() {
        let mut config: S3SinkConfig = toml::from_str(
            r#"
            bucket = "test-bucket"
            [encoding]
            codec = "text"
            [batch_encoding]
            codec = "parquet"
            schema_file = "deployment-schema.parquet"
            "#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let Some(super::S3BatchEncoding::Parquet(parquet)) = &mut config.batch_encoding else {
            panic!("expected Parquet batch encoding");
        };
        parquet.schema_file = Some(dir.path().join("deployment-schema.parquet"));
        assert!(config.validate().is_ok());

        let Some(super::S3BatchEncoding::Parquet(parquet)) = &mut config.batch_encoding else {
            panic!("expected Parquet batch encoding");
        };
        parquet.compression = ParquetCompression::Deflate;
        assert!(config.validate().is_err());
    }

    #[test]
    fn avro_ocf_config_validation_checks_active_batch_encoder() {
        let mut config: S3SinkConfig = toml::from_str(
            r#"
            bucket = "test-bucket"
            [encoding]
            codec = "text"
            [batch_encoding]
            codec = "avro_ocf"
            schema = "invalid schema"
        "#,
        )
        .unwrap();
        assert!(config.validate().is_err());

        let Some(super::S3BatchEncoding::AvroOcf(avro)) = &mut config.batch_encoding else {
            panic!("expected Avro OCF encoding");
        };
        avro.avro.schema = r#"{"type":"record","name":"test","fields":[]}"#.into();
        avro.compression =
            vector_lib::codecs::encoding::format::AvroOcfCompression::Gzip { level: 1 };
        assert!(config.validate().is_err());
    }

    #[test]
    fn avro_ocf_batch_encoding_parses_compression() {
        use crate::sinks::util::Compression;
        use vector_lib::codecs::encoding::format::AvroOcfCompression;

        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r#"
            bucket: test-bucket
            compression: gzip
            encoding:
              codec: text
            batch_encoding:
              codec: avro_ocf
              schema: '{"type":"record","name":"test","fields":[{"name":"message","type":"string"}]}'
              compression:
                algorithm: deflate
            "#})
        .expect("Avro OCF compression configuration should parse");

        let Some(super::S3BatchEncoding::AvroOcf(avro)) = config.batch_encoding else {
            panic!("expected Avro OCF batch encoding");
        };
        assert_eq!(avro.compression, AvroOcfCompression::Deflate);
        assert!(matches!(config.compression, Compression::Gzip(_)));
    }

    #[cfg(feature = "codecs-arrow")]
    #[test]
    fn s3_batch_encoding_rejects_arrow_stream() {
        let error = serde_yaml::from_str::<S3SinkConfig>(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: arrow_stream
            "})
        .expect_err("S3 must reject unsupported Arrow Stream batch encoding");

        assert!(
            error.to_string().contains("arrow_stream"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn avro_ocf_filename_extension_defaults_to_avro() {
        let config: S3SinkConfig = toml::from_str(
            r#"
            bucket = "test-bucket"
            compression = "none"

            [encoding]
            codec = "text"

            [batch_encoding]
            codec = "avro_ocf"
            schema = '{"type":"record","name":"test","fields":[{"name":"message","type":"string"}]}'
            "#,
        )
        .unwrap();

        assert!(
            config.filename_extension.is_none(),
            "fixture must not set filename_extension"
        );

        let batch_config = config.batch_encoding.as_ref().unwrap();
        let extension = config
            .filename_extension
            .clone()
            .or_else(|| Some(batch_config.filename_extension().to_owned()));

        assert_eq!(extension.as_deref(), Some("avro"));
    }

    /// Explicit `schema_mode = "strict"` is correctly parsed.
    #[cfg(feature = "codecs-parquet")]
    #[test]
    fn parquet_schema_mode_strict_parsed() {
        let config: S3SinkConfig = serde_yaml::from_str(indoc::indoc! {r"
            bucket: test-bucket
            compression: none
            encoding:
              codec: text
            batch_encoding:
              codec: parquet
              schema_mode: strict
              schema_file: tmp/something.schema
            "})
        .unwrap();

        let super::S3BatchEncoding::Parquet(p) = config.batch_encoding.unwrap() else {
            panic!("expected Parquet batch encoding");
        };
        assert_eq!(p.schema_mode, ParquetSchemaMode::Strict);
    }

    #[test]
    fn confinement_rejects_unconfined_key_prefix() {
        let template: Template = "{{ tenant }}".try_into().unwrap();
        let err = template
            .confine(&ConfinementConfig::default(), "aws_s3", "key_prefix")
            .unwrap_err();
        assert!(
            err.to_string().contains("no literal string prefix"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn confinement_opt_out_allows_unconfined_key_prefix() {
        let cfg = ConfinementConfig {
            dangerously_allow_unconfined_template_resolution: true,
        };
        let template: Template = "{{ tenant }}".try_into().unwrap();
        assert!(template.confine(&cfg, "aws_s3", "key_prefix").is_ok());
    }

    #[test]
    fn confinement_blocks_dotdot_escape_at_render() {
        let template: Template = "safe/{{ tenant }}/".try_into().unwrap();
        let template = template
            .confine(&ConfinementConfig::default(), "aws_s3", "key_prefix")
            .unwrap();
        let mut event = Event::Log(LogEvent::from("x"));
        event
            .as_mut_log()
            .insert(event_path!("tenant"), "../../escape");
        assert!(template.render_string(&event).is_err());
    }
}
