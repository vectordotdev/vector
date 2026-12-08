use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header::AUTHORIZATION};
use vector_http::full_body;

#[cfg(feature = "aws-core")]
use super::Errors;
use super::{
    service::{CustomHeaders, RemoteWriteService, build_request},
    sink::{PrometheusRemoteWriteDefaultBatchSettings, RemoteWriteSink},
};
use crate::{
    config::ValidatedSink,
    http::{HttpClient, OAuth2Extension},
    sinks::{
        prelude::*,
        prometheus::PrometheusRemoteWriteAuth,
        util::{
            HttpEndpoint,
            auth::Auth,
            http::{RetryStrategy, http_response_retry_logic},
            service::TowerRequestConfig,
        },
    },
    template::ConfinementConfig,
};

/// The batch config for remote write.
#[configurable_component]
#[derive(Clone, Copy, Debug, Derivative)]
#[derivative(Default)]
pub(crate) struct RemoteWriteBatchConfig {
    #[serde(flatten)]
    pub batch_settings: BatchConfig<PrometheusRemoteWriteDefaultBatchSettings>,

    /// Whether or not to aggregate metrics within a batch.
    #[serde(default = "crate::serde::default_true")]
    #[derivative(Default(value = "true"))]
    pub aggregate: bool,
}

/// Configuration for the `prometheus_remote_write` sink.
#[configurable_component(sink(
    "prometheus_remote_write",
    "Deliver metric data to a Prometheus remote write endpoint."
))]
#[derive(Clone, Debug, Derivative)]
#[derivative(Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteWriteConfig {
    /// The endpoint to send data to.
    ///
    /// The endpoint should include the scheme and the path to write to.
    #[configurable(metadata(docs::examples = "https://localhost:8087/api/v1/write"))]
    #[derivative(Default(value = "default_endpoint()"))]
    pub endpoint: HttpEndpoint,

    /// The default namespace for any metrics sent.
    ///
    /// This namespace is only used if a metric has no existing namespace. When a namespace is
    /// present, it is used as a prefix to the metric name, and separated with an underscore (`_`).
    ///
    /// It should follow the Prometheus [naming conventions][prom_naming_docs].
    ///
    /// [prom_naming_docs]: https://prometheus.io/docs/practices/naming/#metric-names
    #[configurable(metadata(docs::examples = "service"))]
    pub default_namespace: Option<String>,

    /// Default buckets to use for aggregating [distribution][dist_metric_docs] metrics into histograms.
    ///
    /// [dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
    #[serde(default = "crate::sinks::prometheus::default_histogram_buckets")]
    pub buckets: Vec<f64>,

    /// Quantiles to use for aggregating [distribution][dist_metric_docs] metrics into a summary.
    ///
    /// [dist_metric_docs]: https://vector.dev/docs/architecture/data-model/metric/#distribution
    #[serde(default = "crate::sinks::prometheus::default_summary_quantiles")]
    pub quantiles: Vec<f64>,

    #[serde(default)]
    pub batch: RemoteWriteBatchConfig,

    #[serde(default)]
    pub request: RemoteWriteRequestConfig,

    /// The tenant ID to send.
    ///
    /// If set, a header named `X-Scope-OrgID` is added to outgoing requests with the value of this setting.
    ///
    /// This may be used by Cortex or other remote services to identify the tenant making the request.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "my-domain"))]
    pub tenant_id: Option<Template>,

    /// The amount of time, in seconds, that incremental metrics will persist in the internal metrics cache
    /// after having not been updated before they expire and are removed.
    ///
    /// If unset, sending unique incremental metrics to this sink will cause indefinite memory growth.
    #[serde(skip_serializing_if = "crate::serde::is_default")]
    pub expire_metrics_secs: Option<f64>,

    pub tls: Option<TlsConfig>,

    pub auth: Option<PrometheusRemoteWriteAuth>,

    #[cfg(feature = "aws-core")]
    pub aws: Option<crate::aws::RegionOrEndpoint>,

    #[serde(
        default,
        deserialize_with = "crate::serde::object_only",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub acknowledgements: AcknowledgementsConfig,

    #[serde(default = "default_compression")]
    #[derivative(Default(value = "default_compression()"))]
    pub compression: Compression,

    #[serde(default)]
    pub retry_strategy: RetryStrategy,

    #[serde(flatten)]
    pub confinement: ConfinementConfig,
}

const fn default_compression() -> Compression {
    Compression::Snappy
}

fn default_endpoint() -> HttpEndpoint {
    HttpEndpoint::parse("https://localhost:8087/api/v1/write").unwrap()
}

impl_generate_config_from_default!(RemoteWriteConfig);

