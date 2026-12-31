use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use chrono::Utc;
use http::StatusCode;
use http_serde;
use notify::{Event as FsEvent, EventKind, RecursiveMode, Watcher as _, recommended_watcher};
use tokio_util::codec::Decoder as _;
use vector_lib::{
    codecs::decoding::{DeserializerConfig, FramingConfig},
    config::{DataType, LegacyKey, LogNamespace},
    configurable::configurable_component,
    lookup::{lookup_v2::OptionalValuePath, owned_value_path, path},
    schema::Definition,
};
use vrl::value::{Kind, kind::Collection};
use warp::http::HeaderMap;

use crate::{
    codecs::{Decoder, DecodingConfig},
    common::http::{ErrorMessage, server_auth::HttpServerAuthConfig},
    config::{Resource, SourceConfig, SourceContext, SourceOutput, watcher::WatcherConfig},
    event::Event,
    http::KeepaliveConfig,
    serde::default_decoding,
    sources::util::{
        HttpSource,
        http::{HttpMethod, add_headers, add_query_parameters},
    },
    tls::{MaybeTlsSettings, PEM_START_MARKER, TlsAcceptorReloader, TlsEnableableConfig},
};
const PATH: &str = "path";
const HEADERS: &str = "headers";
const QUERY_PARAMETERS: &str = "query_parameters";
const HOST: &str = "host";

/// Configuration for the `http_server` source.
#[configurable_component(source("http_server", "Host an HTTP endpoint to receive logs."))]
#[derive(Clone, Debug)]
pub struct SimpleHttpConfig {
    /// The socket address to listen for connections on.
    ///
    /// It _must_ include a port.
    #[configurable(metadata(docs::examples = "0.0.0.0:80"))]
    #[configurable(metadata(docs::examples = "localhost:80"))]
    address: SocketAddr,

    /// A list of HTTP headers to include in the log event.
    ///
    /// Accepts the wildcard (`*`) character for headers matching a specified pattern.
    ///
    /// Specifying "*" results in all headers included in the log event.
    ///
    /// These headers are not included in the JSON payload if a field with a conflicting name exists.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "User-Agent"))]
    #[configurable(metadata(docs::examples = "X-My-Custom-Header"))]
    #[configurable(metadata(docs::examples = "X-*"))]
    #[configurable(metadata(docs::examples = "*"))]
    headers: Vec<String>,

    /// A list of URL query parameters to include in the log event.
    ///
    /// Accepts the wildcard (`*`) character for query parameters matching a specified pattern.
    ///
    /// Specifying "*" results in all query parameters included in the log event.
    ///
    /// These override any values included in the body with conflicting names.
    #[serde(default)]
    #[configurable(metadata(docs::examples = "application"))]
    #[configurable(metadata(docs::examples = "source"))]
    #[configurable(metadata(docs::examples = "param*"))]
    #[configurable(metadata(docs::examples = "*"))]
    query_parameters: Vec<String>,

    /// HTTP authentication configuration.
    ///
    /// Use HTTP authentication with HTTPS only. The authentication credentials are passed as an
    /// HTTP header without any additional encryption beyond what is provided by the transport itself.
    ///
    /// When using the `custom` strategy, the VRL program may write `%field = value` to enrich
    /// authenticated events. These metadata fields are injected into the event body (legacy
    /// namespace) or under `http_server.<field>` in event metadata (Vector namespace).
    auth: Option<HttpServerAuthConfig>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    cors: Option<crate::sources::util::http::cors::CorsConfig>,

    /// Whether or not to treat the configured `path` as an absolute path.
    ///
    /// If set to `true`, only requests using the exact URL path specified in `path` are accepted. Otherwise,
    /// requests sent to a URL path that starts with the value of `path` are accepted.
    ///
    /// With `strict_path` set to `false` and `path` set to `""`, the configured HTTP source accepts requests from
    /// any URL path.
    #[serde(default = "crate::serde::default_true")]
    strict_path: bool,

    /// The URL path on which log event POST requests are sent.
    #[serde(default = "default_path")]
    #[configurable(metadata(docs::examples = "/event/path"))]
    #[configurable(metadata(docs::examples = "/logs"))]
    path: String,

    /// The event key in which the requested URL path used to send the request is stored.
    #[serde(default = "default_path_key")]
    #[configurable(metadata(docs::examples = "vector_http_path"))]
    path_key: OptionalValuePath,

    /// If set, the name of the log field used to add the remote IP to each event
    #[serde(default = "default_host_key")]
    #[configurable(metadata(docs::examples = "hostname"))]
    host_key: OptionalValuePath,

    /// Specifies the action of the HTTP request.
    #[serde(default = "default_http_method")]
    method: HttpMethod,

    /// Specifies the HTTP response status code that will be returned on successful requests.
    #[configurable(metadata(docs::examples = 202))]
    #[configurable(metadata(docs::numeric_type = "uint"))]
    #[serde(with = "http_serde::status_code")]
    #[serde(default = "default_http_response_code")]
    response_code: StatusCode,

    tls: Option<TlsEnableableConfig>,

    framing: Option<FramingConfig>,

    decoding: Option<DeserializerConfig>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,

    #[serde(default)]
    keepalive: KeepaliveConfig,
}

impl SimpleHttpConfig {
    /// Builds the `schema::Definition` for this source using the provided `LogNamespace`.
    fn schema_definition(&self, log_namespace: LogNamespace) -> Definition {
        let mut schema_definition = self
            .decoding
            .as_ref()
            .unwrap_or(&default_decoding())
            .schema_definition(log_namespace)
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                self.path_key.path.clone().map(LegacyKey::InsertIfEmpty),
                &owned_value_path!(PATH),
                Kind::bytes(),
                None,
            )
            // for metadata that is added to the events dynamically from the self.headers
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                None,
                &owned_value_path!(HEADERS),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            )
            // for metadata that is added to the events dynamically from the self.query_parameters
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                None,
                &owned_value_path!(QUERY_PARAMETERS),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            )
            .with_source_metadata(
                SimpleHttpConfig::NAME,
                self.host_key.path.clone().map(LegacyKey::Overwrite),
                &owned_value_path!(HOST),
                Kind::bytes().or_undefined(),
                None,
            )
            .with_standard_vector_source_metadata();

        // For metadata that is added to the events dynamically from config options.
        if log_namespace == LogNamespace::Legacy {
            // Custom auth programs can inject any VRL value, not just bytes; widen the unknown
            // field kind accordingly so schema-aware downstream components don't reject events.
            let unknown_kind = if matches!(self.auth, Some(HttpServerAuthConfig::Custom { .. })) {
                Kind::any()
            } else {
                Kind::bytes()
            };
            schema_definition = schema_definition.unknown_fields(unknown_kind);
        }

        schema_definition
    }

    fn get_decoding_config(&self) -> DecodingConfig {
        let decoding = self.decoding.clone().unwrap_or_else(default_decoding);
        let framing = self
            .framing
            .clone()
            .unwrap_or_else(|| decoding.default_stream_framing());

        DecodingConfig::new(
            framing,
            decoding,
            self.log_namespace.unwrap_or(false).into(),
        )
    }
}

impl Default for SimpleHttpConfig {
    fn default() -> Self {
        Self {
            address: "0.0.0.0:8080".parse().unwrap(),
            headers: Vec::new(),
            query_parameters: Vec::new(),
            tls: None,
            auth: None,
            cors: None,
            path: default_path(),
            path_key: default_path_key(),
            host_key: default_host_key(),
            method: default_http_method(),
            response_code: default_http_response_code(),
            strict_path: true,
            framing: None,
            decoding: Some(default_decoding()),
            log_namespace: None,
            keepalive: KeepaliveConfig::default(),
        }
    }
}

impl_generate_config_from_default!(SimpleHttpConfig);

const fn default_http_method() -> HttpMethod {
    HttpMethod::Post
}

