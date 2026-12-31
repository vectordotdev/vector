use std::{convert::TryInto, sync::Arc};

use async_compression::tokio::bufread;
use aws_sdk_s3::types::RequestPayer;
use aws_smithy_types::byte_stream::ByteStream;
use futures::{TryStreamExt, stream, stream::StreamExt};
use snafu::Snafu;
use tokio_util::io::StreamReader;
use vector_common::compression::gzip_multiple_decoder;
use vector_lib::{
    codecs::{
        NewlineDelimitedDecoderConfig,
        decoding::{
            DeserializerConfig, FramingConfig, NewlineDelimitedDecoderOptions, OversizedAction,
        },
    },
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    lookup::owned_value_path,
};
use vrl::value::{Kind, kind::Collection};

use super::util::MultilineConfig;
use crate::{
    aws::{
        AwsTimeout, RegionOrEndpoint, auth::AwsAuthentication, create_client,
        create_client_and_region,
    },
    codecs::DecodingConfig,
    common::{s3::S3ClientBuilder, sqs::SqsClientBuilder},
    config::{ProxyConfig, SourceConfig, SourceContext, SourceOutput},
    line_agg,
    serde::default_decoding,
    tls::TlsConfig,
};

mod notification;
pub mod sqs;

pub use notification::{
    NotificationBatch, NotificationBatches, NotificationParser, S3ObjectReference,
};

pub(super) const BUCKET: &str = "bucket";
pub(super) const OBJECT: &str = "object";
pub(super) const REGION: &str = "region";
pub(super) const TIMESTAMP: &str = "timestamp";
pub(super) const METADATA: &str = "metadata";

/// Compression scheme for objects retrieved from S3.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    /// Automatically attempt to determine the compression scheme.
    ///
    /// The compression scheme of the object is determined from its `Content-Encoding` and
    /// `Content-Type` metadata, as well as the key suffix (for example, `.gz`).
    ///
    /// It is set to `none` if the compression scheme cannot be determined.
    #[default]
    Auto,

    /// Uncompressed.
    None,

    /// GZIP.
    Gzip,

    /// ZSTD.
    Zstd,
}

/// Payer for requests to Amazon S3.
#[configurable_component]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum S3RequestPayer {
    /// The requester accepts the S3 request and data transfer charges.
    Requester,
}

impl From<S3RequestPayer> for RequestPayer {
    fn from(request_payer: S3RequestPayer) -> Self {
        match request_payer {
            S3RequestPayer::Requester => Self::Requester,
        }
    }
}

/// Strategies for consuming objects from AWS S3.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default)]
#[serde(rename_all = "lowercase")]
enum Strategy {
    /// Consumes objects by processing bucket notification events sent to an [AWS SQS queue][aws_sqs].
    ///
    /// [aws_sqs]: https://aws.amazon.com/sqs/
    #[default]
    Sqs,
}

/// Configuration for the `aws_s3` source.
// TODO: The `Default` impl here makes the configuration schema output look pretty weird, especially because all the
// usage of optionals means we're spewing out a ton of `"foo": null` stuff in the default value, and that's not helpful
// when there's required fields.
//
// Maybe showing defaults at all, when there are required properties, doesn't actually make sense? :thinkies:
#[configurable_component(source("aws_s3", "Collect logs from AWS S3."))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(default, deny_unknown_fields)]
pub struct AwsS3Config {
    #[serde(flatten)]
    region: RegionOrEndpoint,

    /// The compression scheme used for decompressing objects retrieved from S3.
    compression: Compression,

    /// The strategy to use to consume objects from S3.
    #[configurable(metadata(docs::hidden))]
    strategy: Strategy,

    /// Configuration options for SQS.
    sqs: Option<sqs::Config>,

    /// The ARN of an [IAM role][iam_role] to assume at startup.
    ///
    /// [iam_role]: https://docs.aws.amazon.com/IAM/latest/UserGuide/id_roles.html
    #[configurable(deprecated)]
    #[configurable(metadata(docs::hidden))]
    assume_role: Option<String>,

    #[serde(default)]
    auth: AwsAuthentication,

    /// Multiline aggregation configuration.
    ///
    /// If not specified, multiline aggregation is disabled.
    multiline: Option<MultilineConfig>,

    tls_options: Option<TlsConfig>,

    // Client timeout configuration for S3 operations, such as `GetObject`. The AWS SDK's
    // defaults apply to any that are unset. These only cover the request up to the response headers;
    // stalls while downloading an object body are handled by the AWS SDK's stalled stream
    // protection. Not an `Option`: serde discards errors from a flattened `Option`, which
    // would silently accept invalid values.
    #[serde(default)]
    #[serde(flatten)]
    timeout: AwsTimeout,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,

    #[serde(default = "default_framing")]
    #[derivative(Default(value = "default_framing()"))]
    pub framing: FramingConfig,