/// Outbound HTTP request settings for the Prometheus remote write sink.
#[configurable_component]
#[derive(Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct RemoteWriteRequestConfig {
    #[serde(flatten)]
    pub tower: TowerRequestConfig,

    /// Additional HTTP headers to add to every HTTP request.
    ///
    /// Values are applied verbatim; template expansion is not supported.
    #[serde(default)]
    #[configurable(metadata(
        docs::additional_props_description = "An HTTP request header and its static value."
    ))]
    #[configurable(metadata(docs::examples = "remote_write_headers_examples()"))]
    pub headers: BTreeMap<String, String>,
}

fn remote_write_headers_examples() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Accept".to_string(), "text/plain".to_string()),
        ("X-My-Custom-Header".to_string(), "A-Value".to_string()),
    ])
}

/// Validates the custom headers, keeping the sorted order of the shared `validate_headers`.
fn validate_headers(
    headers: &BTreeMap<String, String>,
    configures_auth: bool,
) -> crate::Result<CustomHeaders> {
    crate::sinks::util::http::validate_headers(headers)?
        .into_iter()
        .map(
            |(name, value)| -> crate::Result<(HeaderName, HeaderValue)> {
                let name = name.inner().clone();
                if configures_auth && name == AUTHORIZATION {
                    return Err(
                        "Authorization header can not be used with defined auth options".into(),
                    );
                }
                Ok((name, value))
            },
        )
        .collect()
}

/// Validates that `aws.region` is set when AWS authentication is selected.
///
/// Mirrors the check in `build`.
#[cfg(feature = "aws-core")]
fn validate_aws_region(
    auth: Option<&PrometheusRemoteWriteAuth>,
    aws: Option<&crate::aws::RegionOrEndpoint>,
) -> crate::Result<()> {
    if matches!(auth, Some(PrometheusRemoteWriteAuth::Aws(_)))
        && aws
            .and_then(crate::aws::region::RegionOrEndpoint::region)
            .is_none()
    {
        return Err(Errors::AwsRegionRequired.into());
    }
    Ok(())
}