fn default_path() -> String {
    "/".to_string()
}

fn default_path_key() -> OptionalValuePath {
    OptionalValuePath::from(owned_value_path!(PATH))
}

fn default_host_key() -> OptionalValuePath {
    OptionalValuePath::none()
}

const fn default_http_response_code() -> StatusCode {
    StatusCode::OK
}

/// Removes duplicates from the list, and logs a `warn!()` for each duplicate removed.
pub fn remove_duplicates(mut list: Vec<String>, list_name: &str) -> Vec<String> {
    list.sort();

    let mut dedup = false;
    for (idx, name) in list.iter().enumerate() {
        if idx < list.len() - 1 && list[idx] == list[idx + 1] {
            warn!(
                "`{list_name}` configuration contains duplicate entry for `{name}`. Removing duplicate."
            );
            dedup = true;
        }
    }

    if dedup {
        list.dedup();
    }
    list
}

/// Convert [`SocketAddr`] into a string, returning only the IP address.
fn socket_addr_to_ip_string(addr: &SocketAddr) -> String {
    addr.ip().to_string()
}

#[derive(Clone)]
pub enum HttpConfigParamKind {
    Glob(glob::Pattern),
    Exact(String),
}

///
/// # Errors
///
/// Returns an error if a wildcard parameter is not a valid glob pattern.
pub fn build_param_matcher(list: &[String]) -> crate::Result<Vec<HttpConfigParamKind>> {
    list.iter()
        .map(|s| {
            if s.contains('*') {
                Ok(HttpConfigParamKind::Glob(glob::Pattern::new(s)?))
            } else {
                Ok(HttpConfigParamKind::Exact(s.clone()))
            }
        })
        .collect::<crate::Result<Vec<HttpConfigParamKind>>>()
}

impl SimpleHttpConfig {
    /// The source's TLS configuration, if any. Exposed so a wrapping source can build a
    /// [`TlsAcceptorReloader`] and watch the certificate files for rotation.
    #[must_use]
    pub const fn tls_config(&self) -> Option<&TlsEnableableConfig> {
        self.tls.as_ref()
    }

    /// Build the source serving a runtime-swappable TLS acceptor when `tls_reloader` is set.
    ///
    /// # Errors
    ///
    /// Returns an error if the decoder, TLS, authentication, or CORS cannot be built, or if `tls_reloader`
    /// is set but TLS is disabled.
    pub fn build_with_tls_reloader(
        &self,
        cx: SourceContext,
        tls_reloader: Option<TlsAcceptorReloader>,
    ) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        let decoder = self
            .get_decoding_config()
            .build()?
            .with_log_namespace(log_namespace);

        let cors = self
            .cors
            .as_ref()
            .map(|cors| cors.build(self.method.into()))
            .transpose()?;

        let source = SimpleHttpSource {
            headers: build_param_matcher(&remove_duplicates(self.headers.clone(), "headers"))?,
            query_parameters: build_param_matcher(&remove_duplicates(
                self.query_parameters.clone(),
                "query_parameters",
            ))?,
            path_key: self.path_key.clone(),
            host_key: self.host_key.clone(),
            decoder,
            log_namespace,
            cors,
        };
        source.run(
            self.address,
            self.path.as_str(),
            self.method,
            self.response_code,
            self.strict_path,
            self.tls.as_ref(),
            tls_reloader,
            self.auth.as_ref(),
            cx,
            self.keepalive.clone(),
        )
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "http_server")]
impl SourceConfig for SimpleHttpConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let watcher_config = cx
            .extra_context
            .get::<crate::config::watcher::ConfigWatcherEnabled>()
            .and_then(|enabled| enabled.0.as_ref());
        let tls_file_watcher = if let Some(watcher_config) = watcher_config {
            match self
                .tls
                .as_ref()
                .map(|tls| TlsFileWatcher::new(tls, watcher_config))
                .transpose()
            {
                Ok(watcher) => watcher.flatten(),
                Err(error) => {
                    error!(message = "Failed to watch HTTP server TLS files; the source will continue without live TLS reloads.", %error);
                    None
                }
            }
        } else {
            None
        };
        let tls_reloader = if tls_file_watcher.is_some() {
            MaybeTlsSettings::from_config(self.tls.as_ref(), true)?.reloadable_acceptor()?
        } else {
            None
        };
        let source = self.build_with_tls_reloader(cx, tls_reloader.clone())?;

        match (tls_file_watcher, self.tls.clone(), tls_reloader) {
            (Some(watcher), Some(tls_config), Some(reloader)) => Ok(Box::pin(async move {
                let mut source = source;
                let watcher_result = tokio::select! {
                    result = &mut source => return result,
                    result = watcher.reload_loop(tls_config, reloader) => result,
                };
                match watcher_result {
                    Ok(()) => error!(
                        message = "TLS certificate file watcher stopped; the HTTP server will continue without live TLS reloads."
                    ),
                    Err(error) => {
                        error!(message = "TLS certificate file watcher failed; the HTTP server will continue without live TLS reloads.", %error);
                    }
                }
                source.await
            })),
            _ => Ok(source),
        }
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        // There is a global and per-source `log_namespace` config.
        // The source config overrides the global setting and is merged here.
        let log_namespace = global_log_namespace.merge(self.log_namespace);

        let schema_definition = self.schema_definition(log_namespace);

        vec![SourceOutput::new_maybe_logs(
            self.decoding
                .as_ref()
                .map_or(DataType::Log, DeserializerConfig::output_type),
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        vec![Resource::tcp(self.address)]
    }

    fn can_acknowledge(&self) -> bool {
        true
    }
}

/// Watches the directories containing configured TLS files. Watching directories rather than
/// the files themselves keeps the watch alive when certificate managers replace files atomically.
struct TlsWatchPaths {
    files: HashSet<PathBuf>,
    directories: HashSet<PathBuf>,
    pending_paths: HashSet<PathBuf>,
    watch_directory_events: bool,
}

impl TlsWatchPaths {
    fn from_config(tls: &TlsEnableableConfig, watch_directory_events: bool) -> crate::Result<Self> {
        let cwd = std::env::current_dir()?;
        let configured_paths = [
            tls.options.crt_file.as_ref(),
            tls.options.key_file.as_ref(),
            tls.options.ca_file.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter(|path| {
            !path
                .to_str()
                .is_some_and(|path| path.contains(PEM_START_MARKER))
        });

        let mut files = HashSet::new();
        let mut directories = HashSet::new();
        let mut pending_paths = HashSet::new();
        for path in configured_paths {
            let path = if path.is_absolute() {
                path.clone()
            } else {
                cwd.join(path)
            };
            files.extend(normalized_path_forms(&path));
            if let Some(parent) = path.parent() {
                Self::add_watch_directory(parent, &mut directories, &mut pending_paths);
            }
            if let Some(resolved) = resolve_tls_path(&path) {
                files.extend(normalized_path_forms(&resolved.target));
                if let Some(parent) = resolved.target.parent() {
                    Self::add_watch_directory(parent, &mut directories, &mut pending_paths);
                }
                for symlink in resolved.symlinks {
                    files.extend(normalized_path_forms(&symlink));
                    if let Some(parent) = symlink.parent() {
                        Self::add_watch_directory(parent, &mut directories, &mut pending_paths);
                    }
                }
            }
        }

        Ok(Self {
            files,
            directories,
            pending_paths,
            watch_directory_events,
        })
    }

    fn add_watch_directory(
        directory: &std::path::Path,
        directories: &mut HashSet<PathBuf>,
        pending_paths: &mut HashSet<PathBuf>,
    ) {
        let mut candidate = directory.to_path_buf();
        loop {
            if candidate.is_dir() {
                directories.insert(
                    std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone()),
                );
                return;
            }
            pending_paths.extend(normalized_path_forms(&candidate));
            if !candidate.pop() {
                return;
            }
        }
    }

