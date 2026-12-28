//! Prometheus HTTP service discovery. Each endpoint owns one last-known-good snapshot.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    net::Ipv6Addr,
    sync::Arc,
    time::Duration,
};

use http::{HeaderValue, Request, StatusCode, Uri, header, uri::Authority};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use serde::Deserialize;
use serde_with::serde_as;
use tokio::{sync::watch, time};
use vector_http::{ConnectionOptions, HttpClient, empty_body};
use vector_lib::{
    configurable::configurable_component,
    internal_event::{Count, InternalEventHandle as _, emit, register},
    shutdown::ShutdownSignal,
};

use crate::{
    config::ProxyConfig,
    http::{Auth, QueryParameters},
    internal_events::{
        HttpDiscoveryFailure as Failure, PrometheusHttpDiscoveryError,
        PrometheusHttpDiscoveryRefreshed,
    },
    sources::{
        Source,
        util::{
            decompression::CappedDecoder,
            http_client::{build_headers, default_timeout, try_build_url},
            max_decompressed_size_bytes,
        },
    },
    tls::{TlsConfig, TlsSettings},
};

/// Configuration for a Prometheus HTTP service discovery endpoint.
#[serde_as]
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpDiscoveryConfig {
    /// Absolute HTTP or HTTPS URL returning a JSON array of Prometheus target groups.
    #[configurable(metadata(docs::examples = "https://inventory.example.com/targets"))]
    url: String,

    /// Time between discovery requests. Must be positive.
    #[serde(default = "default_refresh_interval", rename = "refresh_interval_secs")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[configurable(metadata(docs::human_name = "Refresh Interval"))]
    refresh_interval: Duration,

    /// Timeout for the discovery request, including reading the response. Must be positive.
    #[serde(default = "default_timeout", rename = "timeout_secs")]
    #[serde_as(as = "serde_with::DurationSeconds<u64>")]
    #[configurable(metadata(docs::human_name = "Timeout"))]
    timeout: Duration,

    /// Headers sent only to the discovery service.
    #[serde(default)]
    #[configurable(metadata(
        docs::additional_props_description = "An HTTP request header and its value(s)."
    ))]
    headers: HashMap<String, Vec<String>>,

    auth: Option<Auth>,
    tls: Option<TlsConfig>,

    /// Overrides the source proxy settings for discovery requests.
    #[serde(default)]
    proxy: ProxyConfig,
}

const fn default_refresh_interval() -> Duration {
    Duration::from_secs(60)
}

impl HttpDiscoveryConfig {
    pub(super) fn validate(&self) -> Result<Uri, &'static str> {
        if self.refresh_interval.is_zero() || self.timeout.is_zero() {
            return Err("HTTP discovery refresh_interval_secs and timeout_secs must be positive");
        }
        let invalid =
            "HTTP discovery requires an absolute HTTP(S) URL without credentials or fragments";
        let uri: Uri = self.url.parse().map_err(|_| invalid)?;
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || self.url.contains('#')
            || !uri.authority().is_some_and(valid_address)
        {
            return Err(invalid);
        }
        // Auth::apply logs malformed custom values and silently skips AWS signing.
        let invalid_auth = "invalid HTTP discovery Authorization header";
        match &self.auth {
            #[cfg(feature = "aws-core")]
            Some(Auth::Aws { .. }) => return Err("HTTP discovery does not support AWS signing"),
            Some(Auth::Custom { value }) => {
                HeaderValue::from_str(value).map_err(|_| invalid_auth)?;
            }
            Some(Auth::Bearer { token }) => {
                HeaderValue::from_str(token.inner()).map_err(|_| invalid_auth)?;
            }
            Some(Auth::Basic { .. }) | None => {}
        }
        Ok(uri)
    }

    pub(super) fn build(&self, proxy: &ProxyConfig) -> crate::Result<Discovery> {
        let mut request = Request::get(self.validate()?).body(())?;
        *request.headers_mut() = build_headers(&self.headers)?;
        request
            .headers_mut()
            .entry(header::ACCEPT)
            .or_insert(HeaderValue::from_static("application/json"));
        request
            .headers_mut()
            .entry(header::ACCEPT_ENCODING)
            .or_insert(HeaderValue::from_static("identity"));
        request.headers_mut().insert(
            "x-prometheus-refresh-interval-seconds",
            self.refresh_interval.as_secs().into(),
        );
        if let Some(auth) = &self.auth {
            auth.apply(&mut request);
            if let Some(value) = request.headers_mut().get_mut(header::AUTHORIZATION) {
                value.set_sensitive(true);
            }
        }

        // Use the transport directly so request telemetry never logs the inventory URL or headers.
        let client = HttpClient::new_with_options(
            TlsSettings::from_options(self.tls.as_ref())?.into(),
            &proxy.merge(&self.proxy),
            ConnectionOptions::default().connect_timeout(Some(self.timeout)),
        )?;
        Ok(Discovery {
            request,
            client,
            interval: self.refresh_interval,
            timeout: self.timeout,
        })
    }
}