    #[serde(default = "default_decoding")]
    #[derivative(Default(value = "default_decoding()"))]
    pub decoding: DeserializerConfig,

    /// Enables retrieving objects from [S3 Requester Pays buckets][requester_pays].
    ///
    /// Set this to `requester` to acknowledge that the AWS account associated with Vector's
    /// configured credentials accepts the request and data transfer charges.
    ///
    /// When unset, Vector does not specify a request payer.
    ///
    /// [requester_pays]: https://docs.aws.amazon.com/AmazonS3/latest/userguide/RequesterPaysBuckets.html
    #[configurable(metadata(docs::advanced))]
    request_payer: Option<S3RequestPayer>,

    /// Specifies which addressing style to use.
    ///
    /// This controls whether the bucket name is in the hostname, or part of the URL.
    #[serde(default = "default_true")]
    #[derivative(Default(value = "default_true()"))]
    pub force_path_style: bool,
}

const fn default_framing() -> FramingConfig {
    // This is used for backwards compatibility. It used to be the only (hardcoded) option.
    FramingConfig::NewlineDelimited(NewlineDelimitedDecoderConfig {
        newline_delimited: NewlineDelimitedDecoderOptions {
            max_length: None,
            oversized_action: OversizedAction::Drop,
        },
    })
}

const fn default_true() -> bool {
    true
}

impl_generate_config_from_default!(AwsS3Config);

#[async_trait::async_trait]
#[typetag::serde(name = "aws_s3")]
impl SourceConfig for AwsS3Config {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        Box::pin(self.build_source(cx, None)).await
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let mut schema_definition = self
            .decoding
            .schema_definition(log_namespace)
            .with_source_metadata(
                Self::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(BUCKET))),
                &owned_value_path!(BUCKET),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(OBJECT))),
                &owned_value_path!(OBJECT),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                Some(LegacyKey::Overwrite(owned_value_path!(REGION))),
                &owned_value_path!(REGION),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                Self::NAME,
                None,
                &owned_value_path!(TIMESTAMP),
                Kind::timestamp(),
                Some(TIMESTAMP),
            )
            .with_standard_vector_source_metadata()
            // for metadata that is added to the events dynamically from the metadata
            .with_source_metadata(
                Self::NAME,
                None,
                &owned_value_path!(METADATA),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            );

        // for metadata that is added to the events dynamically from the metadata
        if log_namespace == LogNamespace::Legacy {
            schema_definition = schema_definition.unknown_fields(Kind::bytes());
        }

        vec![SourceOutput::new_maybe_logs(
            self.decoding.output_type(),
            schema_definition,
        )]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

impl AwsS3Config {
    async fn create_s3_client(&self, proxy: &ProxyConfig) -> crate::Result<aws_sdk_s3::Client> {
        create_client::<S3ClientBuilder>(
            &S3ClientBuilder {
                force_path_style: Some(self.force_path_style),
            },
            &self.auth,
            self.region.region(),
            self.region.endpoint(),
            proxy,
            self.tls_options.as_ref(),
            Some(&self.timeout),
        )
        .await
    }

    /// Build the S3 source with a custom notification parser.
    ///
    /// Only notification parsing and the `source_type` stamped on events change.
    /// Downloads, SQS handling, output schemas, and other `aws_s3` metadata stay the same.
    ///
    /// # Errors
    /// Returns an error if configuration is invalid or AWS client setup fails.
    pub async fn build_with_notification_parser(
        &self,
        cx: SourceContext,
        parser: Arc<dyn NotificationParser>,
        source_type: &'static str,
    ) -> crate::Result<super::Source> {
        Box::pin(self.build_source(cx, Some((parser, source_type)))).await
    }

    async fn build_source(
        &self,
        cx: SourceContext,
        parser: Option<(Arc<dyn NotificationParser>, &'static str)>,
    ) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        let multiline_config = self.multiline.as_ref().map(TryInto::try_into).transpose()?;
        match self.strategy {
            Strategy::Sqs => {
                let ingestor = self
                    .create_sqs_ingestor(multiline_config, &cx.proxy, log_namespace)
                    .await?;
                let ingestor = match parser {
                    Some((parser, source_type)) => {
                        ingestor.with_notification_parser(parser, source_type)
                    }
                    None => ingestor,
                };
                Ok(crate::sources::opaque_source(
                    ingestor.run(cx, log_namespace),
                ))
            }
        }
    }

