use bytes::Bytes;
use http::{Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde::Deserialize;
use vector_http::full_body;
use vector_lib::config::{LogNamespace, proxy::ProxyConfig};

use super::{
    ElasticsearchApiVersion, ElasticsearchEncoder, VersionType,
    request_builder::ElasticsearchRequestBuilder,
};
use crate::{
    http::{HttpClient, MaybeAuth, ParameterValue, QueryParameterValue, QueryParameters},
    sinks::{
        HealthcheckError,
        elasticsearch::{
            ElasticsearchAuthConfig, ElasticsearchCommonMode, ElasticsearchConfig,
            OpenSearchServiceType, ParseError,
        },
        util::{HttpEndpoint, UriSerde, auth::Auth, http::RequestConfig},
    },
    tls::TlsSettings,
    transforms::metric_to_log::MetricToLog,
};

/// The backend selected by the sink constructor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Distribution {
    Elasticsearch,
    OpenSearch,
}

impl Distribution {
    pub(super) const fn component_name(self) -> &'static str {
        match self {
            Self::Elasticsearch => "elasticsearch",
            Self::OpenSearch => "opensearch",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ElasticsearchCommon {
    pub base_url: String,
    pub bulk_uri: Uri,
    pub auth: Option<Auth>,
    pub service_type: OpenSearchServiceType,
    pub mode: ElasticsearchCommonMode,
    pub request_builder: ElasticsearchRequestBuilder,
    pub request: RequestConfig,
    pub query_params: QueryParameters,
    pub metric_to_log: MetricToLog,
}

impl ElasticsearchCommon {
    /// Builds the native HTTP client that the version probes, healthchecks and bulk requests of
    /// every endpoint share.
    ///
    /// # Errors
    /// Returns an error if the TLS settings are invalid, or the proxy configuration or TLS
    /// settings cannot build a connector.
    pub fn build_client(
        config: &ElasticsearchConfig,
        proxy_config: &ProxyConfig,
    ) -> crate::Result<HttpClient> {
        let tls_settings = TlsSettings::from_options(config.tls.as_ref())?;
        HttpClient::new(tls_settings.into(), proxy_config)
    }

    /// Builds the shared sink settings for an endpoint, probing the API version through `client`
    /// when it is not known yet.
    ///
    /// # Errors
    /// Returns an error for invalid endpoints, authentication, template confinement, or
    /// incompatible versioning and serverless configuration.
    ///
    /// # Panics
    /// Panics if the constructed bulk endpoint cannot be parsed as an HTTP URI.
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(clippy::too_many_lines, reason = "Keep endpoint setup together.")]
    pub async fn parse_config(
        config: &ElasticsearchConfig,
        distribution: Distribution,
        endpoint: &HttpEndpoint,
        proxy_config: &ProxyConfig,
        client: &HttpClient,
        version: &mut Option<usize>,
    ) -> crate::Result<Self> {
        let uri = UriSerde::try_from(endpoint.as_uri().clone())?;

        // get auth from config or uri
        let auth = Self::extract_auth(config, proxy_config, &uri).await?;

        if config.opensearch_service_type == OpenSearchServiceType::Serverless {
            match &config.auth {
                #[cfg(feature = "aws-core")]
                Some(ElasticsearchAuthConfig::Aws(_)) => (),
                _ => return Err(ParseError::OpenSearchServerlessRequiresAwsAuth.into()),
            }
        }

        let base_url = uri.uri.to_string().trim_end_matches('/').to_owned();

        let mode = config.common_mode(distribution.component_name())?;

        let tower_request = config.request.tower.into_settings();

        if config.bulk.version.is_some() && config.bulk.version_type == VersionType::Internal {
            return Err(ParseError::ExternalVersionIgnoredWithInternalVersioning.into());
        }
        if config.bulk.version.is_some()
            && (config.bulk.version_type == VersionType::External
                || config.bulk.version_type == VersionType::ExternalGte)
            && config.id_key.is_none()
        {
            return Err(ParseError::ExternalVersioningWithoutDocumentID.into());
        }
        if config.bulk.version.is_none()
            && (config.bulk.version_type == VersionType::External
                || config.bulk.version_type == VersionType::ExternalGte)
        {
            return Err(ParseError::ExternalVersioningWithoutVersion.into());
        }

        let mut query_params = config.query.clone().unwrap_or_default();
        query_params.insert(
            "timeout".into(),
            QueryParameterValue::SingleParam(ParameterValue::String(format!(
                "{}s",
                tower_request.timeout.as_secs()
            ))),
        );

        if let Some(pipeline) = &config.pipeline
            && !pipeline.is_empty()
        {
            query_params.insert(
                "pipeline".into(),
                QueryParameterValue::SingleParam(ParameterValue::String(pipeline.into())),
            );
        }

        let bulk_endpoint = {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            // Iterate through the HashMap
            for (param_name, param_value) in &query_params {
                match param_value {
                    QueryParameterValue::SingleParam(param) => {
                        // For single parameter, just append one pair
                        query.append_pair(param_name, param.value());
                    }
                    QueryParameterValue::MultiParams(params) => {
                        // For multiple parameters, append the same key multiple times
                        for value in params {
                            query.append_pair(param_name, value.value());
                        }
                    }
                }
            }
            format!("{base_url}/_bulk?{}", query.finish())
        };
        let bulk_uri = bulk_endpoint.parse::<Uri>().unwrap();

        let config = config.clone();
        let request = config.request;

        let metric_config = config.metrics.clone().unwrap_or_default();
        let metric_to_log = MetricToLog::new(
            metric_config.host_tag.as_deref(),
            metric_config.timezone.unwrap_or_default(),
            LogNamespace::Legacy,
            metric_config.metric_tag_values,
        );

        let service_type = config.opensearch_service_type;

        let version = if service_type == OpenSearchServiceType::Serverless {
            if config.api_version != ElasticsearchApiVersion::Auto {
                return Err(ParseError::ServerlessElasticsearchApiVersionMustBeAuto.into());
            }
            // Amazon OpenSearch Serverless does not support the cluster-version API; hardcode
            // well-known API version
            8
        } else if let Some(version) = *version {
            version
        } else {
            let ver = match config.api_version {
                ElasticsearchApiVersion::V6 => 6,
                ElasticsearchApiVersion::V7 => 7,
                ElasticsearchApiVersion::V8 => 8,
                // OpenSearch's bulk API is compatible with Elasticsearch 7. Its own
                // major version is unrelated, so no cluster-version probe is needed.
                ElasticsearchApiVersion::Auto if distribution == Distribution::OpenSearch => 7,
                ElasticsearchApiVersion::Auto => {
                    match get_version(
                        &base_url,
                        auth.as_ref(),
                        #[cfg(feature = "aws-core")]
                        &service_type,
                        &request,
                        client,
                    )
                    .await
                    {
                        Ok(version) => {
                            debug!(message = "Auto-detected Elasticsearch API version.", %version);
                            version
                        }
                        // This error should be fatal, but for now we only emit it as a warning
                        // to make the transition smoother.
                        Err(error) => {
                            // For now, estimate version.
                            // The `suppress_type_name` option is only valid up to V6, so if a user
                            // specified that is true, then we will assume they need API V6.
                            // Otherwise, assume the latest version (V8).
                            // This is by no means a perfect assumption but it's the best we can
                            // make with the data we have.
                            let assumed_version = if config.suppress_type_name { 6 } else { 8 };
                            debug!(message = "Assumed Elasticsearch API version based on config setting suppress_type_name.",
                                   %assumed_version,
                                   %config.suppress_type_name
                            );
                            warn!(message = "Failed to determine Elasticsearch API version. Please fix the reported error or set an API version explicitly via `api_version`.",
                                  %assumed_version,
                                  %error
                            );
                            assumed_version
                        }
                    }
                }
            };
            *version = Some(ver);
            ver
        };

        let doc_type = config.doc_type.clone();
        let suppress_type_name = if config.suppress_type_name {
            warn!(
                message = "DEPRECATION, use of deprecated option `suppress_type_name`. Please use `api_version` option instead."
            );
            config.suppress_type_name
        } else {
            version >= 7
        };
        let request_builder = ElasticsearchRequestBuilder {
            compression: config.compression,
            encoder: ElasticsearchEncoder {
                transformer: config.encoding.clone(),
                doc_type,
                suppress_type_name,
            },
        };

        Ok(Self {
            base_url,
            bulk_uri,
            auth,
            service_type,
            mode,
            request_builder,
            request,
            query_params,
            metric_to_log,
        })
    }

    // extract the authentication from config or endpoint
    #[cfg_attr(
        not(feature = "aws-core"),
        expect(
            clippy::unused_async,
            reason = "AWS credential resolution requires await when aws-core is enabled."
        )
    )]
    async fn extract_auth(
        config: &ElasticsearchConfig,
        #[cfg_attr(not(feature = "aws-core"), allow(unused_variables))] proxy_config: &ProxyConfig,
        uri: &UriSerde,
    ) -> crate::Result<Option<Auth>> {
        let auth = match &config.auth {
            Some(ElasticsearchAuthConfig::Basic { user, password }) => {
                let auth = Some(crate::http::Auth::Basic {
                    user: user.clone(),
                    password: password.clone(),
                });
                // get whichever auth is provided between config and uri, prevent duplicate auth.
                let auth = auth.choose_one(&uri.auth)?.unwrap();
                Some(Auth::Basic(auth))
            }
            #[cfg(feature = "aws-core")]
            Some(ElasticsearchAuthConfig::Aws(aws)) => {
                let region = config
                    .aws
                    .as_ref()
                    .map(crate::aws::region::RegionOrEndpoint::region)
                    .ok_or(ParseError::RegionRequired)?
                    .ok_or(ParseError::RegionRequired)?;
                Some(Auth::Aws {
                    credentials_provider: aws
                        .credentials_provider(region.clone(), proxy_config, config.tls.as_ref())
                        .await?,
                    region,
                })
            }
            None => {
                // Use the authentication from the URL if it exists
                uri.auth.as_ref().and_then(|auth| match auth {
                    crate::http::Auth::Basic { user, password } => {
                        Some(Auth::Basic(crate::http::Auth::Basic {
                            user: user.clone(),
                            password: password.clone(),
                        }))
                    }
                    _ => None,
                })
            }
        };
        Ok(auth)
    }

    /// Parses endpoints into a vector of `ElasticsearchCommons`. The resulting vector is guaranteed to not be empty.
    ///
    /// The API version is probed at most once, through the shared `client`.
    ///
    /// # Errors
    /// Returns an error if no endpoint is configured, both endpoint options are used,
    /// or any endpoint fails [`Self::parse_config`].
    pub async fn parse_many(
        config: &ElasticsearchConfig,
        distribution: Distribution,
        proxy_config: &ProxyConfig,
        client: &HttpClient,
    ) -> crate::Result<Vec<Self>> {
        let mut version = None;
        if let Some(endpoint) = config.endpoint.as_ref() {
            warn!(
                message = "DEPRECATION, use of deprecated option `endpoint`. Please use `endpoints` option instead."
            );
            if config.endpoints.is_empty() {
                Ok(vec![
                    Self::parse_config(
                        config,
                        distribution,
                        endpoint,
                        proxy_config,
                        client,
                        &mut version,
                    )
                    .await?,
                ])
            } else {
                Err(ParseError::EndpointsExclusive.into())
            }
        } else if config.endpoints.is_empty() {
            Err(ParseError::EndpointRequired.into())
        } else {
            let mut commons = Vec::new();
            for endpoint in &config.endpoints {
                commons.push(
                    Self::parse_config(
                        config,
                        distribution,
                        endpoint,
                        proxy_config,
                        client,
                        &mut version,
                    )
                    .await?,
                );
            }
            Ok(commons)
        }
    }

    /// Parses a single endpoint.
    ///
    /// # Errors
    /// Returns any error from [`Self::build_client`] or [`Self::parse_many`].
    ///
    /// # Panics
    /// Panics if the configuration contains more than one endpoint.
    #[cfg(test)]
    pub async fn parse_single(config: &ElasticsearchConfig) -> crate::Result<Self> {
        let cx = crate::config::SinkContext::default();
        let client = Self::build_client(config, cx.proxy())?;
        let mut commons =
            Self::parse_many(config, Distribution::Elasticsearch, cx.proxy(), &client).await?;
        assert_eq!(commons.len(), 1);
        Ok(commons.remove(0))
    }

    /// Checks cluster health, unless the endpoint is serverless.
    ///
    /// # Errors
    /// Returns an error if the health request cannot be built, signed, or sent,
    /// or the endpoint returns a status other than 200 OK.
    pub async fn healthcheck(self, client: HttpClient) -> crate::Result<()> {
        if self.service_type == OpenSearchServiceType::Serverless {
            warn!(
                message = "Amazon OpenSearch Serverless does not support healthchecks. Skipping healthcheck..."
            );
            Ok(())
        } else {
            match get(
                &self.base_url,
                self.auth.as_ref(),
                #[cfg(feature = "aws-core")]
                &self.service_type,
                &self.request,
                &client,
                "/_cluster/health",
            )
            .await?
            .status()
            {
                StatusCode::OK => Ok(()),
                status => Err(HealthcheckError::unexpected_status(status).into()),
            }
        }
    }
}