pub(super) struct Discovery {
    request: Request<()>,
    client: HttpClient,
    interval: Duration,
    timeout: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Target {
    pub uri: Uri,
    pub tags: Arc<[(String, String)]>,
    group_hash: u64,
}

// Hash the common parts of each group once, even for thousands of addresses.
// Equality still compares the complete URI and labels, including across inventories.
impl Hash for Target {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.uri.authority().hash(state);
        self.group_hash.hash(state);
    }
}

pub(super) type Snapshot = watch::Receiver<HashSet<Target>>;

impl Discovery {
    pub(super) fn into_source(
        self,
        group: usize,
        query: QueryParameters,
        shutdown: ShutdownSignal,
    ) -> (Source, Snapshot) {
        let (tx, rx) = watch::channel(HashSet::new());
        let source = Box::pin(async move {
            // Keep the target gauge registered even through long refreshes or outages.
            let refreshed = register(PrometheusHttpDiscoveryRefreshed { group });
            let mut ticks = time::interval(self.interval);
            ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            let refresh = async {
                loop {
                    ticks.tick().await;
                    match time::timeout(self.timeout, self.fetch(&query))
                        .await
                        .unwrap_or(Err(Failure::Request {
                            reason: "request timed out",
                        })) {
                        Ok(targets) => {
                            let count = targets.len();
                            tx.send_replace(targets);
                            refreshed.emit(Count(count));
                        }
                        Err(error) => emit(PrometheusHttpDiscoveryError { group, error }),
                    }
                }
            };
            tokio::select! {
                _ = shutdown => {},
                () = refresh => {},
            }
            Ok(())
        });
        (source, rx)
    }

    async fn fetch(&self, query: &QueryParameters) -> Result<HashSet<Target>, Failure> {
        let mut request = self.request.clone().map(|()| empty_body());
        self.client
            .add_proxy_authorization(&mut request)
            .map_err(|_| Failure::Request {
                reason: "proxy authorization failed",
            })?;
        let response = self
            .client
            .send(request)
            .await
            .map_err(|_| Failure::Request {
                reason: "request failed",
            })?;
        if response.status() != StatusCode::OK {
            return Err(Failure::Status {
                status: response.status(),
            });
        }
        let media_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next());
        if !media_type.is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json")) {
            return Err(Failure::InvalidResponse {
                reason: "expected Content-Type application/json",
            });
        }
        let (parts, body) = response.into_parts();
        let body = Limited::new(body, max_decompressed_size_bytes())
            .collect()
            .await
            .map_err(|error| {
                if error.is::<LengthLimitError>() {
                    Failure::InvalidResponse {
                        reason: "response exceeds the configured maximum decompressed size",
                    }
                } else {
                    Failure::Request {
                        reason: "failed to read response body",
                    }
                }
            })?
            .to_bytes();
        let mut encodings = parts.headers.get_all(header::CONTENT_ENCODING).iter();
        let body = match (encodings.next(), encodings.next()) {
            (None, _) => body,
            (Some(value), None) if value.as_bytes().eq_ignore_ascii_case(b"identity") => body,
            (Some(value), None) if value.as_bytes().eq_ignore_ascii_case(b"gzip") => {
                CappedDecoder::gzip(body.as_ref())
                    .decompress()
                    .map_err(|_| Failure::InvalidResponse {
                        reason: "invalid or oversized gzip response",
                    })?
                    .into()
            }
            _ => {
                return Err(Failure::InvalidResponse {
                    reason: "unsupported Content-Encoding",
                });
            }
        };
        parse_targets(&body, query).map_err(|reason| Failure::InvalidResponse { reason })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    targets: Vec<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