    async fn create_sqs_ingestor(
        &self,
        multiline: Option<line_agg::Config>,
        proxy: &ProxyConfig,
        log_namespace: LogNamespace,
    ) -> crate::Result<sqs::Ingestor> {
        let region = self.region.region();
        let endpoint = self.region.endpoint();

        let s3_client = self.create_s3_client(proxy).await?;

        let decoder =
            DecodingConfig::new(self.framing.clone(), self.decoding.clone(), log_namespace)
                .build()?;

        match self.sqs {
            Some(ref sqs) => {
                // Use SQS-specific auth if provided, otherwise fall back to main auth
                let sqs_auth = sqs.auth.as_ref().unwrap_or(&self.auth);

                let (sqs_client, region) = create_client_and_region::<SqsClientBuilder>(
                    &SqsClientBuilder {},
                    sqs_auth,
                    region.clone(),
                    sqs.endpoint_or(endpoint),
                    proxy,
                    sqs.tls_options.as_ref(),
                    sqs.timeout.as_ref(),
                )
                .await?;

                let ingestor = sqs::Ingestor::new(
                    region,
                    sqs_client,
                    s3_client,
                    sqs.clone(),
                    sqs::S3Options {
                        compression: self.compression,
                        request_payer: self.request_payer,
                    },
                    multiline,
                    decoder,
                )?;

                Ok(ingestor)
            }
            None => Err(CreateSqsIngestorError::ConfigMissing {}.into()),
        }
    }
}

#[derive(Debug, Snafu)]
enum CreateSqsIngestorError {
    #[snafu(display("Configuration for `sqs` required when strategy=sqs"))]
    ConfigMissing,
}

/// None if body is empty
async fn s3_object_decoder(
    compression: Compression,
    key: &str,
    content_encoding: Option<&str>,
    content_type: Option<&str>,
    mut body: ByteStream,
) -> Box<dyn tokio::io::AsyncRead + Send + Unpin> {
    use Compression::{Auto, Gzip, None, Zstd};

    let Some(first) = body.next().await else {
        return Box::new(tokio::io::empty());
    };

    let r = tokio::io::BufReader::new(StreamReader::new(
        stream::iter(Some(first))
            .chain(Box::pin(async_stream::stream! {
                while let Some(next) = body.next().await {
                    yield next;
                }
            }))
            .map_err(std::io::Error::other),
    ));

    let compression = match compression {
        Auto => determine_compression(content_encoding, content_type, key).unwrap_or(None),
        _ => compression,
    };

    match compression {
        Auto => unreachable!(), // is mapped above
        None => Box::new(r),
        Gzip => Box::new(gzip_multiple_decoder(r)),
        Zstd => Box::new({
            let mut decoder = bufread::ZstdDecoder::new(r);
            decoder.multiple_members(true);
            decoder
        }),
    }
}

// try to determine the compression given the:
// * content-encoding
// * content-type
// * key name (for file extension)
//
// It will use this information in this order
fn determine_compression(
    content_encoding: Option<&str>,
    content_type: Option<&str>,
    key: &str,
) -> Option<Compression> {
    content_encoding
        .and_then(content_encoding_to_compression)
        .or_else(|| content_type.and_then(content_type_to_compression))
        .or_else(|| object_key_to_compression(key))
}

fn content_encoding_to_compression(content_encoding: &str) -> Option<Compression> {
    match content_encoding {
        "gzip" => Some(Compression::Gzip),
        "zstd" => Some(Compression::Zstd),
        _ => None,
    }
}

fn content_type_to_compression(content_type: &str) -> Option<Compression> {
    match content_type {
        "application/gzip" | "application/x-gzip" => Some(Compression::Gzip),
        "application/zstd" => Some(Compression::Zstd),
        _ => None,
    }
}