#[async_trait::async_trait]
#[typetag::serde(name = "prometheus_remote_write")]
impl SinkConfig for RemoteWriteConfig {
    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &self.acknowledgements
    }

    fn confinement_config(&self) -> Option<&crate::template::ConfinementConfig> {
        Some(&self.confinement)
    }

    fn input(&self) -> Input {
        Input::metric()
    }

    fn files_to_watch(&self) -> Vec<&PathBuf> {
        let token_tls = match &self.auth {
            Some(PrometheusRemoteWriteAuth::OAuth2(config)) => config.tls.as_ref(),
            _ => None,
        };

        let mut files = Vec::new();
        // Vector watches the sink TLS files and the token endpoint TLS files. A change to either
        // file can invalidate a connection.
        for tls in [self.tls.as_ref(), token_tls].into_iter().flatten() {
            if let Some(crt_file) = &tls.crt_file {
                files.push(crt_file);
            }
            if let Some(key_file) = &tls.key_file {
                files.push(key_file);
            }
        }
        files
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ValidatedRemoteWrite {
    tenant_id: Option<ConfinedTemplate>,
    validated_headers: CustomHeaders,
    batch_settings: BatcherSettings,
}

#[async_trait::async_trait]
impl ValidatedSink for RemoteWriteConfig {
    type Validated = ValidatedRemoteWrite;

    fn validate(&self) -> crate::Result<ValidatedRemoteWrite> {
        let tenant_id = self
            .tenant_id
            .clone()
            .map(|template| {
                template.confine(&self.confinement, RemoteWriteConfig::NAME, "tenant_id")
            })
            .transpose()?;

        let validated_headers = validate_headers(&self.request.headers, self.auth.is_some())?;
        let batch_settings = self
            .batch
            .batch_settings
            .validate()?
            .into_batcher_settings()?;

        #[cfg(feature = "aws-core")]
        validate_aws_region(self.auth.as_ref(), self.aws.as_ref())?;

        if let Some(PrometheusRemoteWriteAuth::OAuth2(config)) = &self.auth {
            config.validate_for_sink(self.tls.as_ref())?;
        }

        Ok(ValidatedRemoteWrite {
            tenant_id,
            validated_headers,
            batch_settings,
        })
    }

    async fn build(
        &self,
        validated: &ValidatedRemoteWrite,
        cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        let ValidatedRemoteWrite {
            tenant_id,
            validated_headers,
            batch_settings,
        } = validated;

        let tls_settings = TlsSettings::from_options(self.tls.as_ref())?;
        let request_settings = self.request.tower.into_settings();
        let buckets = self.buckets.clone();
        let quantiles = self.quantiles.clone();
        let default_namespace = self.default_namespace.clone();

        let mut client = HttpClient::new(tls_settings.into(), cx.proxy())?;

        let auth = match &self.auth {
            Some(PrometheusRemoteWriteAuth::Basic { user, password }) => {
                Some(Auth::Basic(crate::http::Auth::Basic {
                    user: user.clone(),
                    password: password.clone().into(),
                }))
            }
            Some(PrometheusRemoteWriteAuth::Bearer { token }) => {
                Some(Auth::Basic(crate::http::Auth::Bearer {
                    token: token.clone(),
                }))
            }
            Some(PrometheusRemoteWriteAuth::OAuth2(config)) => {
                client = client.with_oauth2(OAuth2Extension::new(
                    config.clone(),
                    self.tls.as_ref(),
                    cx.proxy(),
                )?);
                None
            }
            #[cfg(feature = "aws-core")]
            Some(PrometheusRemoteWriteAuth::Aws(aws_auth)) => {
                let Some(region) = self
                    .aws
                    .as_ref()
                    .and_then(crate::aws::region::RegionOrEndpoint::region)
                else {
                    unreachable!("aws.region validated by validate() when AWS auth is selected")
                };
                Some(Auth::Aws {
                    credentials_provider: aws_auth
                        .credentials_provider(region.clone(), cx.proxy(), self.tls.as_ref())
                        .await?,
                    region,
                })
            }
            None => None,
        };

        let endpoint = self.endpoint.as_uri().clone();
        let healthcheck_endpoint = match cx.healthcheck.uri {
            Some(uri) => uri.uri,
            None => endpoint.clone(),
        };

        let healthcheck = healthcheck(
            client.clone(),
            healthcheck_endpoint,
            self.compression,
            auth.clone(),
            Arc::clone(validated_headers),
        )
        .boxed();

        let service = RemoteWriteService {
            endpoint,
            client,
            auth,
            compression: self.compression,
            headers: Arc::clone(validated_headers),
        };
        let service = ServiceBuilder::new()
            .settings(
                request_settings,
                http_response_retry_logic(self.retry_strategy.clone()),
            )
            .service(service);

        let sink = RemoteWriteSink {
            tenant_id: tenant_id.clone(),
            compression: self.compression,
            aggregate: self.batch.aggregate,
            batch_settings: *batch_settings,
            buckets,
            quantiles,
            default_namespace,
            expire_metrics_secs: self.expire_metrics_secs,
            service,
        };
        Ok((VectorSink::from_event_streamsink(sink), healthcheck))
    }
}

async fn healthcheck(
    client: HttpClient,
    endpoint: Uri,
    compression: Compression,
    auth: Option<Auth>,
    headers: CustomHeaders,
) -> crate::Result<()> {
    let request = build_request(
        Method::GET,
        &endpoint,
        compression,
        bytes::Bytes::new(),
        None,
        auth.as_ref(),
        &headers,
    )
    .await?;
    let response = client.send(request.map(full_body)).await?;

    match response.status() {
        StatusCode::OK => Ok(()),
        other => Err(HealthcheckError::unexpected_status(other).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::{ConfinementConfig, Template};

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<RemoteWriteConfig>();
    }

    #[test]
    fn confinement_rejects_unconfined_tenant_id() {
        let template = Template::try_from("{{ tenant }}").unwrap();
        let config = ConfinementConfig::default();
        let result = template.confine(&config, "prometheus_remote_write", "tenant_id");
        assert!(
            result.is_err(),
            "bare tenant_id template with no literal prefix must be rejected"
        );
    }

    #[test]
    fn confinement_opt_out_allows_unconfined_tenant_id() {
        let template = Template::try_from("{{ tenant }}").unwrap();
        let config = ConfinementConfig {
            dangerously_allow_unconfined_template_resolution: true,
        };
        let result = template.confine(&config, "prometheus_remote_write", "tenant_id");
        assert!(result.is_ok(), "opt-out must allow bare tenant_id template");
    }

    #[test]
    fn confinement_prefixed_tenant_id_locks_org_prefix() {
        use crate::event::{Event, LogEvent};
        use vrl::event_path;
        let template = Template::try_from("team-{{ org }}").unwrap();
        let config = ConfinementConfig::default();
        let confined = template
            .confine(&config, "prometheus_remote_write", "tenant_id")
            .unwrap();
        let mut event = LogEvent::default();
        event.insert(event_path!("org"), "other-tenant-entirely");
        let rendered = confined.render_string(&Event::Log(event)).unwrap();
        assert!(
            rendered.starts_with("team-"),
            "operator-controlled prefix must be preserved in rendered tenant_id"
        );
    }

    #[test]
    fn validate_produces_usable_state() {
        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            tenant_id: Some("team-{{ org }}".try_into().unwrap()),
            ..Default::default()
        };

        let validated = config.validate().expect("validation should succeed");
        assert_eq!(
            config.endpoint.to_string(),
            "http://localhost:8087/api/v1/write"
        );
        assert!(validated.tenant_id.is_some());
        assert!(validated.validated_headers.is_empty());
    }

    #[test]
    fn validate_rejects_relative_endpoint() {
        // The config field is `HttpEndpoint`, whose type-level validation rejects
        // relative endpoints at load time, so `validate()` never sees them.
        assert!(
            HttpEndpoint::parse("/api/v1/write").is_err(),
            "a relative endpoint must be rejected"
        );
    }

    #[test]
    fn validate_rejects_endpoint_without_authority() {
        // HttpEndpoint rejects endpoints without a host at load time.
        assert!(
            HttpEndpoint::parse("https:///api/v1/write").is_err(),
            "an endpoint without a host must be rejected"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_rejects_aws_auth_without_region() {
        use crate::aws::{AwsAuthentication, RegionOrEndpoint};

        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            auth: Some(PrometheusRemoteWriteAuth::Aws(AwsAuthentication::default())),
            aws: Some(RegionOrEndpoint::default()),
            ..Default::default()
        };

        assert!(
            config.validate().is_err(),
            "AWS auth without aws.region must be rejected by validate()"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_accepts_aws_auth_with_region() {
        use crate::aws::{AwsAuthentication, RegionOrEndpoint};

        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            auth: Some(PrometheusRemoteWriteAuth::Aws(AwsAuthentication::default())),
            aws: Some(RegionOrEndpoint::with_region("us-east-1".to_string())),
            ..Default::default()
        };

        assert!(
            config.validate().is_ok(),
            "AWS auth with aws.region must be accepted by validate()"
        );
    }

    #[cfg(feature = "aws-core")]
    #[test]
    fn validate_accepts_non_aws_auth_without_region() {
        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            auth: Some(PrometheusRemoteWriteAuth::Basic {
                user: "user".to_string(),
                password: "password".to_string(),
            }),
            ..Default::default()
        };

        assert!(
            config.validate().is_ok(),
            "non-AWS auth without aws.region must be accepted by validate()"
        );
    }

    fn oauth2_auth(client_secret: Option<&str>) -> PrometheusRemoteWriteAuth {
        PrometheusRemoteWriteAuth::OAuth2(crate::http::OAuth2Config {
            client_id: "client".to_string(),
            client_secret: client_secret.map(|secret| secret.to_string().into()),
            token_endpoint: "https://auth.example.com/oauth/token".to_string(),
            scope: None,
            audience: None,
            resource: None,
            expiry_buffer_secs: 60,
            timeout_secs: 10,
            tls: None,
        })
    }

    #[test]
    fn validate_accepts_oauth2_auth_with_client_secret() {
        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            auth: Some(oauth2_auth(Some("secret"))),
            ..Default::default()
        };

        assert!(
            config.validate().is_ok(),
            "OAuth 2.0 auth with a client secret must be accepted by validate()"
        );
    }

    #[test]
    fn validate_rejects_oauth2_auth_without_client_authentication() {
        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            auth: Some(oauth2_auth(None)),
            ..Default::default()
        };

        assert!(
            config.validate().is_err(),
            "OAuth 2.0 auth without a client secret and without a client certificate must be \
             rejected by validate()"
        );
    }

    #[test]
    fn files_to_watch_includes_sink_and_oauth2_tls_files() {
        let mut auth = oauth2_auth(Some("secret"));
        if let PrometheusRemoteWriteAuth::OAuth2(config) = &mut auth {
            config.tls = Some(TlsConfig {
                crt_file: Some("/certs/token.crt".into()),
                key_file: Some("/certs/token.key".into()),
                ..Default::default()
            });
        }

        let config = RemoteWriteConfig {
            endpoint: HttpEndpoint::parse("http://localhost:8087/api/v1/write").unwrap(),
            tls: Some(TlsConfig {
                crt_file: Some("/certs/sink.crt".into()),
                key_file: Some("/certs/sink.key".into()),
                ..Default::default()
            }),
            auth: Some(auth),
            ..Default::default()
        };

        let files = config.files_to_watch();
        for expected in [
            "/certs/sink.crt",
            "/certs/sink.key",
            "/certs/token.crt",
            "/certs/token.key",
        ] {
            assert!(
                files.contains(&&PathBuf::from(expected)),
                "files_to_watch must contain {expected}: {files:?}"
            );
        }
    }
}