    fn contains_change(&self, event: &FsEvent) -> bool {
        !matches!(event.kind, EventKind::Access(_))
            && event.paths.iter().any(|path| {
                let normalized_paths = normalized_path_forms(path);
                normalized_paths
                    .iter()
                    .any(|path| self.files.contains(path))
                    || normalized_paths
                        .iter()
                        .any(|path| self.pending_paths.contains(path))
                    || (self.watch_directory_events
                        && normalized_paths
                            .iter()
                            .any(|path| self.directories.contains(path)))
                    || (path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("..data"))
                        && normalized_paths.iter().any(|path| {
                            path.parent()
                                .is_some_and(|parent| self.directories.contains(parent))
                        }))
            })
    }
}

struct ResolvedTlsPath {
    target: PathBuf,
    symlinks: HashSet<PathBuf>,
}

/// Resolve symlink chains even when the final file is temporarily absent. Keep every symlink
/// encountered in a path, including directory symlinks, so retargeting any hop is observable.
fn resolve_tls_path(path: &std::path::Path) -> Option<ResolvedTlsPath> {
    let mut candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut symlinks = HashSet::new();

    for _ in 0..40 {
        let components = candidate.components().collect::<Vec<_>>();
        let mut prefix = PathBuf::new();
        let mut next_candidate = None;
        for (index, component) in components.iter().enumerate() {
            prefix.push(component.as_os_str());
            let Ok(metadata) = std::fs::symlink_metadata(&prefix) else {
                break;
            };
            if metadata.file_type().is_symlink() {
                symlinks.insert(prefix.clone());
                let target = std::fs::read_link(&prefix).ok()?;
                let mut resolved = if target.is_absolute() {
                    target
                } else {
                    prefix.parent()?.join(target)
                };
                for remaining in &components[index + 1..] {
                    resolved.push(remaining.as_os_str());
                }
                next_candidate = Some(resolved);
                break;
            }
        }

        if let Some(next_candidate) = next_candidate {
            candidate = next_candidate;
            continue;
        }

        if let Ok(canonical) = std::fs::canonicalize(&candidate) {
            return Some(ResolvedTlsPath {
                target: canonical,
                symlinks,
            });
        }

        let parent = candidate.parent()?;
        let file_name = candidate.file_name()?;
        let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        return Some(ResolvedTlsPath {
            target: parent.join(file_name),
            symlinks,
        });
    }

    None
}

/// Return the original absolute path, its canonical target when it exists, and the path formed
/// from the canonical parent. The last form handles backends such as macOS `FSEvents` that report
/// resolved parent paths while still preserving the symlink path needed to detect replacement.
fn normalized_path_forms(path: &std::path::Path) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    paths.insert(absolute.clone());
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        paths.insert(canonical);
    }
    if let (Some(parent), Some(file_name)) = (absolute.parent(), absolute.file_name())
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
    {
        paths.insert(canonical_parent.join(file_name));
    }
    paths
}

struct TlsFileWatcher {
    watcher: TlsFileSystemWatcher,
    events: tokio::sync::mpsc::Receiver<notify::Result<FsEvent>>,
    watched_directories: HashSet<PathBuf>,
    watch_paths: Arc<RwLock<TlsWatchPaths>>,
}

enum TlsFileSystemWatcher {
    Recommended(notify::RecommendedWatcher),
    Poll(notify::PollWatcher),
}

impl TlsFileSystemWatcher {
    fn watch(&mut self, directory: &std::path::Path) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.watch(directory, RecursiveMode::NonRecursive),
            Self::Poll(watcher) => watcher.watch(directory, RecursiveMode::NonRecursive),
        }
    }

    fn unwatch(&mut self, directory: &std::path::Path) -> notify::Result<()> {
        match self {
            Self::Recommended(watcher) => watcher.unwatch(directory),
            Self::Poll(watcher) => watcher.unwatch(directory),
        }
    }
}

impl TlsFileWatcher {
    fn new(
        tls: &TlsEnableableConfig,
        watcher_config: &WatcherConfig,
    ) -> crate::Result<Option<Self>> {
        if !tls.enabled.unwrap_or(false) {
            return Ok(None);
        }

        let watch_directory_events = matches!(watcher_config, WatcherConfig::PollWatcher(_));
        let watch_paths = TlsWatchPaths::from_config(tls, watch_directory_events)?;
        if watch_paths.files.is_empty() {
            return Ok(None);
        }

        let (event_tx, events) = tokio::sync::mpsc::channel(16);
        let watch_paths = Arc::new(RwLock::new(watch_paths));
        let callback_watch_paths = Arc::clone(&watch_paths);
        let event_handler = move |event: notify::Result<FsEvent>| {
            let is_relevant = match &event {
                Ok(event) => callback_watch_paths
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_change(event),
                Err(_) => true,
            };
            if is_relevant {
                // A full queue already contains a file-change notification, so dropping an
                // additional duplicate still guarantees a reload attempt.
                drop(event_tx.try_send(event));
            }
        };
        let mut watcher = match watcher_config {
            WatcherConfig::RecommendedWatcher => {
                TlsFileSystemWatcher::Recommended(recommended_watcher(event_handler)?)
            }
            WatcherConfig::PollWatcher(interval) => {
                let poll_config = notify::Config::default()
                    .with_poll_interval(Duration::from_secs(*interval))
                    .with_compare_contents(true);
                TlsFileSystemWatcher::Poll(notify::PollWatcher::new(event_handler, poll_config)?)
            }
        };
        let directories = watch_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .directories
            .clone();
        for directory in &directories {
            watcher.watch(directory)?;
        }

        let mut file_watcher = Self {
            watcher,
            events,
            watched_directories: directories,
            watch_paths,
        };
        // Re-resolve symlinks after all initial watches are installed. A target can change
        // between the first path snapshot and registering its parent directories.
        file_watcher.refresh_paths(tls)?;

        Ok(Some(file_watcher))
    }

    fn refresh_paths(&mut self, tls_config: &TlsEnableableConfig) -> crate::Result<()> {
        let watch_directory_events = self
            .watch_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .watch_directory_events;
        let new_paths = TlsWatchPaths::from_config(tls_config, watch_directory_events)?;

        let added_directories = new_paths
            .directories
            .difference(&self.watched_directories)
            .cloned()
            .collect::<Vec<_>>();
        let mut registered_directories = self.watched_directories.clone();
        let mut successfully_added: Vec<PathBuf> = Vec::new();
        for directory in &added_directories {
            if let Err(error) = self.watcher.watch(directory) {
                for added in successfully_added {
                    if let Err(unwatch_error) = self.watcher.unwatch(&added)
                        && !matches!(&unwatch_error.kind, notify::ErrorKind::WatchNotFound)
                    {
                        error!(message = "Failed to roll back a newly watched TLS directory.", %unwatch_error, directory = ?added);
                        registered_directories.insert(added);
                    } else {
                        registered_directories.remove(&added);
                    }
                }
                self.watched_directories = registered_directories;
                return Err(error.into());
            }
            registered_directories.insert(directory.clone());
            successfully_added.push(directory.clone());
        }

        for directory in registered_directories
            .difference(&new_paths.directories)
            .cloned()
            .collect::<Vec<_>>()
        {
            if let Err(error) = self.watcher.unwatch(&directory) {
                if !matches!(&error.kind, notify::ErrorKind::WatchNotFound) {
                    error!(message = "Failed to stop watching an obsolete TLS directory.", %error, directory = ?directory);
                    continue;
                }
                registered_directories.remove(&directory);
            } else {
                registered_directories.remove(&directory);
            }
        }
        self.watched_directories = registered_directories;
        *self
            .watch_paths
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_paths;
        Ok(())
    }