fn parse_targets(body: &[u8], query: &QueryParameters) -> Result<HashSet<Target>, &'static str> {
    // Serde also accepts positional arrays for structs. Require an object for every group.
    let groups: Vec<&serde_json::value::RawValue> =
        serde_json::from_slice(body).map_err(|_| "invalid target group JSON")?;
    let mut snapshot = HashSet::new();
    for group in groups {
        if !group.get().starts_with('{') {
            return Err("expected a target group object");
        }
        let Group {
            targets,
            mut labels,
        } = serde_json::from_str(group.get()).map_err(|_| "invalid target group fields")?;
        let scheme = labels
            .remove("__scheme__")
            .unwrap_or_else(|| "http".to_owned());
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err("expected http or https for __scheme__");
        }
        let mut path = labels
            .remove("__metrics_path__")
            .unwrap_or_else(|| "/metrics".to_owned());
        if !path.starts_with('/')
            || path.contains(['?', '#', '\\'])
            || path.split('%').skip(1).any(|suffix| {
                !suffix
                    .as_bytes()
                    .get(..2)
                    .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            })
        {
            return Err("invalid __metrics_path__");
        }
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        let mut tags = Vec::new();
        for (key, value) in labels {
            if key.is_empty() || key == "__param_" {
                return Err("empty label or parameter name");
            }
            if let Some(name) = key.strip_prefix("__param_") {
                params.append_pair(name, &value);
            } else if !key.starts_with("__") {
                tags.push((key, value));
            }
        }
        let params = params.finish();
        if !params.is_empty() {
            path.push('?');
            path.push_str(&params);
        }
        // All targets in a group share the same encoded path, query and tags.
        let mut uri = Uri::builder()
            .path_and_query(path)
            .build()
            .map_err(|_| "invalid __metrics_path__")?;
        if !query.is_empty() {
            uri = try_build_url(&uri, query).map_err(|_| "invalid scrape query")?;
        }
        let path = uri.path_and_query().expect("path is set above");
        // Resolve shorter names before their exported_ counterparts.
        tags.sort_by_key(|(name, _)| name.len());
        let tags: Arc<[_]> = tags.into();
        let mut hasher = DefaultHasher::new();
        (&scheme, path, &tags).hash(&mut hasher);
        let group_hash = hasher.finish();
        for address in targets {
            let invalid = "invalid target address, expected host[:port]";
            let authority: Authority = address.parse().map_err(|_| invalid)?;
            if !valid_address(&authority) {
                return Err(invalid);
            }
            let uri = Uri::builder()
                .scheme(scheme.as_str())
                .authority(authority)
                .path_and_query(path.clone())
                .build()
                .map_err(|_| "invalid scrape URI")?;
            snapshot.insert(Target {
                uri,
                tags: Arc::clone(&tags),
                group_hash,
            });
        }
    }
    Ok(snapshot)
}