fn object_key_to_compression(key: &str) -> Option<Compression> {
    use Compression::{Gzip, Zstd};

    let extension = std::path::Path::new(key)
        .extension()
        .and_then(std::ffi::OsStr::to_str);

    extension.and_then(|extension| match extension {
        "gz" => Some(Gzip),
        "zst" => Some(Zstd),
        _ => Option::None,
    })
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use aws_smithy_types::timeout::TimeoutConfig;
    use tokio::io::AsyncReadExt;

    use super::*;

    #[test]
    fn request_payer_config() {
        let config: AwsS3Config = serde_yaml::from_str("{}").unwrap();
        assert_eq!(config.request_payer, None);

        let config: AwsS3Config = serde_yaml::from_str("request_payer: requester").unwrap();
        assert_eq!(config.request_payer, Some(S3RequestPayer::Requester));

        assert!(serde_yaml::from_str::<AwsS3Config>("request_payer: bucket_owner").is_err());
    }

    #[test]
    fn s3_timeout_config() {
        let config: AwsS3Config = serde_yaml::from_str("{}").unwrap();
        assert_eq!(config.timeout.connect_timeout(), None);
        assert_eq!(config.timeout.read_timeout(), None);
        assert_eq!(config.timeout.operation_timeout(), None);

        let config: AwsS3Config = serde_yaml::from_str(indoc::indoc! {r"
            region: us-east-1
            connect_timeout_seconds: 5
            read_timeout_seconds: 30
            operation_timeout_seconds: 60
            sqs:
              queue_url: https://sqs.us-east-1.amazonaws.com/123456789012/queue
              connect_timeout_seconds: 1
              read_timeout_seconds: 2
              operation_timeout_seconds: 3
        "})
        .unwrap();

        let s3 = config.timeout;
        assert_eq!(s3.connect_timeout(), Some(5));
        assert_eq!(s3.read_timeout(), Some(30));
        assert_eq!(s3.operation_timeout(), Some(60));

        let sqs = config
            .sqs
            .unwrap()
            .timeout
            .expect("sqs timeout should be set");
        assert_eq!(sqs.connect_timeout(), Some(1));
        assert_eq!(sqs.read_timeout(), Some(2));
        assert_eq!(sqs.operation_timeout(), Some(3));

        // Unknown top-level keys are still rejected alongside the flattened fields.
        assert!(serde_yaml::from_str::<AwsS3Config>("read_timeout_secs: 30").is_err());

        // Invalid values are rejected rather than silently dropped.
        assert!(serde_yaml::from_str::<AwsS3Config>("read_timeout_seconds: -1").is_err());
        assert!(serde_yaml::from_str::<AwsS3Config>("connect_timeout_seconds: soon").is_err());
    }

    #[tokio::test]
    async fn s3_client_keeps_sdk_default_timeouts_when_unset() {
        let config: AwsS3Config = serde_yaml::from_str(indoc::indoc! {r"
            region: us-east-1
            auth:
              access_key_id: AKIAIOSFODNN7EXAMPLE
              secret_access_key: wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
        "})
        .unwrap();
        let client = config
            .create_s3_client(&ProxyConfig::default())
            .await
            .unwrap();
        // The SDK treats an empty timeout configuration as disabled, so there must be none at
        // all for its defaults (such as its connect timeout) to apply.
        assert!(client.config().timeout_config().is_none());

        let config: AwsS3Config = serde_yaml::from_str(indoc::indoc! {r"
            region: us-east-1
            read_timeout_seconds: 30
            auth:
              access_key_id: AKIAIOSFODNN7EXAMPLE
              secret_access_key: wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
        "})
        .unwrap();
        let client = config
            .create_s3_client(&ProxyConfig::default())
            .await
            .unwrap();
        // `TimeoutConfig` equality distinguishes unset timeouts, which fall back to the SDK's
        // defaults, from explicitly disabled ones.
        assert_eq!(
            client.config().timeout_config(),
            Some(
                &TimeoutConfig::builder()
                    .read_timeout(Duration::from_secs(30))
                    .build()
            )
        );
    }

    /// Starts a TCP server that accepts connections but never responds, and returns its
    /// endpoint. Accepted sockets are kept open for the lifetime of the task.
    async fn unresponsive_endpoint() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                sockets.push(socket);
            }
        });
        format!("http://{addr}")
    }

    async fn get_object_against_unresponsive_endpoint(
        timeouts: &str,
        wait: Duration,
    ) -> Result<
        Result<
            aws_sdk_s3::operation::get_object::GetObjectOutput,
            aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::get_object::GetObjectError>,
        >,
        tokio::time::error::Elapsed,
    > {
        let endpoint = unresponsive_endpoint().await;
        let config: AwsS3Config = serde_yaml::from_str(&format!(
            indoc::indoc! {r"
                region: us-east-1
                endpoint: {}
                force_path_style: true
                auth:
                  access_key_id: AKIAIOSFODNN7EXAMPLE
                  secret_access_key: wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
                {}
            "},
            endpoint, timeouts
        ))
        .unwrap();

        let client = config
            .create_s3_client(&ProxyConfig::default())
            .await
            .unwrap();

        tokio::time::timeout(wait, client.get_object().bucket("bucket").key("key").send()).await
    }

    #[tokio::test]
    async fn s3_client_read_timeout_against_unresponsive_endpoint() {
        let started = std::time::Instant::now();
        let result = Box::pin(get_object_against_unresponsive_endpoint(
            "read_timeout_seconds: 1",
            Duration::from_secs(10),
        ))
        .await
        .expect("GetObject should fail via the read timeout, not hang");
        let err = result.expect_err("GetObject should fail");
        let aws_sdk_s3::error::SdkError::DispatchFailure(dispatch) = &err else {
            panic!("expected a dispatch failure, got {err:?}");
        };
        assert!(dispatch.is_timeout(), "expected a timeout, got {err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn s3_client_operation_timeout_against_unresponsive_endpoint() {
        let started = std::time::Instant::now();
        let result = Box::pin(get_object_against_unresponsive_endpoint(
            "operation_timeout_seconds: 1",
            Duration::from_secs(10),
        ))
        .await
        .expect("GetObject should fail via the operation timeout, not hang");
        let err = result.expect_err("GetObject should fail");
        assert!(
            matches!(err, aws_sdk_s3::error::SdkError::TimeoutError(_)),
            "expected an operation timeout, got {err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn s3_client_without_timeout_hangs_against_unresponsive_endpoint() {
        // Documents the default (and previous) behavior: without a timeout the request
        // waits on the unresponsive peer indefinitely.
        assert!(
            Box::pin(get_object_against_unresponsive_endpoint(
                "",
                Duration::from_secs(3)
            ))
            .await
            .is_err(),
            "GetObject without a timeout should still be pending"
        );
    }

    #[test]
    fn request_payer_converts_to_aws_sdk_type() {
        assert_eq!(
            RequestPayer::from(S3RequestPayer::Requester),
            RequestPayer::Requester
        );
    }

    #[test]
    fn determine_compression() {
        use super::Compression;

        let cases = vec![
            ("out.log", Some("gzip"), None, Some(Compression::Gzip)),
            (
                "out.log",
                None,
                Some("application/gzip"),
                Some(Compression::Gzip),
            ),
            ("out.log.gz", None, None, Some(Compression::Gzip)),
            ("out.txt", None, None, None),
        ];
        for case in cases {
            let (key, content_encoding, content_type, expected) = case;
            assert_eq!(
                super::determine_compression(content_encoding, content_type, key),
                expected,
                "key={key:?} content_encoding={content_encoding:?} content_type={content_type:?}",
            );
        }
    }

    #[tokio::test]
    async fn decode_empty_message_gzip() {
        let key = uuid::Uuid::new_v4().to_string();

        let mut data = Vec::new();
        s3_object_decoder(
            Compression::Auto,
            &key,
            Some("gzip"),
            None,
            ByteStream::default(),
        )
        .await
        .read_to_end(&mut data)
        .await
        .unwrap();

        assert_eq!(data, [] as [u8; 0]);
    }
}

#[cfg(feature = "aws-s3-integration-tests")]
#[cfg(test)]
mod integration_tests {
    use std::{
        any::Any,
        collections::HashMap,
        fs::File,
        io::{self, BufRead},
        path::Path,
        time::Duration,
    };

    use aws_sdk_s3::Client as S3Client;
    use aws_sdk_sqs::{Client as SqsClient, types::QueueAttributeName};
    use similar_asserts::assert_eq;
    use vector_lib::{
        codecs::{JsonDeserializerConfig, decoding::DeserializerConfig},
        lookup::path,
    };
    use vrl::value::Value;

    use super::*;
    use crate::{
        SourceSender,
        aws::{AwsAuthentication, RegionOrEndpoint, create_client},
        common::sqs::SqsClientBuilder,
        config::{ProxyConfig, SourceConfig, SourceContext},
        event::EventStatus::{self, *},
        line_agg,
        sources::{
            aws_s3::{S3ClientBuilder, sqs::S3Event},
            util::MultilineConfig,
        },
        test_util::{
            collect_n,
            components::{SOURCE_TAGS, assert_source_compliance},
            lines_from_gzip_file, random_lines, trace_init,
        },
    };

    fn lines_from_plaintext<P: AsRef<Path>>(path: P) -> Vec<String> {
        let file = io::BufReader::new(File::open(path).unwrap());
        file.lines().map(|x| x.unwrap()).collect()
    }

    #[tokio::test]
    async fn s3_process_message() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_json_message() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        let json_logs: Vec<String> = logs
            .iter()
            .map(|msg| {
                // convert to JSON object
                format!(r#"{{"message": "{msg}"}}"#)
            })
            .collect();

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            json_logs.join("\n").into_bytes(),
            logs,
            Delivered,
            false,
            DeserializerConfig::Json(JsonDeserializerConfig::default()),
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_with_log_namespace() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Delivered,
            true,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_spaces() {
        trace_init();

        let key = "key with spaces".to_string();
        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            Some(key),
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_special_characters() {
        trace_init();

        let key = format!("special:{}", uuid::Uuid::new_v4());
        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            Some(key),
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_gzip() {
        use std::io::Read;

        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        let mut gz = flate2::read::GzEncoder::new(
            io::Cursor::new(logs.join("\n").into_bytes()),
            flate2::Compression::fast(),
        );
        let mut buffer = Vec::new();
        gz.read_to_end(&mut buffer).unwrap();

        Box::pin(test_event(
            None,
            Some("gzip"),
            None,
            None,
            buffer,
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_multipart_gzip() {
        use std::io::Read;

        trace_init();

        let logs = lines_from_gzip_file("tests/data/multipart-gzip.log.gz");

        let buffer = {
            let mut file =
                File::open("tests/data/multipart-gzip.log.gz").expect("file can be opened");
            let mut data = Vec::new();
            file.read_to_end(&mut data).expect("file can be read");
            data
        };

        Box::pin(test_event(
            None,
            Some("gzip"),
            None,
            None,
            buffer,
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_multipart_zstd() {
        use std::io::Read;

        trace_init();

        let logs = lines_from_plaintext("tests/data/multipart-zst.log");

        let buffer = {
            let mut file =
                File::open("tests/data/multipart-zst.log.zst").expect("file can be opened");
            let mut data = Vec::new();
            file.read_to_end(&mut data).expect("file can be read");
            data
        };

        Box::pin(test_event(
            None,
            Some("zstd"),
            None,
            None,
            buffer,
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_multiline() {
        trace_init();

        let logs: Vec<String> = vec!["abc", "def", "geh"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();

        Box::pin(test_event(
            None,
            None,
            None,
            Some(MultilineConfig {
                start_pattern: "abc".to_owned(),
                mode: line_agg::Mode::HaltWith,
                condition_pattern: "geh".to_owned(),
                timeout_ms: Duration::from_secs(1),
            }),
            logs.join("\n").into_bytes(),
            vec!["abc\ndef\ngeh".to_owned()],
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    // TODO: re-enable this after figuring out why it is so flakey in CI
    //       https://github.com/vectordotdev/vector/issues/17456
    #[ignore = "Flaky in CI; see https://github.com/vectordotdev/vector/issues/17456"]
    #[tokio::test]
    async fn handles_errored_status() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Errored,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn handles_failed_status() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Rejected,
            false,
            DeserializerConfig::Bytes,
            None,
        ))
        .await;
    }

    #[tokio::test]
    async fn handles_failed_status_without_deletion() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        let mut custom_options: HashMap<String, Box<dyn Any>> = HashMap::new();
        custom_options.insert("delete_failed_message".to_string(), Box::new(false));

        Box::pin(test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Rejected,
            false,
            DeserializerConfig::Bytes,
            Some(custom_options),
        ))
        .await;
    }

    #[tokio::test]
    async fn s3_process_message_different_sqs_auth() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        let s3 = s3_client().await;
        let sqs = sqs_client().await;
        let queue = create_queue(&sqs).await;
        let bucket = create_bucket(&s3).await;

        tokio::time::sleep(Duration::from_secs(1)).await;

        let mut config = config(&queue, None, false, DeserializerConfig::Bytes);

        // Use distinct least-privilege profiles provisioned by the AWS Emulator entrypoint:
        // `s3-only` can read from S3 but is denied SQS, and `sqs-only` can poll/delete from SQS
        // but is denied S3. Both must be honored for the source to deliver events.
        let credentials_file = std::env::var("AWS_SHARED_CREDENTIALS_FILE")
            .expect("AWS_SHARED_CREDENTIALS_FILE must be set");
        config.auth = AwsAuthentication::File {
            credentials_file: credentials_file.clone(),
            profile: "s3-only".to_string(),
            region: None,
        };
        config.sqs.as_mut().unwrap().auth = Some(AwsAuthentication::File {
            credentials_file,
            profile: "sqs-only".to_string(),
            region: None,
        });

        let key = uuid::Uuid::new_v4().to_string();
        let payload = logs.join("\n").into_bytes();

        s3.put_object()
            .bucket(bucket.clone())
            .key(key.clone())
            .body(ByteStream::from(payload))
            .send()
            .await
            .expect("Could not put payload");

        let mut s3_event: S3Event = serde_json::from_str(
            r#"{"Records":[{"eventVersion":"2.1","eventSource":"aws:s3","awsRegion":"us-east-1","eventTime":"2022-03-24T19:43:00.548Z","eventName":"ObjectCreated:Put","userIdentity":{"principalId":"AWS:ARNOTAREALIDD4:user.name"},"requestParameters":{"sourceIPAddress":"136.56.73.213"},"responseElements":{"x-amz-request-id":"ZX6X98Q6NM9NQTP3","x-amz-id-2":"ESLLtyT4N5cAPW+C9EXwtaeEWz6nq7eCA6txjZKlG2Q7xp2nHXQI69Od2B0PiYIbhUiX26NrpIQPV0lLI6js3nVNmYo2SWBs"},"s3":{"s3SchemaVersion":"1.0","configurationId":"asdfasdf","bucket":{"name":"bucket-name","ownerIdentity":{"principalId":"A3PEG170DF9VNQ"},"arn":"arn:aws:s3:::nfox-testing-vector"},"object":{"key":"test-log.txt","size":33,"eTag":"c981ce6672c4251048b0b834e334007f","sequencer":"00623CC9C47AB5634C"}}}]}"#,
        )
        .unwrap();

        s3_event.records[0].s3.bucket.name.clone_from(&bucket);
        s3_event.records[0].s3.object.key.clone_from(&key);

        sqs.send_message()
            .queue_url(queue.clone())
            .message_body(serde_json::to_string(&s3_event).unwrap())
            .send()
            .await
            .unwrap();

        let (tx, rx) = SourceSender::new_test_finalize(Delivered);
        let cx = SourceContext::new_test(tx, None);
        let source = config.build(cx).await.unwrap();
        tokio::spawn(async move { source.await.unwrap() });

        let events = collect_n(rx, logs.len()).await;
        assert_eq!(logs.len(), events.len());

        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(count_messages(&sqs, &queue, 0).await, 0);
    }

    #[tokio::test]
    async fn s3_process_message_without_sqs_auth_uses_default() {
        trace_init();

        let logs: Vec<String> = random_lines(100).take(10).collect();

        // Test backwards compatibility - config without sqs.auth should work
        test_event(
            None,
            None,
            None,
            None,
            logs.join("\n").into_bytes(),
            logs,
            Delivered,
            false,
            DeserializerConfig::Bytes,
            None,
        )
        .await;
    }

    fn s3_address() -> String {
        std::env::var("S3_ADDRESS").unwrap_or_else(|_| "http://localhost:4566".into())
    }

    fn config(
        queue_url: &str,
        multiline: Option<MultilineConfig>,
        log_namespace: bool,
        decoding: DeserializerConfig,
    ) -> AwsS3Config {
        AwsS3Config {
            region: RegionOrEndpoint::with_both("us-east-1", s3_address()),
            strategy: Strategy::Sqs,
            compression: Compression::Auto,
            multiline,
            sqs: Some(sqs::Config {
                queue_url: queue_url.to_string(),
                poll_secs: 1,
                max_number_of_messages: 10,
                visibility_timeout_secs: 0,
                client_concurrency: None,
                ..Default::default()
            }),
            log_namespace: Some(log_namespace),
            decoding,
            ..Default::default()
        }
    }

    // puts an object and asserts that the logs it gets back match
    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this fixture is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    #[allow(clippy::too_many_arguments)]
    async fn test_event(
        key: Option<String>,
        content_encoding: Option<&str>,
        content_type: Option<&str>,
        multiline: Option<MultilineConfig>,
        payload: Vec<u8>,
        expected_lines: Vec<String>,
        status: EventStatus,
        log_namespace: bool,
        decoding: DeserializerConfig,
        custom_options: Option<HashMap<String, Box<dyn Any>>>,
    ) {
        Box::pin(assert_source_compliance(&SOURCE_TAGS, async move {
            let key = key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            let s3 = s3_client().await;
            let sqs = sqs_client().await;

            let queue = create_queue(&sqs).await;
            let bucket = create_bucket(&s3).await;

            tokio::time::sleep(Duration::from_secs(1)).await;

            let mut config = config(&queue, multiline, log_namespace, decoding);

            if let Some(false) = custom_options
                .as_ref()
                .and_then(|opts| opts.get("delete_failed_message"))
                .and_then(|val| val.downcast_ref::<bool>())
                .copied()
            {
                config.sqs.as_mut().unwrap().delete_failed_message = false;
            }

            s3.put_object()
                .bucket(bucket.clone())
                .key(key.clone())
                .body(ByteStream::from(payload))
                .set_content_type(content_type.map(ToOwned::to_owned))
                .set_content_encoding(content_encoding.map(ToOwned::to_owned))
                .send()
                .await
                .expect("Could not put object");

            let sqs_client = sqs_client().await;

            let mut s3_event: S3Event = serde_json::from_str(
            r#"
{
   "Records":[
      {
         "eventVersion":"2.1",
         "eventSource":"aws:s3",
         "awsRegion":"us-east-1",
         "eventTime":"2022-03-24T19:43:00.548Z",
         "eventName":"ObjectCreated:Put",
         "userIdentity":{
            "principalId":"AWS:ARNOTAREALIDD4:user.name"
         },
         "requestParameters":{
            "sourceIPAddress":"136.56.73.213"
         },
         "responseElements":{
            "x-amz-request-id":"ZX6X98Q6NM9NQTP3",
            "x-amz-id-2":"ESLLtyT4N5cAPW+C9EXwtaeEWz6nq7eCA6txjZKlG2Q7xp2nHXQI69Od2B0PiYIbhUiX26NrpIQPV0lLI6js3nVNmYo2SWBs"
         },
         "s3":{
            "s3SchemaVersion":"1.0",
            "configurationId":"asdfasdf",
            "bucket":{
               "name":"bucket-name",
               "ownerIdentity":{
                  "principalId":"A3PEG170DF9VNQ"
               },
               "arn":"arn:aws:s3:::nfox-testing-vector"
            },
            "object":{
               "key":"test-log.txt",
               "size":33,
               "eTag":"c981ce6672c4251048b0b834e334007f",
               "sequencer":"00623CC9C47AB5634C"
            }
         }
      }
   ]
}
        "#,
            )
            .unwrap();

            s3_event.records[0].s3.bucket.name.clone_from(&bucket);
            s3_event.records[0].s3.object.key.clone_from(&key);

            // send SQS message (this is usually sent by S3 itself when an object is uploaded)
            // The test doesn't configure bucket notifications, so this is done manually
            let _send_message_output = sqs_client
                .send_message()
                .queue_url(queue.clone())
                .message_body(serde_json::to_string(&s3_event).unwrap())
                .send()
                .await
                .unwrap();

            let (tx, rx) = SourceSender::new_test_finalize(status);
            let mut cx = SourceContext::new_test(tx, None);
            cx.acknowledgements = true;
            let namespace = cx.log_namespace(Some(log_namespace));
            let source = config.build(cx).await.unwrap();
            tokio::spawn(async move { source.await.unwrap() });

            let events = collect_n(rx, expected_lines.len()).await;

            assert_eq!(expected_lines.len(), events.len());
            for (i, event) in events.iter().enumerate() {

                if let Some(schema_definition) = config.outputs(namespace).pop().unwrap().schema_definition {
                    schema_definition.is_valid_for_event(event).unwrap();
                }

                let message = expected_lines[i].as_str();

                let log = event.as_log();
                if log_namespace {
                    assert_eq!(log.value(), &Value::from(message));
                } else {
                    assert_eq!(log["message"], message.into());
                }
                assert_eq!(namespace.get_source_metadata(AwsS3Config::NAME, log, path!(BUCKET), path!(BUCKET)).unwrap(), &bucket.clone().into());
                assert_eq!(namespace.get_source_metadata(AwsS3Config::NAME, log, path!(OBJECT), path!(OBJECT)).unwrap(), &key.clone().into());
                assert_eq!(namespace.get_source_metadata(AwsS3Config::NAME, log, path!(REGION), path!(REGION)).unwrap(), &"us-east-1".into());
            }

            // Unfortunately we need a fairly large sleep here to ensure that the source has actually managed to delete the SQS message.
            // The deletion of this message occurs after the Event has been sent out by the source and there is no way of knowing when this
            // process has finished other than waiting around for a while.
            tokio::time::sleep(Duration::from_secs(10)).await;
            // Make sure the SQS message is deleted
            match status {
                Errored => {
                    // need to wait up to the visibility timeout before it will be counted again
                    assert_eq!(count_messages(&sqs, &queue, 10).await, 1);
                }
                Rejected if !config.sqs.unwrap().delete_failed_message => {
                    assert_eq!(count_messages(&sqs, &queue, 10).await, 1);
                }
                _ => {
                    assert_eq!(count_messages(&sqs, &queue, 0).await, 0);
                }
            }
        })).await;
    }

    /// creates a new SQS queue
    ///
    /// returns the queue name
    async fn create_queue(client: &SqsClient) -> String {
        let queue_name = uuid::Uuid::new_v4().to_string();

        let res = client
            .create_queue()
            .queue_name(queue_name.clone())
            .attributes(QueueAttributeName::VisibilityTimeout, "2")
            .send()
            .await
            .expect("Could not create queue");

        res.queue_url.expect("no queue url")
    }

    /// count the number of messages in a SQS queue
    async fn count_messages(client: &SqsClient, queue: &str, wait_time_seconds: i32) -> usize {
        let sqs_result = client
            .receive_message()
            .queue_url(queue)
            .visibility_timeout(0)
            .wait_time_seconds(wait_time_seconds)
            .send()
            .await
            .unwrap();

        sqs_result.messages.map_or(0, |messages| messages.len())
    }

    /// creates a new S3 bucket
    ///
    /// returns the bucket name
    async fn create_bucket(client: &S3Client) -> String {
        let bucket_name = uuid::Uuid::new_v4().to_string();

        client
            .create_bucket()
            .bucket(bucket_name.clone())
            .send()
            .await
            .expect("Could not create bucket");

        bucket_name
    }

    async fn s3_client() -> S3Client {
        let auth = AwsAuthentication::test_auth();
        let region_endpoint = RegionOrEndpoint {
            region: Some("us-east-1".to_owned()),
            endpoint: Some(s3_address()),
        };
        let proxy_config = ProxyConfig::default();
        let force_path_style_value: bool = true;
        create_client::<S3ClientBuilder>(
            &S3ClientBuilder {
                force_path_style: Some(force_path_style_value),
            },
            &auth,
            region_endpoint.region(),
            region_endpoint.endpoint(),
            &proxy_config,
            None,
            None,
        )
        .await
        .unwrap()
    }

    async fn sqs_client() -> SqsClient {
        let auth = AwsAuthentication::test_auth();
        let region_endpoint = RegionOrEndpoint {
            region: Some("us-east-1".to_owned()),
            endpoint: Some(s3_address()),
        };
        let proxy_config = ProxyConfig::default();
        create_client::<SqsClientBuilder>(
            &SqsClientBuilder {},
            &auth,
            region_endpoint.region(),
            region_endpoint.endpoint(),
            &proxy_config,
            None,
            None,
        )
        .await
        .unwrap()
    }
}