    async fn reload_loop(
        mut self,
        tls_config: TlsEnableableConfig,
        reloader: TlsAcceptorReloader,
    ) -> crate::Result<()> {
        const DEBOUNCE: Duration = Duration::from_secs(1);
        const MAX_DEBOUNCE: Duration = Duration::from_secs(5);

        loop {
            let event = self.events.recv().await.ok_or_else(|| {
                std::io::Error::other("TLS certificate file watcher stopped unexpectedly")
            })?;
            match event {
                Ok(_) => {}
                Err(error) => {
                    error!(message = "TLS certificate file watcher failed.", %error);
                }
            }

            let maximum_deadline = tokio::time::Instant::now() + MAX_DEBOUNCE;
            let mut quiet_deadline = tokio::time::Instant::now() + DEBOUNCE;
            loop {
                match tokio::time::timeout_at(quiet_deadline, self.events.recv()).await {
                    Err(_) => break,
                    Ok(None) => {
                        return Err(std::io::Error::other(
                            "TLS certificate file watcher stopped unexpectedly",
                        )
                        .into());
                    }
                    Ok(Some(Ok(_))) => {
                        quiet_deadline =
                            (tokio::time::Instant::now() + DEBOUNCE).min(maximum_deadline);
                    }
                    Ok(Some(Err(error))) => {
                        error!(message = "TLS certificate file watcher failed.", %error);
                    }
                }
            }

            if let Err(error) = self.refresh_paths(&tls_config) {
                error!(message = "Failed to update watched TLS file targets.", %error);
            }

            match MaybeTlsSettings::from_config(Some(&tls_config), true) {
                Ok(settings) => {
                    if let Some(settings) = settings.tls() {
                        match reloader.reload(settings) {
                            Ok(()) => info!(message = "Reloaded HTTP server TLS certificates."),
                            Err(error) => error!(
                                message = "Failed to reload HTTP server TLS certificates; keeping the active acceptor.",
                                %error,
                            ),
                        }
                    }
                }
                Err(error) => error!(
                    message = "Failed to load updated HTTP server TLS certificates; keeping the active acceptor.",
                    %error,
                ),
            }
        }
    }
}

#[derive(Clone)]
struct SimpleHttpSource {
    headers: Vec<HttpConfigParamKind>,
    query_parameters: Vec<HttpConfigParamKind>,
    path_key: OptionalValuePath,
    host_key: OptionalValuePath,
    decoder: Decoder,
    log_namespace: LogNamespace,
    cors: Option<std::sync::Arc<crate::sources::util::http::CorsPolicy>>,
}

impl HttpSource for SimpleHttpSource {
    fn cors(&self) -> Option<std::sync::Arc<crate::sources::util::http::CorsPolicy>> {
        self.cors.clone()
    }

    fn log_namespace(&self) -> LogNamespace {
        self.log_namespace
    }