/// Signs an Elasticsearch or OpenSearch request with AWS credentials.
///
/// # Errors
/// Returns an error if credentials cannot be loaded, headers are not UTF-8,
/// or the AWS request signature cannot be constructed.
#[cfg(feature = "aws-core")]
pub async fn sign_request(
    service_type: &OpenSearchServiceType,
    request: &mut Request<Bytes>,
    credentials_provider: &aws_credential_types::provider::SharedCredentialsProvider,
    region: Option<&aws_types::region::Region>,
) -> crate::Result<()> {
    // Amazon OpenSearch Serverless requires the x-amz-content-sha256 header when calculating
    // the AWS v4 signature:
    // https://docs.aws.amazon.com/opensearch-service/latest/developerguide/serverless-clients.html#serverless-signing
    crate::aws::sign_request(
        service_type.as_str(),
        request,
        credentials_provider,
        region,
        *service_type == OpenSearchServiceType::Serverless,
    )
    .await
}

async fn get_version(
    base_url: &str,
    auth: Option<&Auth>,
    #[cfg(feature = "aws-core")] service_type: &OpenSearchServiceType,
    request: &RequestConfig,
    client: &HttpClient,
) -> crate::Result<usize> {
    #[derive(Deserialize)]
    struct Version {
        number: Option<String>,
    }
    #[derive(Deserialize)]
    struct ResponsePayload {
        version: Option<Version>,
    }

    let response = get(
        base_url,
        auth,
        #[cfg(feature = "aws-core")]
        service_type,
        request,
        client,
        "/",
    )
    .await
    .map_err(|error| format!("Failed to get Elasticsearch API version: {error}"))?;

    let body = response.into_body().collect().await?.to_bytes();
    let ResponsePayload { version } = serde_json::from_slice(&body)?;
    if let Some(version) = version
        && let Some(number) = version.number
    {
        let v: Vec<&str> = number.split('.').collect();
        if !v.is_empty()
            && let Ok(major_version) = v[0].parse::<usize>()
        {
            return Ok(major_version);
        }
    }
    Err("Unexpected response from Elasticsearch endpoint `/`. Consider setting `api_version` option.".into())
}

async fn get(
    base_url: &str,
    auth: Option<&Auth>,
    #[cfg(feature = "aws-core")] service_type: &OpenSearchServiceType,
    request: &RequestConfig,
    client: &HttpClient,
    path: &str,
) -> crate::Result<Response<Incoming>> {
    let mut builder = Request::get(format!("{base_url}{path}"));

    // Healthchecks and version probes have no event context, so only apply
    // static (non-templated) request headers.
    let (static_headers, _) = super::config::split_request_headers(request);
    for (header, value) in &static_headers {
        builder = builder.header(header.as_str(), value.as_str());
    }
    let mut request = builder.body(Bytes::new())?;

    if let Some(auth) = auth {
        match auth {
            Auth::Basic(http_auth) => {
                http_auth.apply(&mut request);
            }
            #[cfg(feature = "aws-core")]
            Auth::Aws {
                credentials_provider: provider,
                region,
            } => {
                sign_request(service_type, &mut request, provider, Some(region)).await?;
            }
        }
    }

    client
        .send(request.map(full_body))
        .await
        .map_err(Into::into)
}