// An HTTP authority can contain userinfo, an empty host or an invalid port.
fn valid_address(authority: &Authority) -> bool {
    if authority.as_str().contains('@') {
        return false;
    }
    let host = authority.host();
    let Some(suffix) = authority.as_str().strip_prefix(host) else {
        return false;
    };
    if !suffix.is_empty()
        && !suffix.strip_prefix(':').is_some_and(|s| {
            s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok_and(|port| port > 0)
        })
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.split('.').count() == 4 && host.bytes().all(|b| b == b'.' || b.is_ascii_digit()) {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

#[cfg(test)]
mod tests {
    use http::Response;
    use http_body_util::Full;
    use serde_json::json;
    use tokio::sync::{mpsc, oneshot};
    use vector_lib::{event::MetricValue, metrics};

    use super::*;
    use crate::test_util::http::spawn_blackhole_http_server;

    #[test]
    fn discovery_defaults_and_validation() {
        let mut config: HttpDiscoveryConfig =
            serde_json::from_value(json!({"url": "https://[::1]:444/targets?q=x"})).unwrap();
        assert_eq!(config.refresh_interval, Duration::from_secs(60));
        assert_eq!(config.timeout, Duration::from_secs(5));
        config.validate().unwrap();
        for (strategy, field) in [("bearer", "token"), ("custom", "value")] {
            let config: HttpDiscoveryConfig = serde_json::from_value(json!({
                "url": "https://inventory", "auth": {"strategy": strategy, (field): "secret\n"}
            }))
            .unwrap();
            assert!(!config.validate().unwrap_err().contains("secret"));
        }
        for url in [
            "localhost:1234",
            "/targets",
            "http://",
            "ftp://inventory",
            "http://user:secret@inventory",
            "http://inventory:65536",
            "http://inventory/#secret",
        ] {
            config.url = url.to_owned();
            assert!(!config.validate().unwrap_err().contains("secret"));
        }
    }

    #[test]
    fn targets_include_query_and_labels_in_their_identity() {
        let query = serde_json::from_value(json!({"x": ["local", "also"]})).unwrap();
        let body = br#"[
          {"targets":["host", "host", "[::1]:9100"], "labels":{"job":"node"}},
          {"targets":["host"], "labels":{"job":"other"}},
          {"targets":["host"], "labels":{"job":"node","__address__":"ignored"}},
          {"targets":["[2001:db8::1]"], "labels":{
            "__scheme__":"https","__metrics_path__":"/test","__param_x":"a & b","__meta_zone":"ignore","zone":"east"}}
        ]"#;
        let targets = parse_targets(body, &query).unwrap();
        assert_eq!(targets.len(), 4);
        for (url, key, value) in [
            ("http://host/metrics?x=local&x=also", "job", "node"),
            ("http://host/metrics?x=local&x=also", "job", "other"),
            ("http://[::1]:9100/metrics?x=local&x=also", "job", "node"),
            (
                "https://[2001:db8::1]/test?x=a+%26+b&x=local&x=also",
                "zone",
                "east",
            ),
        ] {
            assert!(targets.iter().any(|target| target.uri == url
                && target.tags.as_ref() == [(key.to_owned(), value.to_owned())]));
        }
    }

    #[test]
    fn duplicates_do_not_inflate_the_cached_snapshot() {
        let body = json!([{"targets": vec!["host:9100"; 5000]}]).to_string();
        let targets = parse_targets(body.as_bytes(), &QueryParameters::new()).unwrap();
        assert_eq!(targets.len(), 1);
        assert!(targets.capacity() < 5000);
    }

    #[test]
    fn registration_resets_cached_count_without_recording_a_refresh() {
        metrics::init_test();
        let controller = metrics::Controller::get().unwrap();
        controller.reset();
        register(PrometheusHttpDiscoveryRefreshed { group: 0 }).emit(Count(7));
        let _replacement = register(PrometheusHttpDiscoveryRefreshed { group: 0 });

        let metrics = controller.capture_metrics();
        let value = |name: &str| metrics.iter().find(|m| m.name() == name).unwrap().value();
        assert_eq!(
            value("prometheus_http_discovery_targets"),
            &MetricValue::Gauge { value: 0.0 }
        );
        assert_eq!(
            value("prometheus_http_discovery_refreshes_total"),
            &MetricValue::Counter { value: 1.0 }
        );
    }

    #[test]
    fn discovery_errors_distinguish_failed_requests_from_invalid_responses() {
        metrics::init_test();
        let controller = metrics::Controller::get().unwrap();
        controller.reset();
        for error in [
            Failure::Request {
                reason: "request timed out",
            },
            Failure::Status {
                status: StatusCode::SERVICE_UNAVAILABLE,
            },
            Failure::InvalidResponse {
                reason: "invalid target group JSON",
            },
        ] {
            emit(PrometheusHttpDiscoveryError { group: 2, error });
        }

        let metrics = controller.capture_metrics();
        for (kind, stage, value) in [
            ("request_failed", "receiving", 2.0),
            ("parser_failed", "processing", 1.0),
        ] {
            let metric = metrics
                .iter()
                .find(|m| {
                    m.name() == "component_errors_total"
                        && m.tag_value("group").as_deref() == Some("2")
                        && m.tag_value("error_type").as_deref() == Some(kind)
                        && m.tag_value("stage").as_deref() == Some(stage)
                })
                .unwrap();
            assert_eq!(metric.value(), &MetricValue::Counter { value });
        }
    }

    #[test]
    fn invalid_data_rejects_the_whole_snapshot_without_echoing_values() {
        let query = QueryParameters::new();
        for invalid in [
            "",
            "host:",
            ":12",
            "host:0",
            "host:65536",
            "host:bad",
            "256.0.0.1:9100",
            "host:12:34",
            "a:secret@a:123",
            "http://host",
            "host/path",
            "host?q",
            "host#fragment",
            "::1",
            "[a]",
            "[::1]extra",
            "bad host",
        ] {
            let body = json!([{"targets":["ok", invalid]}]).to_string();
            let error = parse_targets(body.as_bytes(), &query).expect_err(invalid);
            assert!(!error.contains("secret"));
        }
        for body in [
            "null",
            "{}",
            "[{}]",
            "[[[]]]",
            "[",
            r#"[{"targets":["ok"],"labels":{"job":42}}]"#,
            r#"[{"targets":["ok"],"labels":{"__scheme__":"file"}}]"#,
            r#"[{"targets":["ok"],"labels":{"__metrics_path__":"metrics"}}]"#,
            r#"[{"targets":["ok"],"labels":{"__metrics_path__":"/invalid%"}}]"#,
            r#"[{"targets":["ok"],"labels":{"__metrics_path__":"/m?secret"}}]"#,
            r#"[{"targets":["ok"],"labels":{"__param_":"secret"}}]"#,
        ] {
            assert!(
                !parse_targets(body.as_bytes(), &query)
                    .expect_err(body)
                    .contains("secret")
            );
        }
    }

    #[tokio::test]
    async fn transport_errors_do_not_expose_request_secrets() {
        let (_guard, address) = crate::test_util::addr::next_addr();
        let config: HttpDiscoveryConfig = serde_json::from_value(json!({
            "url": format!("http://{address}/?key=secret"),
            "headers": {"X-Api-Key":["secret"]},
            "auth": {"strategy":"bearer","token":"secret"}
        }))
        .unwrap();
        let discovery = config.build(&ProxyConfig::default()).unwrap();
        let error = discovery.fetch(&QueryParameters::new()).await.unwrap_err();
        assert_eq!(error.to_string(), "request failed");
        assert!(!format!("{error:?}").contains("secret"));
    }

    #[tokio::test]
    async fn failed_refreshes_keep_the_last_complete_snapshot() {
        // The next request is a barrier: the previous refresh has completed or timed out.
        let (requests, mut rx) = mpsc::unbounded_channel();
        let url = spawn_blackhole_http_server(move |_| {
            let (tx, reply) = oneshot::channel();
            requests.send(tx).unwrap();
            async move { Ok(reply.await.unwrap()) }
        })
        .await;
        let config: HttpDiscoveryConfig = serde_json::from_value(json!({
            "url": url.to_string(), "refresh_interval_secs": 30, "timeout_secs": 60
        }))
        .unwrap();
        let discovery = config.build(&ProxyConfig::default()).unwrap();
        let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
        let (refresh, snapshot) = discovery.into_source(0, QueryParameters::new(), shutdown);
        let task = tokio::spawn(refresh);
        let reply = |status, content_type: &'static str, body: &'static str| {
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .body(Full::from(body))
                .unwrap()
        };
        let json = "application/json; charset=utf-8";
        let mut next_request = async |seconds| {
            time::pause();
            time::advance(Duration::from_secs(seconds)).await;
            time::resume();
            time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap()
        };
        let mut request = next_request(0).await;
        request.send(reply(503, json, "secret")).unwrap();
        request = next_request(30).await;
        assert!(snapshot.borrow().is_empty());
        let valid = r#"[{"targets":["good","other"]}]"#;
        let expected = parse_targets(valid.as_bytes(), &QueryParameters::new()).unwrap();
        let mut gzip = flate2::read::GzEncoder::new(valid.as_bytes(), flate2::Compression::fast());
        let mut compressed = Vec::new();
        std::io::Read::read_to_end(&mut gzip, &mut compressed).unwrap();
        request
            .send(
                Response::builder()
                    .header(header::CONTENT_TYPE, json)
                    .header(header::CONTENT_ENCODING, "gzip")
                    .body(Full::from(compressed))
                    .unwrap(),
            )
            .unwrap();
        request = next_request(30).await;
        assert_eq!(*snapshot.borrow(), expected);
        for response in [
            Response::builder()
                .header(header::CONTENT_TYPE, json)
                .header(header::CONTENT_ENCODING, "gzip")
                .body(Full::from("[]"))
                .unwrap(),
            reply(204, json, ""),
            reply(500, json, "[]"),
            reply(200, "text/plain", "[]"),
            reply(200, json, "secret"),
            reply(200, json, r#"[{"targets":["new","bad:port"]}]"#),
        ] {
            request.send(response).unwrap();
            request = next_request(30).await;
            assert_eq!(*snapshot.borrow(), expected);
        }
        let _stalled = request;
        request = next_request(61).await;
        assert_eq!(*snapshot.borrow(), expected);
        request.send(reply(200, json, "[]")).unwrap();
        let _pending = next_request(30).await;
        assert!(snapshot.borrow().is_empty());
        drop(trigger);
        time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