    fn name() -> &'static str {
        SimpleHttpConfig::NAME
    }

    /// Enriches the log events with metadata for the `request_path` and for each of the headers.
    /// Non-log events are skipped.
    fn enrich_events(
        &self,
        events: &mut [Event],
        request_path: &str,
        headers: &HeaderMap,
        query_parameters: &HashMap<String, String>,
        source_ip: Option<&SocketAddr>,
    ) {
        let now = Utc::now();
        for event in events.iter_mut() {
            if let Event::Log(log) = event {
                // add request_path to each event
                self.log_namespace.insert_source_metadata(
                    SimpleHttpConfig::NAME,
                    log,
                    self.path_key.path.as_ref().map(LegacyKey::InsertIfEmpty),
                    path!(PATH),
                    request_path.to_owned(),
                );

                self.log_namespace.insert_standard_vector_source_metadata(
                    log,
                    SimpleHttpConfig::NAME,
                    now,
                );

                if let Some(addr) = source_ip {
                    self.log_namespace.insert_source_metadata(
                        SimpleHttpConfig::NAME,
                        log,
                        self.host_key.path.as_ref().map(LegacyKey::Overwrite),
                        path!(HOST),
                        socket_addr_to_ip_string(addr),
                    );
                }
            }
        }

        add_headers(
            events,
            &self.headers,
            headers,
            self.log_namespace,
            SimpleHttpConfig::NAME,
        );

        add_query_parameters(
            events,
            &self.query_parameters,
            query_parameters,
            self.log_namespace,
            SimpleHttpConfig::NAME,
        );
    }

    fn build_events(
        &self,
        body: Bytes,
        _header_map: &HeaderMap,
        _query_parameters: &HashMap<String, String>,
        _request_path: &str,
    ) -> Result<Vec<Event>, ErrorMessage> {
        let mut decoder = self.decoder.clone();
        let mut events = Vec::new();
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&body);

        loop {
            match decoder.decode_eof(&mut bytes) {
                Ok(Some((next, _))) => {
                    events.extend(next);
                }
                Ok(None) => break,
                Err(error) => {
                    // Error is logged / emitted by `vector_lib::codecs::Decoder`, no further
                    // handling is needed here
                    return Err(ErrorMessage::new(
                        StatusCode::BAD_REQUEST,
                        format!("Failed decoding body: {error}"),
                    ));
                }
            }
        }

        Ok(events)
    }

    fn enable_source_ip(&self) -> bool {
        self.host_key.path.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write, net::SocketAddr, pin::Pin, str::FromStr, time::Duration};

    use flate2::{
        Compression,
        write::{GzEncoder, ZlibEncoder},
    };
    use futures::Stream;
    use headers::{Authorization, authorization::Credentials};
    use http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION};
    use openssl::{
        asn1::Asn1Time,
        bn::{BigNum, MsbOption},
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        ssl::{SslConnector, SslMethod, SslVerifyMode},
        x509::X509NameBuilder,
    };
    use similar_asserts::assert_eq;
    use vector_lib::{
        codecs::{
            BytesDecoderConfig, JsonDeserializerConfig,
            decoding::{DeserializerConfig, FramingConfig},
        },
        config::LogNamespace,
        event::LogEvent,
        lookup::{
            OwnedTargetPath, PathPrefix, event_path, lookup_v2::OptionalValuePath,
            owned_value_path, path,
        },
        schema::Definition,
        tls::{MaybeTlsSettings, PEM_START_MARKER, TlsConfig, TlsEnableableConfig, TlsError},
    };
    use vrl::{
        path::ValuePath as _,
        value::{Kind, ObjectMap, kind::Collection},
    };

    #[cfg(unix)]
    use super::{FsEvent, TlsWatchPaths, normalized_path_forms};
    use super::{SimpleHttpConfig, TlsFileWatcher, WatcherConfig, remove_duplicates};
    use crate::{
        SourceSender,
        common::http::server_auth::HttpServerAuthConfig,
        components::validation::prelude::*,
        config::{SourceConfig, SourceContext, log_schema},
        event::{Event, EventStatus, Value},
        http::KeepaliveConfig,
        sources::http_server::HttpMethod,
        test_util::{
            addr::next_addr,
            components::{self, HTTP_PUSH_SOURCE_TAGS, assert_source_compliance},
            spawn_collect_n, wait_for_tcp,
        },
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<SimpleHttpConfig>();
    }

    #[allow(clippy::too_many_arguments)]
    async fn source<'a>(
        headers: Vec<String>,
        query_parameters: Vec<String>,
        path_key: &'a str,
        host_key: &'a str,
        path: &'a str,
        method: &'a str,
        response_code: StatusCode,
        auth: Option<HttpServerAuthConfig>,
        strict_path: bool,
        status: EventStatus,
        acknowledgements: bool,
        framing: Option<FramingConfig>,
        decoding: Option<DeserializerConfig>,
    ) -> (impl Stream<Item = Event> + 'a, SocketAddr) {
        let (sender, recv) = SourceSender::new_test_finalize(status);
        let (_guard, address) = next_addr();
        let path = path.to_owned();
        let host_key = OptionalValuePath::from(owned_value_path!(host_key));
        let path_key = OptionalValuePath::from(owned_value_path!(path_key));
        let mut context = SourceContext::new_test(sender, None);
        context.acknowledgements = acknowledgements;
        let method = match Method::from_str(method).unwrap() {
            Method::GET => HttpMethod::Get,
            _ => HttpMethod::Post,
        };

        tokio::spawn(async move {
            SimpleHttpConfig {
                address,
                headers,
                query_parameters,
                response_code,
                tls: None,
                auth,
                cors: None,
                strict_path,
                path_key,
                host_key,
                path,
                method,
                framing,
                decoding,
                log_namespace: None,
                keepalive: KeepaliveConfig::default(),
            }
            .build(context)
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address)
    }

    async fn send(address: SocketAddr, body: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_headers(address: SocketAddr, body: &str, headers: HeaderMap) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .headers(headers)
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_query(address: SocketAddr, body: &str, query: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}?{query}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_with_path(address: SocketAddr, body: &str, path: &str) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_request(address: SocketAddr, method: &str, body: &str, path: &str) -> u16 {
        let method = Method::from_bytes(method.to_owned().as_bytes()).unwrap();
        reqwest::Client::new()
            .request(method, format!("http://{address}{path}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn send_bytes(address: SocketAddr, body: Vec<u8>, headers: HeaderMap) -> u16 {
        reqwest::Client::new()
            .post(format!("http://{address}/"))
            .headers(headers)
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn spawn_ok_collect_n(
        send: impl std::future::Future<Output = u16> + Send + 'static,
        rx: impl Stream<Item = Event> + Unpin,
        n: usize,
    ) -> Vec<Event> {
        spawn_collect_n(async move { assert_eq!(200, send.await) }, rx, n).await
    }

    #[tokio::test]
    async fn http_multiline_text() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let body = "test body\ntest body 2";

            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 2).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
            assert_eq!(log["http_path"], "/".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body 2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_multiline_text2() {
        //same as above test but with a newline at the end
        let body = "test body\ntest body 2\n";

        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 2).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body 2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_bytes_codec_preserves_newlines() {
        let body = "foo\nbar";

        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                Some(BytesDecoderConfig::new().into()),
                None,
            )
            .await;

            spawn_ok_collect_n(send(addr, body), rx, 1).await
        })
        .await;

        assert_eq!(events.len(), 1);

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "foo\nbar".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_json_parsing() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(400, send(addr, "{").await); //malformed
                    assert_eq!(400, send(addr, r#"{"key"}"#).await); //key without value

                    assert_eq!(200, send(addr, "{}").await); //can be one object or array of objects
                    assert_eq!(200, send(addr, "[{},{},{}]").await);
                },
                rx,
                2,
            )
            .await
        })
        .await;

        assert!(events.remove(1).as_log().get_timestamp().is_some());
        assert!(events.remove(0).as_log().get_timestamp().is_some());
    }

    #[tokio::test]
    async fn http_json_values() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, r#"[{"key":"value"}]"#).await);
                    assert_eq!(200, send(addr, r#"{"key2":"value2"}"#).await);
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key"], "value".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_json_dotted_keys() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, r#"[{"dotted.key":"value"}]"#).await);
                    assert_eq!(
                        200,
                        send(addr, r#"{"nested":{"dotted.key2":"value2"}}"#).await
                    );
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(
                log.get(event_path!("dotted.key")).unwrap(),
                &Value::from("value")
            );
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            let mut map = ObjectMap::new();
            map.insert("dotted.key2".into(), Value::from("value2"));
            assert_eq!(log["nested"], map.into());
        }
    }

    #[tokio::test]
    async fn http_ndjson() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        200,
                        send(addr, r#"[{"key1":"value1"},{"key2":"value2"}]"#).await
                    );

                    assert_eq!(
                        200,
                        send(addr, "{\"key1\":\"value1\"}\n\n{\"key2\":\"value2\"}").await
                    );
                },
                rx,
                4,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_event_metadata(log);
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_event_metadata(log);
        }
    }

    fn assert_event_metadata(log: &LogEvent) {
        assert!(log.get_timestamp().is_some());

        let source_type_key_value = log
            .get((PathPrefix::Event, log_schema().source_type_key().unwrap()))
            .unwrap()
            .to_str_lossy()
            .unwrap();
        assert_eq!(source_type_key_value, SimpleHttpConfig::NAME);
        assert_eq!(log["http_path"], "/".into());
    }

    #[tokio::test]
    async fn http_headers() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let mut headers = HeaderMap::new();
            headers.insert("User-Agent", "test_client".parse().unwrap());
            headers.insert("Upgrade-Insecure-Requests", "false".parse().unwrap());
            headers.insert("X-Test-Header", "true".parse().unwrap());

            let (rx, addr) = source(
                vec![
                    "User-Agent".to_string(),
                    "Upgrade-Insecure-Requests".to_string(),
                    "X-*".to_string(),
                    "AbsentHeader".to_string(),
                ],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_headers(addr, "{\"key1\":\"value1\"}", headers),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["\"User-Agent\""], "test_client".into());
            assert_eq!(log["\"Upgrade-Insecure-Requests\""], "false".into());
            assert_eq!(log["\"x-test-header\""], "true".into());
            assert_eq!(log["AbsentHeader"], Value::Null);
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_headers_wildcard() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let mut headers = HeaderMap::new();
            headers.insert("User-Agent", "test_client".parse().unwrap());
            headers.insert("X-Case-Sensitive-Value", "CaseSensitive".parse().unwrap());
            // Header that conflicts with an existing field.
            headers.insert("key1", "value_from_header".parse().unwrap());

            let (rx, addr) = source(
                vec!["*".to_string()],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_headers(addr, "{\"key1\":\"value1\"}", headers),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["\"user-agent\""], "test_client".into());
            assert_eq!(log["\"x-case-sensitive-value\""], "CaseSensitive".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_query() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![
                    "source".to_string(),
                    "region".to_string(),
                    "absent".to_string(),
                ],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_query(addr, "{\"key1\":\"value1\"}", "source=staging&region=gb"),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["source"], "staging".into());
            assert_eq!(log["region"], "gb".into());
            assert_eq!(log["absent"], Value::Null);
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_query_wildcard() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec!["*".to_string()],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_query(
                    addr,
                    "{\"key1\":\"value1\",\"key2\":\"value2\"}",
                    "source=staging&region=gb&key1=value_from_query",
                ),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value_from_query".into());
            assert_eq!(log["key2"], "value2".into());
            assert_eq!(log["source"], "staging".into());
            assert_eq!(log["region"], "gb".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_gzip_deflate() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let body = "test body";

            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(body.as_bytes()).unwrap();
            let body = encoder.finish().unwrap();

            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(body.as_slice()).unwrap();
            let body = encoder.finish().unwrap();

            let mut headers = HeaderMap::new();
            headers.insert("Content-Encoding", "gzip, deflate".parse().unwrap());

            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_ok_collect_n(send_bytes(addr, body, headers), rx, 1).await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(*log.get_message().unwrap(), "test body".into());
            assert_event_metadata(log);
        }
    }

    #[tokio::test]
    async fn http_rejects_gzip_bomb_with_413() {
        // A modestly-sized gzipped blob of zeros that would expand past the default
        // 100 MiB cap if decompression were unbounded.
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let chunk = [0u8; 8 * 1024];
        for _ in 0..(200 * 1024 * 1024 / chunk.len()) {
            encoder.write_all(&chunk).unwrap();
        }
        let body = encoder.finish().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("Content-Encoding", "gzip".parse().unwrap());

        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(413, send_bytes(addr, body, headers).await);
    }

    #[tokio::test]
    async fn http_path() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "vector_http_path",
                "vector_remote_ip",
                "/event/path",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_ok_collect_n(
                send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path"),
                rx,
                1,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["vector_http_path"], "/event/path".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
    }

    #[tokio::test]
    async fn http_path_no_restriction() {
        let mut events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "vector_http_path",
                "vector_remote_ip",
                "/event",
                "POST",
                StatusCode::OK,
                None,
                false,
                EventStatus::Delivered,
                true,
                None,
                Some(JsonDeserializerConfig::default().into()),
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        200,
                        send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path1").await
                    );
                    assert_eq!(
                        200,
                        send_with_path(addr, "{\"key2\":\"value2\"}", "/event/path2").await
                    );
                },
                rx,
                2,
            )
            .await
        })
        .await;

        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key1"], "value1".into());
            assert_eq!(log["vector_http_path"], "/event/path1".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
        {
            let event = events.remove(0);
            let log = event.as_log();
            assert_eq!(log["key2"], "value2".into());
            assert_eq!(log["vector_http_path"], "/event/path2".into());
            assert!(log.get_timestamp().is_some());
            assert_eq!(
                *log.get_source_type().unwrap(),
                SimpleHttpConfig::NAME.into()
            );
        }
    }

    #[tokio::test]
    async fn http_wrong_path() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "vector_http_path",
            "vector_remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            Some(JsonDeserializerConfig::default().into()),
        )
        .await;

        assert_eq!(
            404,
            send_with_path(addr, "{\"key1\":\"value1\"}", "/event/path").await
        );
    }

    #[tokio::test]
    async fn http_status_code() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async move {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::ACCEPTED,
                None,
                true,
                EventStatus::Delivered,
                true,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(
                        StatusCode::ACCEPTED,
                        send(addr, "{\"key1\":\"value1\"}").await
                    );
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn http_delivery_failure() {
        assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Rejected,
                true,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(400, send(addr, "test body\n").await);
                },
                rx,
                1,
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn ignores_disabled_acknowledgements() {
        let events = assert_source_compliance(&HTTP_PUSH_SOURCE_TAGS, async {
            let (rx, addr) = source(
                vec![],
                vec![],
                "http_path",
                "remote_ip",
                "/",
                "POST",
                StatusCode::OK,
                None,
                true,
                EventStatus::Rejected,
                false,
                None,
                None,
            )
            .await;

            spawn_collect_n(
                async move {
                    assert_eq!(200, send(addr, "test body\n").await);
                },
                rx,
                1,
            )
            .await
        })
        .await;

        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn http_get_method() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            None,
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(200, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_auth_is_missing() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(401, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_auth_is_wrong() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::basic("wrong", "test").0.encode(),
        );
        assert_eq!(401, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn http_get_with_correct_auth() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Basic {
                username: "test".to_string(),
                password: "test".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::basic("test", "test").0.encode(),
        );
        assert_eq!(200, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn returns_401_when_required_bearer_auth_is_missing() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "GET",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        assert_eq!(401, send_request(addr, "GET", "", "/").await);
    }

    #[tokio::test]
    async fn returns_401_when_required_bearer_auth_is_wrong() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::bearer("wrong-token").unwrap().0.encode(),
        );
        assert_eq!(401, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn http_post_with_correct_bearer_auth() {
        components::init_test();
        let (_rx, addr) = source(
            vec![],
            vec![],
            "http_path",
            "remote_ip",
            "/",
            "POST",
            StatusCode::OK,
            Some(HttpServerAuthConfig::Bearer {
                token: "my-token".to_string().into(),
            }),
            true,
            EventStatus::Delivered,
            true,
            None,
            None,
        )
        .await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            Authorization::bearer("my-token").unwrap().0.encode(),
        );
        assert_eq!(200, send_with_headers(addr, "", headers).await);
    }

    #[tokio::test]
    async fn tls_reloader_requires_tls() {
        let reloader =
            MaybeTlsSettings::from_config(Some(&TlsEnableableConfig::test_config()), true)
                .unwrap()
                .reloadable_acceptor()
                .unwrap();
        assert!(reloader.is_some());

        let (sender, _recv) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let result = SimpleHttpConfig::default()
            .build_with_tls_reloader(SourceContext::new_test(sender, None), reloader);
        let error = result.err().expect("must not silently serve plaintext");
        assert!(
            matches!(error.downcast_ref(), Some(TlsError::ReloaderWithoutTls)),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn tls_file_watcher_tracks_certificate_key_and_ca_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let directory = temp_dir.path().to_path_buf();
        let mut tls = TlsEnableableConfig::test_config();
        tls.options.crt_file = Some(directory.join("http-server.crt"));
        tls.options.key_file = Some(directory.join("http-server.key"));
        tls.options.ca_file = Some(directory.join("http-server.ca"));

        let watcher = TlsFileWatcher::new(&tls, &WatcherConfig::RecommendedWatcher)
            .unwrap()
            .expect("file-backed TLS should have a watcher");
        let watch_paths = watcher
            .watch_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for path in [
            directory.join("http-server.crt"),
            directory.join("http-server.key"),
            directory.join("http-server.ca"),
        ] {
            assert!(watch_paths.files.contains(&path));
        }
        assert!(
            watch_paths
                .directories
                .contains(&fs::canonicalize(&directory).unwrap())
        );
    }

    #[test]
    fn tls_file_watcher_supports_poll_mode() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mut tls = TlsEnableableConfig::test_config();
        tls.options.crt_file = Some(temp_dir.path().join("http-server.crt"));
        tls.options.key_file = Some(temp_dir.path().join("http-server.key"));

        let watcher = TlsFileWatcher::new(&tls, &WatcherConfig::PollWatcher(1))
            .unwrap()
            .expect("file-backed TLS should have a watcher");

        let watch_paths = watcher
            .watch_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            watch_paths
                .files
                .contains(tls.options.crt_file.as_ref().unwrap())
        );
        assert!(
            watch_paths
                .files
                .contains(tls.options.key_file.as_ref().unwrap())
        );
    }

    #[test]
    fn tls_file_watcher_skips_inline_pem_material() {
        let mut tls = TlsEnableableConfig::test_config();
        tls.options.crt_file = Some(PEM_START_MARKER.into());
        tls.options.key_file = Some(PEM_START_MARKER.into());
        tls.options.ca_file = Some(PEM_START_MARKER.into());

        assert!(
            TlsFileWatcher::new(&tls, &WatcherConfig::RecommendedWatcher)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn tls_file_watcher_tracks_symlink_targets() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp_dir = tempfile::tempdir().unwrap();
            let link_dir = temp_dir.path().join("links");
            let target_dir = temp_dir.path().join("targets");
            fs::create_dir(&link_dir).unwrap();
            fs::create_dir(&target_dir).unwrap();
            let target = target_dir.join("server.crt");
            fs::write(&target, b"certificate").unwrap();
            let link = link_dir.join("server.crt");
            symlink(&target, &link).unwrap();

            let mut tls = TlsEnableableConfig::test_config();
            tls.options.crt_file = Some(link.clone());
            tls.options.key_file = None;
            tls.options.ca_file = None;
            let mut watcher = TlsFileWatcher::new(&tls, &WatcherConfig::RecommendedWatcher)
                .unwrap()
                .expect("a symlinked TLS file should be watched");
            let paths = watcher
                .watch_paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = fs::canonicalize(target).unwrap();

            assert!(paths.files.contains(&link));
            assert!(paths.files.contains(&target));
            assert!(
                paths
                    .directories
                    .contains(&fs::canonicalize(&link_dir).unwrap())
            );
            assert!(
                paths
                    .directories
                    .contains(&fs::canonicalize(&target_dir).unwrap())
            );

            let target_event =
                FsEvent::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(target);
            assert!(paths.contains_change(&target_event));
            drop(paths);

            let next_target_dir = temp_dir.path().join("next-targets");
            fs::create_dir(&next_target_dir).unwrap();
            let next_target = next_target_dir.join("server.crt");
            fs::remove_file(&link).unwrap();
            symlink(&next_target, &link).unwrap();
            watcher.refresh_paths(&tls).unwrap();

            let paths = watcher
                .watch_paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expected_target = fs::canonicalize(&next_target_dir)
                .unwrap()
                .join("server.crt");
            assert!(paths.files.contains(&expected_target));
            assert!(
                watcher
                    .watched_directories
                    .contains(&fs::canonicalize(next_target_dir).unwrap())
            );
            assert!(
                !watcher
                    .watched_directories
                    .contains(&fs::canonicalize(target_dir).unwrap())
            );
            drop(paths);

            fs::write(&next_target, b"next certificate").unwrap();
            let recreated_target_event =
                FsEvent::new(notify::EventKind::Create(notify::event::CreateKind::File))
                    .add_path(next_target);
            assert!(
                watcher
                    .watch_paths
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_change(&recreated_target_event)
            );
        }
    }

    #[test]
    fn tls_file_watcher_tracks_intermediate_directory_symlinks() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp_dir = tempfile::tempdir().unwrap();
            let link_dir = temp_dir.path().join("links");
            let deploy_dir = temp_dir.path().join("deploy");
            let first_release = temp_dir.path().join("release-1");
            let second_release = temp_dir.path().join("release-2");
            fs::create_dir(&link_dir).unwrap();
            fs::create_dir(&deploy_dir).unwrap();
            fs::create_dir(&first_release).unwrap();
            fs::create_dir(&second_release).unwrap();
            fs::write(first_release.join("server.crt"), b"first certificate").unwrap();
            fs::write(second_release.join("server.crt"), b"second certificate").unwrap();

            let current = deploy_dir.join("current");
            symlink(&first_release, &current).unwrap();
            let certificate_link = link_dir.join("server.crt");
            symlink(current.join("server.crt"), &certificate_link).unwrap();

            let mut tls = TlsEnableableConfig::test_config();
            tls.options.crt_file = Some(certificate_link);
            tls.options.key_file = None;
            tls.options.ca_file = None;
            let mut watcher = TlsFileWatcher::new(&tls, &WatcherConfig::RecommendedWatcher)
                .unwrap()
                .expect("a TLS path through directory symlinks should be watched");

            let paths = watcher
                .watch_paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expected_current = fs::canonicalize(&deploy_dir).unwrap().join("current");
            assert!(paths.files.contains(&expected_current));
            assert!(
                paths
                    .directories
                    .contains(&fs::canonicalize(&deploy_dir).unwrap())
            );
            let retarget_event =
                FsEvent::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(current.clone());
            assert!(paths.contains_change(&retarget_event));
            drop(paths);

            fs::remove_file(&current).unwrap();
            symlink(&second_release, &current).unwrap();
            watcher.refresh_paths(&tls).unwrap();

            let paths = watcher
                .watch_paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                paths
                    .files
                    .contains(&fs::canonicalize(second_release.join("server.crt")).unwrap())
            );
            assert!(
                watcher
                    .watched_directories
                    .contains(&fs::canonicalize(second_release).unwrap())
            );
            assert!(
                !watcher
                    .watched_directories
                    .contains(&fs::canonicalize(first_release).unwrap())
            );
        }
    }

    #[test]
    fn tls_file_watcher_recovers_when_symlink_target_directory_appears() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp_dir = tempfile::tempdir().unwrap();
            let link_dir = temp_dir.path().join("links");
            let deploy_dir = temp_dir.path().join("deploy");
            let releases_dir = temp_dir.path().join("releases");
            fs::create_dir(&link_dir).unwrap();
            fs::create_dir(&deploy_dir).unwrap();
            fs::create_dir(&releases_dir).unwrap();
            let target_dir = releases_dir.join("new-release");
            let target = target_dir.join("server.crt");
            let current = deploy_dir.join("current");
            symlink(&target_dir, &current).unwrap();
            let link = link_dir.join("server.crt");
            symlink(current.join("server.crt"), &link).unwrap();

            let mut tls = TlsEnableableConfig::test_config();
            tls.options.crt_file = Some(link);
            tls.options.key_file = None;
            tls.options.ca_file = None;
            let mut watcher = TlsFileWatcher::new(&tls, &WatcherConfig::RecommendedWatcher)
                .unwrap()
                .expect("a TLS path with a missing symlink target should be watched");

            let paths = watcher
                .watch_paths
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let created_directory_event =
                FsEvent::new(notify::EventKind::Create(notify::event::CreateKind::Folder))
                    .add_path(target_dir.clone());
            let expected_target_dir = fs::canonicalize(&releases_dir).unwrap().join("new-release");
            assert!(paths.pending_paths.contains(&expected_target_dir));
            assert!(paths.contains_change(&created_directory_event));
            drop(paths);

            fs::create_dir(&target_dir).unwrap();
            fs::write(&target, b"certificate").unwrap();
            watcher.refresh_paths(&tls).unwrap();
            assert!(
                watcher
                    .watched_directories
                    .contains(&fs::canonicalize(&target_dir).unwrap())
            );
        }
    }

    #[test]
    fn tls_file_watcher_matches_paths_reported_through_resolved_parents() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let temp_dir = tempfile::tempdir().unwrap();
            let target_dir = temp_dir.path().join("target");
            fs::create_dir(&target_dir).unwrap();
            let configured_dir = temp_dir.path().join("configured");
            symlink(&target_dir, &configured_dir).unwrap();
            let configured_file = configured_dir.join("server.crt");
            fs::write(target_dir.join("server.crt"), b"certificate").unwrap();

            let mut tls = TlsEnableableConfig::test_config();
            tls.options.crt_file = Some(configured_file);
            tls.options.key_file = None;
            tls.options.ca_file = None;
            let paths = TlsWatchPaths::from_config(&tls, false).unwrap();
            let resolved_event_path = fs::canonicalize(target_dir.join("server.crt")).unwrap();
            let event = FsEvent::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
                .add_path(resolved_event_path.clone());

            assert!(
                normalized_path_forms(&target_dir.join("server.crt"))
                    .contains(&resolved_event_path)
            );
            assert!(paths.contains_change(&event));
        }
    }

    #[tokio::test]
    async fn http_server_build_reloads_tls_for_new_connections() {
        let temp_dir = tempfile::tempdir().unwrap();
        let certificate_path = temp_dir.path().join("server.crt");
        let key_path = temp_dir.path().join("server.key");
        let (old_certificate, old_key) = test_certificate("old.example");
        let (new_certificate, new_key) = test_certificate("new.example");
        fs::write(&certificate_path, old_certificate).unwrap();
        fs::write(&key_path, old_key).unwrap();

        let tls_config = TlsEnableableConfig {
            enabled: Some(true),
            options: TlsConfig {
                crt_file: Some(certificate_path.clone()),
                key_file: Some(key_path.clone()),
                ..Default::default()
            },
        };
        let (_guard, address) = next_addr();
        let (sender, _receiver) = SourceSender::new_test_finalize(EventStatus::Delivered);
        let mut context = SourceContext::new_test(sender, None);
        context.extra_context =
            context
                .extra_context
                .with(crate::config::watcher::ConfigWatcherEnabled(Some(
                    WatcherConfig::PollWatcher(1),
                )));
        let source = SimpleHttpConfig {
            address,
            tls: Some(tls_config),
            ..Default::default()
        }
        .build(context)
        .await
        .unwrap();
        let server = tokio::spawn(source);
        wait_for_tcp(address).await;

        assert_eq!(served_common_name(address).await, "old.example");
        // Poll mode must detect file content changes even when a writer preserves the old mtime.
        let certificate_modified = fs::metadata(&certificate_path).unwrap().modified().unwrap();
        let key_modified = fs::metadata(&key_path).unwrap().modified().unwrap();
        fs::write(&certificate_path, new_certificate).unwrap();
        fs::write(&key_path, new_key).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&certificate_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(certificate_modified))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&key_path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(key_modified))
            .unwrap();

        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if served_common_name(address).await == "new.example" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("a fresh connection should observe the rotated TLS certificate");

        server.abort();
    }

    fn test_certificate(common_name: &str) -> (Vec<u8>, Vec<u8>) {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", common_name).unwrap();
        let name = name.build();

        let mut serial = BigNum::new().unwrap();
        serial.rand(128, MsbOption::MAYBE_ZERO, false).unwrap();
        let mut certificate = openssl::x509::X509::builder().unwrap();
        certificate.set_version(2).unwrap();
        certificate
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        certificate.set_subject_name(&name).unwrap();
        certificate.set_issuer_name(&name).unwrap();
        certificate.set_pubkey(&key).unwrap();
        certificate
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        certificate
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        certificate.sign(&key, MessageDigest::sha256()).unwrap();
        (
            certificate.build().to_pem().unwrap(),
            key.private_key_to_pem_pkcs8().unwrap(),
        )
    }

    async fn served_common_name(address: SocketAddr) -> String {
        let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE);
        let mut config = builder.build().configure().unwrap();
        config.set_verify_hostname(false);
        let ssl = config.into_ssl("localhost").unwrap();
        let mut stream = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
        Pin::new(&mut stream).connect().await.unwrap();
        stream
            .ssl()
            .peer_certificate()
            .unwrap()
            .subject_name()
            .entries_by_nid(openssl::nid::Nid::COMMONNAME)
            .next()
            .unwrap()
            .data()
            .to_string()
            .unwrap()
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = SimpleHttpConfig {
            log_namespace: Some(true),
            ..Default::default()
        };

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition =
            Definition::new_with_default_metadata(Kind::bytes(), [LogNamespace::Vector])
                .with_meaning(OwnedTargetPath::event_root(), "message")
                .with_metadata_field(
                    &owned_value_path!("vector", "source_type"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "path"),
                    Kind::bytes(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "headers"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "query_parameters"),
                    Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!(SimpleHttpConfig::NAME, "host"),
                    Kind::bytes().or_undefined(),
                    None,
                )
                .with_metadata_field(
                    &owned_value_path!("vector", "ingest_timestamp"),
                    Kind::timestamp(),
                    None,
                );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = SimpleHttpConfig::default();

        let definitions = config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [LogNamespace::Legacy],
        )
        .with_event_field(
            &owned_value_path!("message"),
            Kind::bytes(),
            Some("message"),
        )
        .with_event_field(&owned_value_path!("source_type"), Kind::bytes(), None)
        .with_event_field(&owned_value_path!("timestamp"), Kind::timestamp(), None)
        .with_event_field(&owned_value_path!("path"), Kind::bytes(), None)
        .with_event_field(
            &owned_value_path!("host"),
            Kind::bytes().or_undefined(),
            None,
        )
        .unknown_fields(Kind::bytes());

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn validate_remove_duplicates() {
        let mut list = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];

        // no duplicates should be identical
        {
            let list_dedup = remove_duplicates(list.clone(), "foo");

            assert_eq!(list, list_dedup);
        }

        list.push("b".to_owned());

        // remove duplicate "b"
        {
            let list_dedup = remove_duplicates(list.clone(), "foo");
            assert_eq!(
                vec![
                    "a".to_owned(),
                    "b".to_owned(),
                    "c".to_owned(),
                    "d".to_owned()
                ],
                list_dedup
            );
        }
    }

    #[test]
    fn inject_auth_enrichment_does_not_clobber_vector_namespace_builtin_fields() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::codecs::BytesDeserializerConfig;
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            cors: None,
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
        };

        let mut log = LogEvent::default();
        // Pre-populate %http_server.path as enrich_events would.
        log.insert(
            (
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("path")),
            ),
            "/real/path",
        );

        let mut events = vec![Event::Log(log)];
        let mut enrichment = ObjectMap::new();
        // Attempt to clobber the built-in `path` field and inject a new field.
        enrichment.insert(KeyString::from("path"), Value::from("/clobbered"));
        enrichment.insert(KeyString::from("tenant_id"), Value::from("t-123"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Log(log) = &events[0] else {
            panic!("expected log event");
        };
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("path")),
            )),
            Some(&Value::from("/real/path")),
            "auth enrichment must not overwrite built-in source metadata"
        );
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            )),
            Some(&Value::from("t-123")),
            "new auth enrichment field must be injected"
        );
    }

    #[test]
    fn inject_auth_enrichment_does_not_overwrite_existing_metadata_in_vector_namespace() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::codecs::BytesDeserializerConfig;
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            cors: None,
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
        };

        let mut log = LogEvent::default();
        // Pre-populate a key (e.g. already written by enrich_events or the decoded event).
        log.insert(
            (
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            ),
            "existing",
        );

        let mut events = vec![Event::Log(log)];
        let mut enrichment = ObjectMap::new();
        enrichment.insert(KeyString::from("tenant_id"), Value::from("auth-value"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Log(log) = &events[0] else {
            panic!("expected log event");
        };
        assert_eq!(
            log.get((
                PathPrefix::Metadata,
                path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),
            )),
            Some(&Value::from("existing")),
            "auth enrichment must not overwrite already-present metadata keys"
        );
    }

    #[test]
    fn inject_auth_enrichment_applies_to_non_log_events_in_vector_namespace() {
        use crate::{codecs::DecodingConfig, sources::util::HttpSource as _};
        use vector_lib::{
            codecs::BytesDeserializerConfig,
            event::{Metric, MetricKind, MetricValue},
        };
        use vrl::value::KeyString;

        let decoder = DecodingConfig::new(
            BytesDecoderConfig::new().into(),
            BytesDeserializerConfig::new().into(),
            LogNamespace::Vector,
        )
        .build()
        .unwrap()
        .with_log_namespace(LogNamespace::Vector);

        let source = super::SimpleHttpSource {
            cors: None,
            headers: vec![],
            query_parameters: vec![],
            path_key: OptionalValuePath::none(),
            host_key: OptionalValuePath::none(),
            decoder,
            log_namespace: LogNamespace::Vector,
        };

        let metric = Metric::new(
            "requests",
            MetricKind::Incremental,
            MetricValue::Counter { value: 1.0 },
        );
        let mut events = vec![Event::Metric(metric)];

        let mut enrichment = ObjectMap::new();
        enrichment.insert(KeyString::from("tenant_id"), Value::from("t-456"));

        source.inject_auth_enrichment(&mut events, enrichment);

        let Event::Metric(metric) = &events[0] else {
            panic!("expected metric event");
        };
        assert_eq!(
            metric
                .metadata()
                .value()
                .get(path!(SimpleHttpConfig::NAME).concat(path!("tenant_id")),),
            Some(&Value::from("t-456")),
            "auth enrichment must be written to non-log event metadata"
        );
    }

    impl ValidatableComponent for SimpleHttpConfig {
        fn validation_configuration() -> ValidationConfiguration {
            let config = Self {
                decoding: Some(DeserializerConfig::Json(JsonDeserializerConfig::default())),
                ..Default::default()
            };

            let log_namespace: LogNamespace = config.log_namespace.unwrap_or(false).into();

            let listen_addr_http = format!("http://{}/", config.address);
            let uri = http::Uri::try_from(&listen_addr_http).expect("should not fail to parse URI");

            let external_resource = ExternalResource::new(
                ResourceDirection::Push,
                HttpResourceConfig::from_parts(uri, Some(config.method.into())),
                config.get_decoding_config(),
            );

            ValidationConfiguration::from_source(
                Self::NAME,
                log_namespace,
                vec![ComponentTestCaseConfig::from_source(
                    config,
                    None,
                    Some(external_resource),
                )],
            )
        }
    }

    register_validatable_component!(SimpleHttpConfig);
}
