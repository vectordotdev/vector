use std::{collections::HashMap, io, net::SocketAddr, num::NonZeroU64, time::Duration};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use bytes::{Buf, Bytes, BytesMut};
use chrono::Utc;
use rmp_serde::{Deserializer, Serializer, decode};
use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use tokio_util::codec::Decoder;
use vector_lib::{
    codecs::{BytesDeserializerConfig, StreamDecodingError},
    config::{LegacyKey, LogNamespace},
    configurable::configurable_component,
    internal_event::emit,
    ipallowlist::IpAllowlistConfig,
    lookup::{OwnedValuePath, lookup_v2::parse_value_path, metadata_path, owned_value_path, path},
    schema::Definition,
};
use vrl::{
    event_path,
    value::{Kind, Value, kind::Collection},
};

use super::util::decompression::{CappedDecoder, max_decompressed_size_bytes};
use super::util::net::{SocketListenAddr, TcpSource, TcpSourceAck, TcpSourceAcker};
use crate::{
    config::{
        DataType, GenerateConfig, Resource, SourceConfig, SourceContext, SourceOutput, UnixOnly,
        log_schema,
    },
    event::{Event, LogEvent},
    internal_events::{FluentMessageDecodeError, FluentMessageReceived},
    tcp::TcpKeepaliveConfig,
    tls::{MaybeTlsSettings, TlsSourceConfig},
};

mod message;
use self::message::{FluentEntry, FluentMessage, FluentRecord, FluentTag, FluentTimestamp};

const HOST: &str = "host";
const TAG: &str = "tag";
const TIMESTAMP: &str = "timestamp";
const TLS_CLIENT_METADATA: &str = "tls_client_metadata";

/// Configuration for the `fluent` source.
#[configurable_component(source("fluent", "Collect logs from a Fluentd or Fluent Bit agent."))]
#[derive(Clone, Debug)]
pub struct FluentConfig {
    #[serde(flatten)]
    mode: FluentMode,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,
}

/// Listening mode for the `fluent` source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(untagged, from = "deser::FluentModeDe", into = "deser::FluentModeDe")]
#[allow(clippy::large_enum_variant)] // just used for configuration
pub enum FluentMode {
    /// Listen on TCP port
    Tcp(FluentTcpConfig),

    /// Listen on unix stream socket
    Unix(UnixOnly<FluentUnixConfig>),
}

/// Serde doesn't provide a way to specify a default tagged variant when deserializing
/// So we use a somewhat arcane setup with an untagged and tagged versions to allow
/// users to not have to specify mode = tcp
///
/// See [serde-rs/serde#2231](https://github.com/serde-rs/serde/issues/2231)
mod deser {
    use serde::{Deserialize, Deserializer, de::Error as _};
    use vector_config::configurable_component;

    use super::{FluentMode, FluentTcpConfig, FluentUnixConfig, UnixOnly};

    /// Explicit listening mode for Fluent.
    #[allow(clippy::large_enum_variant)]
    #[configurable_component]
    #[serde(tag = "mode")]
    #[configurable(metadata(docs::enum_tag_description = "The type of socket to use."))]
    pub(super) enum FluentModeTagged {
        /// Listen on TCP port
        #[serde(rename = "tcp")]
        Tcp(FluentTcpConfig),

        /// Listen on unix stream socket
        #[serde(rename = "unix")]
        Unix(UnixOnly<FluentUnixConfig>),
    }

    /// Fluent accepts an explicit mode or a TCP configuration without a mode tag.
    #[configurable_component]
    #[serde(untagged, deny_unknown_fields)]
    pub(super) enum FluentModeDe {
        /// Explicit TCP or Unix listening mode.
        Tagged(FluentModeTagged),

        // Note: this must be last as serde attempts variants in order.
        /// TCP is the default when mode is omitted.
        Untagged {
            /// Prevent the TCP fallback from also matching an explicit Unix mode.
            #[configurable(metadata(docs::hidden))]
            #[serde(default)]
            mode: DefaultTcpMode,
            #[serde(flatten)]
            config: FluentTcpConfig,
        },
    }

    /// The default TCP mode, which excludes Unix mode from the fallback schema.
    #[configurable_component(no_deser)]
    #[derive(Default)]
    #[serde(rename_all = "snake_case")]
    pub(super) enum DefaultTcpMode {
        /// Listen on TCP port.
        #[default]
        Tcp,
    }

    impl<'de> Deserialize<'de> for DefaultTcpMode {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            // Mode tags must be strings, not Serde's externally tagged object form.
            match String::deserialize(deserializer)?.as_str() {
                "tcp" => Ok(Self::Tcp),
                value => Err(D::Error::unknown_variant(value, &["tcp"])),
            }
        }
    }

    impl From<FluentModeDe> for FluentMode {
        fn from(input: FluentModeDe) -> Self {
            match input {
                FluentModeDe::Tagged(FluentModeTagged::Unix(config)) => Self::Unix(config),
                FluentModeDe::Tagged(FluentModeTagged::Tcp(config))
                | FluentModeDe::Untagged { config, .. } => Self::Tcp(config),
            }
        }
    }

    impl From<FluentMode> for FluentModeDe {
        fn from(mode: FluentMode) -> Self {
            Self::Tagged(match mode {
                FluentMode::Tcp(config) => FluentModeTagged::Tcp(config),
                FluentMode::Unix(config) => FluentModeTagged::Unix(config),
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use vector_config::schema::generate_root_schema;

        use super::*;
        use crate::sources::fluent::FluentConfig;

        fn schema_validator() -> jsonschema::Validator {
            // Generic Rust type names contain angle brackets. URI-escape those in
            // reference fragments for the validator without changing their targets.
            fn escape_references(value: &mut serde_json::Value) {
                match value {
                    serde_json::Value::Object(fields) => {
                        if let Some(serde_json::Value::String(reference)) = fields.get_mut("$ref") {
                            *reference = reference.replace('<', "%3C").replace('>', "%3E");
                        }
                        fields.values_mut().for_each(escape_references);
                    }
                    serde_json::Value::Array(values) => {
                        values.iter_mut().for_each(escape_references);
                    }
                    _ => {}
                }
            }
            let mut schema =
                serde_json::to_value(generate_root_schema::<FluentConfig>().unwrap()).unwrap();
            escape_references(&mut schema);
            jsonschema::validator_for(&schema).unwrap()
        }

        fn parse_with_schema(input: serde_json::Value) -> FluentConfig {
            let validator = schema_validator();
            validator.validate(&input).unwrap();
            let parsed: FluentConfig = serde_json::from_value(input).unwrap();
            validator
                .validate(&serde_json::to_value(&parsed).unwrap())
                .unwrap();
            parsed
        }

        #[test]
        fn schema_and_deserializer_reject_invalid_modes() {
            let validator = schema_validator();
            for input in [
                serde_json::json!({"mode": "udp", "address": "0.0.0.0:2020"}),
                serde_json::json!({"mode": "tcp"}),
                serde_json::json!({"mode": "unix"}),
                serde_json::json!({"mode": "unix", "path": "/foo", "address": "0.0.0.0:24224"}),
                serde_json::json!({"mode": "tcp", "address": "0.0.0.0:24224", "path": "/foo"}),
                serde_json::json!({"mode": {"tcp": null}, "address": "0.0.0.0:24224"}),
                serde_json::json!({"mode": null, "address": "0.0.0.0:24224"}),
                serde_json::json!({"address": "0.0.0.0:2020", "connection_limit": "invalid"}),
            ] {
                assert!(!validator.is_valid(&input), "schema accepted {input}");
                assert!(
                    serde_json::from_value::<FluentConfig>(input.clone()).is_err(),
                    "deserializer accepted {input}"
                );
            }
        }

        #[test]
        fn test_tcp_default_mode() {
            let json_data = serde_json::json!({
                "address": "0.0.0.0:2020",
                "connection_limit": 2
            });

            let parsed = parse_with_schema(json_data);
            assert!(matches!(parsed.mode, FluentMode::Tcp(c) if c.connection_limit.unwrap() == 2));
        }

        #[test]
        fn test_tcp_explicit_mode() {
            let json_data = serde_json::json!({
                "mode": "tcp",
                "address": "0.0.0.0:2020",
                "connection_limit": 2
            });

            let parsed = parse_with_schema(json_data);
            assert!(matches!(parsed.mode, FluentMode::Tcp(c) if c.connection_limit.unwrap() == 2));
        }

        #[test]
        fn test_valid_unix_mode() {
            let json_data = serde_json::json!({
                "mode": "unix",
                "path": "/foo"
            });

            let parsed = parse_with_schema(json_data);
            assert!(
                matches!(parsed.mode, FluentMode::Unix(c) if c.platform_independent().path.to_string_lossy() == "/foo")
            );
        }
    }
}

/// Configuration for the `fluent` TCP source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct FluentTcpConfig {
    address: SocketListenAddr,

    /// The maximum number of TCP connections that are allowed at any given time.
    #[configurable(metadata(docs::type_unit = "connections"))]
    connection_limit: Option<u32>,

    keepalive: Option<TcpKeepaliveConfig>,

    pub permit_origin: Option<IpAllowlistConfig>,

    /// The size of the receive buffer used for each connection.
    ///
    /// This generally should not need to be changed.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    #[configurable(metadata(docs::examples = 65536))]
    receive_buffer_bytes: Option<usize>,

    /// The timeout, in seconds, before a TLS handshake is aborted if it has not completed.
    ///
    /// This bounds how long a connection can hold its slot against `connection_limit`
    /// before the TLS handshake finishes, protecting against clients that open a
    /// connection but never complete (or never start) a handshake.
    #[configurable(metadata(docs::type_unit = "seconds"))]
    tls_handshake_timeout_secs: Option<NonZeroU64>,

    tls: Option<TlsSourceConfig>,
}

impl FluentTcpConfig {
    fn build(
        &self,
        cx: SourceContext,
        log_namespace: LogNamespace,
    ) -> crate::Result<super::Source> {
        let source = FluentSource::new(log_namespace);
        let shutdown_secs = Duration::from_secs(30);
        let tls_config = self.tls.as_ref().map(|tls| tls.tls_config.clone());
        let tls_client_metadata_key = self
            .tls
            .as_ref()
            .and_then(|tls| tls.client_metadata_key.clone())
            .and_then(|k| k.path);
        let tls = MaybeTlsSettings::from_config(tls_config.as_ref(), true)?;
        source.run(
            self.address,
            self.keepalive,
            shutdown_secs,
            tls,
            None, // tls_reloader: not wired for this source
            tls_client_metadata_key,
            self.receive_buffer_bytes,
            None,
            self.tls_handshake_timeout_secs,
            cx.acknowledgements,
            cx,
            self.connection_limit,
            self.permit_origin.clone().map(Into::into),
            FluentConfig::NAME,
            log_namespace,
        )
    }
}

/// Configuration for the `fluent` unix socket source.
#[configurable_component]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct FluentUnixConfig {
    /// The Unix socket path.
    ///
    /// This should be an absolute path.
    #[configurable(metadata(docs::examples = "/path/to/socket"))]
    pub path: std::path::PathBuf,

    /// Unix file mode bits to be applied to the unix socket file as its designated file permissions.
    ///
    /// Note: The file mode value can be specified in any numeric format supported by your configuration
    /// language, but it is most intuitive to use an octal number.
    #[configurable(metadata(docs::examples = 0o777))]
    #[configurable(metadata(docs::examples = 0o600))]
    #[configurable(metadata(docs::examples = 508))]
    pub socket_file_mode: Option<u32>,
}

impl FluentUnixConfig {
    #[cfg(unix)]
    fn build(
        &self,
        cx: SourceContext,
        log_namespace: LogNamespace,
    ) -> crate::Result<super::Source> {
        let source = FluentSource::new(log_namespace);

        crate::sources::util::build_unix_stream_source(
            self.path.clone(),
            self.socket_file_mode,
            source.decoder(),
            move |events, host| source.handle_events_impl(events, &host.into()),
            cx.shutdown,
            cx.out,
        )
    }
}

impl GenerateConfig for FluentConfig {
    fn generate_config() -> serde_json::Value {
        serde_json::to_value(Self {
            mode: FluentMode::Tcp(FluentTcpConfig {
                address: SocketListenAddr::SocketAddr("0.0.0.0:24224".parse().unwrap()),
                keepalive: None,
                permit_origin: None,
                tls: None,
                receive_buffer_bytes: None,
                tls_handshake_timeout_secs: None,
                connection_limit: Some(2),
            }),
            log_namespace: None,
        })
        .unwrap()
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "fluent")]
impl SourceConfig for FluentConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let log_namespace = cx.log_namespace(self.log_namespace);
        match &self.mode {
            FluentMode::Tcp(t) => t.build(cx, log_namespace),
            FluentMode::Unix(u) => u.as_ref().on_unix(
                (cx, log_namespace),
                #[cfg(unix)]
                |config, (cx, log_namespace)| config.build(cx, log_namespace),
            ),
        }
    }

    fn outputs(&self, global_log_namespace: LogNamespace) -> Vec<SourceOutput> {
        let log_namespace = global_log_namespace.merge(self.log_namespace);
        let schema_definition = self.schema_definition(log_namespace);

        vec![SourceOutput::new_maybe_logs(
            DataType::Log,
            schema_definition,
        )]
    }

    fn resources(&self) -> Vec<Resource> {
        match &self.mode {
            FluentMode::Tcp(tcp) => vec![tcp.address.as_tcp_resource()],
            FluentMode::Unix(_) => vec![],
        }
    }

    fn can_acknowledge(&self) -> bool {
        matches!(self.mode, FluentMode::Tcp(_))
    }
}

impl FluentConfig {
    /// Builds the `schema::Definition` for this source using the provided `LogNamespace`.
    fn schema_definition(&self, log_namespace: LogNamespace) -> Definition {
        // `host_key` is only inserted if not present already.
        let host_key = log_schema()
            .host_key()
            .cloned()
            .map(LegacyKey::InsertIfEmpty);

        let tag_key = parse_value_path("tag").ok().map(LegacyKey::Overwrite);

        let tls_client_metadata_path = match &self.mode {
            FluentMode::Tcp(tcp) => tcp
                .tls
                .as_ref()
                .and_then(|tls| tls.client_metadata_key.as_ref())
                .and_then(|k| k.path.clone())
                .map(LegacyKey::Overwrite),
            FluentMode::Unix(_) => None,
        };

        // There is a global and per-source `log_namespace` config.
        // The source config overrides the global setting and is merged here.
        let base_definition = match log_namespace {
            LogNamespace::Legacy => BytesDeserializerConfig.schema_definition(log_namespace),
            // The event is the FluentRecord, so its fields aren't known ahead of time.
            LogNamespace::Vector => Definition::new_with_default_metadata(
                Kind::object(Collection::any()),
                [log_namespace],
            )
            .optional_field(
                &owned_value_path!("message"),
                Kind::any(),
                Some("message"),
            ),
        };
        let schema_definition = base_definition
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                FluentConfig::NAME,
                host_key,
                &owned_value_path!(HOST),
                Kind::bytes(),
                Some("host"),
            )
            .with_source_metadata(
                FluentConfig::NAME,
                tag_key,
                &owned_value_path!(TAG),
                Kind::bytes(),
                None,
            )
            .with_source_metadata(
                FluentConfig::NAME,
                None,
                &owned_value_path!(TIMESTAMP),
                Kind::timestamp(),
                Some("timestamp"),
            )
            .with_source_metadata(
                Self::NAME,
                tls_client_metadata_path,
                &owned_value_path!(TLS_CLIENT_METADATA),
                Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
                None,
            );

        // for metadata that is added to the events dynamically
        match log_namespace {
            LogNamespace::Legacy => schema_definition.unknown_fields(Kind::bytes()),
            LogNamespace::Vector => schema_definition,
        }
    }
}

#[derive(Debug, Clone)]
struct FluentSource {
    log_namespace: LogNamespace,
    legacy_host_key_path: Option<OwnedValuePath>,
}

impl FluentSource {
    fn new(log_namespace: LogNamespace) -> Self {
        Self {
            log_namespace,
            legacy_host_key_path: log_schema().host_key().cloned(),
        }
    }

    fn handle_events_impl(&self, events: &mut [Event], host: &Value) {
        for event in events {
            let log = event.as_mut_log();

            let legacy_host_key = self
                .legacy_host_key_path
                .as_ref()
                .map(LegacyKey::InsertIfEmpty);

            self.log_namespace.insert_source_metadata(
                FluentConfig::NAME,
                log,
                legacy_host_key,
                path!(HOST),
                host.clone(),
            );
        }
    }
}

impl TcpSource for FluentSource {
    type Error = DecodeError;
    type Item = FluentFrame;
    type Decoder = FluentDecoder;
    type Acker = FluentAcker;

    fn decoder(&self) -> Self::Decoder {
        FluentDecoder::new(self.log_namespace)
    }

    fn handle_events(&self, events: &mut [Event], host: SocketAddr) {
        self.handle_events_impl(events, &host.ip().to_string().into());
    }

    fn build_acker(&self, frame: &[Self::Item]) -> Self::Acker {
        FluentAcker::new(frame)
    }
}

#[derive(Debug)]
pub enum DecodeError {
    IO(io::Error),
    Decode(decode::Error),
    UnknownCompression(String),
    UnexpectedValue(rmpv::Value),
    /// The buffered frame grew past the maximum allowed size before a complete
    /// message could be decoded. Emitted to bound memory when a peer declares an
    /// oversized msgpack array/map/string and streams the bytes to force
    /// unbounded buffering.
    FrameTooLarge {
        size: usize,
        max: usize,
    },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::IO(err) => write!(f, "{err}"),
            DecodeError::Decode(err) => write!(f, "{err}"),
            DecodeError::UnknownCompression(compression) => {
                write!(f, "unknown compression: {compression}")
            }
            DecodeError::UnexpectedValue(value) => {
                write!(f, "unexpected msgpack value, ignoring: {value}")
            }
            DecodeError::FrameTooLarge { size, max } => {
                write!(
                    f,
                    "fluent frame exceeds maximum size before decoding: {size} bytes buffered, limit is {max} bytes"
                )
            }
        }
    }
}

impl StreamDecodingError for DecodeError {
    fn can_continue(&self) -> bool {
        match self {
            DecodeError::Decode(_)
            | DecodeError::UnknownCompression(_)
            | DecodeError::UnexpectedValue(_) => true,
            // An oversized partial frame has no framing boundary to resync on, so
            // the connection must be dropped rather than re-decoded in a loop.
            DecodeError::IO(_) | DecodeError::FrameTooLarge { .. } => false,
        }
    }
}

impl From<io::Error> for DecodeError {
    fn from(e: io::Error) -> Self {
        DecodeError::IO(e)
    }
}

impl From<decode::Error> for DecodeError {
    fn from(e: decode::Error) -> Self {
        DecodeError::Decode(e)
    }
}

#[derive(Debug, Clone)]
struct FluentDecoder {
    log_namespace: LogNamespace,
    /// Maximum number of bytes that may be buffered while waiting for a complete
    /// frame. Bounds memory against a peer that declares an oversized msgpack
    /// structure and streams the bytes to force unbounded buffering.
    max_frame_size: usize,
}

impl FluentDecoder {
    fn new(log_namespace: LogNamespace) -> Self {
        Self {
            log_namespace,
            max_frame_size: max_decompressed_size_bytes(),
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Splitting this source routine is deferred to keep the lint cleanup mechanical. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn handle_message(
        &mut self,
        message: Result<FluentMessage, DecodeError>,
        byte_size: usize,
    ) -> Result<Option<(FluentFrame, usize)>, DecodeError> {
        let log_namespace = &self.log_namespace;

        match message? {
            FluentMessage::Message(tag, timestamp, record) => {
                let event = Event::from(FluentEvent {
                    tag,
                    timestamp,
                    record,
                    log_namespace,
                });
                let frame = FluentFrame {
                    events: smallvec![event],
                    chunk: None,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::MessageWithOptions(tag, timestamp, record, options) => {
                let event = Event::from(FluentEvent {
                    tag,
                    timestamp,
                    record,
                    log_namespace,
                });
                let frame = FluentFrame {
                    events: smallvec![event],
                    chunk: options.chunk,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::Forward(tag, entries) => {
                let events = entries
                    .into_iter()
                    .map(|FluentEntry(timestamp, record)| {
                        Event::from(FluentEvent {
                            tag: tag.clone(),
                            timestamp,
                            record,
                            log_namespace,
                        })
                    })
                    .collect();
                let frame = FluentFrame {
                    events,
                    chunk: None,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::ForwardWithOptions(tag, entries, options) => {
                let events = entries
                    .into_iter()
                    .map(|FluentEntry(timestamp, record)| {
                        Event::from(FluentEvent {
                            tag: tag.clone(),
                            timestamp,
                            record,
                            log_namespace,
                        })
                    })
                    .collect();
                let frame = FluentFrame {
                    events,
                    chunk: options.chunk,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::PackedForward(tag, bin) => {
                let mut buf = BytesMut::from(&bin[..]);

                let mut events = smallvec![];
                while let Some(FluentEntry(timestamp, record)) =
                    FluentEntryStreamDecoder.decode(&mut buf)?
                {
                    events.push(Event::from(FluentEvent {
                        tag: tag.clone(),
                        timestamp,
                        record,
                        log_namespace,
                    }));
                }
                let frame = FluentFrame {
                    events,
                    chunk: None,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::PackedForwardWithOptions(tag, bin, options) => {
                let buf = match options.compressed.as_deref() {
                    // Cap the decompressed output so a `gzip` bomb in a single
                    // `PackedForward` message cannot drive unbounded allocation.
                    Some("gzip") => CappedDecoder::gzip(io::Cursor::new(bin.into_vec()))
                        .decompress()
                        .map_err(Into::into),
                    Some("text") | None => Ok(bin.into_vec()),
                    Some(s) => Err(DecodeError::UnknownCompression(s.to_owned())),
                }?;

                let mut buf = BytesMut::from(&buf[..]);

                let mut events = smallvec![];
                while let Some(FluentEntry(timestamp, record)) =
                    FluentEntryStreamDecoder.decode(&mut buf)?
                {
                    events.push(Event::from(FluentEvent {
                        tag: tag.clone(),
                        timestamp,
                        record,
                        log_namespace,
                    }));
                }
                let frame = FluentFrame {
                    events,
                    chunk: options.chunk,
                };
                Ok(Some((frame, byte_size)))
            }
            FluentMessage::Heartbeat(rmpv::Value::Nil) => Ok(None),
            FluentMessage::Heartbeat(value) => Err(DecodeError::UnexpectedValue(value)),
        }
    }
}

impl Decoder for FluentDecoder {
    type Item = (FluentFrame, usize);
    type Error = DecodeError;

    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        loop {
            if src.is_empty() {
                return Ok(None);
            }

            let (byte_size, res) = {
                let mut des = Deserializer::new(io::Cursor::new(&src[..]));

                let res = Deserialize::deserialize(&mut des).map_err(DecodeError::Decode);

                // check for unexpected EOF to indicate that we need more data
                if let Err(DecodeError::Decode(
                    decode::Error::InvalidDataRead(ref custom)
                    | decode::Error::InvalidMarkerRead(ref custom),
                )) = res
                    && custom.kind() == io::ErrorKind::UnexpectedEof
                {
                    // We need more bytes before a full message can be decoded. Bound
                    // the buffer so a peer cannot force unbounded memory growth by
                    // declaring a huge msgpack array/map/string and streaming the
                    // bytes: if the frame has already grown past the limit without
                    // yielding a complete message, drop the connection.
                    if src.len() > self.max_frame_size {
                        return Err(DecodeError::FrameTooLarge {
                            size: src.len(),
                            max: self.max_frame_size,
                        });
                    }
                    return Ok(None);
                }

                (des.position() as usize, res)
            };

            src.advance(byte_size);

            let maybe_item = self.handle_message(res, byte_size).inspect_err(|error| {
                let base64_encoded_message = BASE64_STANDARD.encode(&src[..]);
                emit(FluentMessageDecodeError {
                    error,
                    base64_encoded_message,
                });
            })?;
            if let Some(item) = maybe_item {
                return Ok(Some(item));
            }
        }
    }
}

/// Decoder for decoding `MessagePackEventStream` which are just a stream of Entries
#[derive(Clone, Debug)]
struct FluentEntryStreamDecoder;

impl Decoder for FluentEntryStreamDecoder {
    type Item = FluentEntry;
    type Error = DecodeError;

    #[allow(
        clippy::cast_possible_truncation,
        reason = "Preserve the existing numeric conversion semantics of this source. https://github.com/vectordotdev/vector/issues/23659"
    )]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.is_empty() {
            return Ok(None);
        }
        let (byte_size, res) = {
            let mut des = Deserializer::new(io::Cursor::new(&src[..]));

            // attempt to parse, if we get unexpected EOF, we need more data
            let res = Deserialize::deserialize(&mut des).map_err(DecodeError::Decode);

            if let Err(DecodeError::Decode(decode::Error::InvalidDataRead(ref custom))) = res
                && custom.kind() == io::ErrorKind::UnexpectedEof
            {
                return Ok(None);
            }

            let byte_size = des.position();

            emit(FluentMessageReceived { byte_size });

            (byte_size as usize, res)
        };

        src.advance(byte_size);

        res
    }
}

struct FluentAcker {
    chunks: Vec<String>,
}

impl FluentAcker {
    fn new(frames: &[FluentFrame]) -> Self {
        Self {
            chunks: frames.iter().filter_map(|f| f.chunk.clone()).collect(),
        }
    }
}

impl TcpSourceAcker for FluentAcker {
    fn build_ack(self, ack: TcpSourceAck) -> Option<Bytes> {
        if self.chunks.is_empty() {
            return None;
        }

        let mut buf = Vec::new();
        let mut ser = Serializer::new(&mut buf);
        let mut ack_map = HashMap::new();

        for chunk in self.chunks {
            ack_map.clear();
            if let TcpSourceAck::Ack = ack {
                ack_map.insert("ack", chunk);
            }
            ack_map.serialize(&mut ser).unwrap();
        }
        Some(buf.into())
    }
}

/// Normalized fluent message.
#[derive(Debug, PartialEq)]
struct FluentEvent<'a> {
    tag: FluentTag,
    timestamp: FluentTimestamp,
    record: FluentRecord,
    log_namespace: &'a LogNamespace,
}

impl From<FluentEvent<'_>> for Event {
    fn from(frame: FluentEvent) -> Event {
        LogEvent::from(frame).into()
    }
}

struct FluentFrame {
    events: SmallVec<[Event; 1]>,
    chunk: Option<String>,
}

impl From<FluentFrame> for SmallVec<[Event; 1]> {
    fn from(frame: FluentFrame) -> Self {
        frame.events
    }
}

impl From<FluentEvent<'_>> for LogEvent {
    fn from(frame: FluentEvent) -> LogEvent {
        let FluentEvent {
            tag,
            timestamp,
            record,
            log_namespace,
        } = frame;

        let mut log = LogEvent::default();

        log_namespace.insert_vector_metadata(
            &mut log,
            log_schema().source_type_key(),
            path!("source_type"),
            Value::from_static_str(FluentConfig::NAME),
        );

        match log_namespace {
            LogNamespace::Vector => {
                log.insert(metadata_path!(FluentConfig::NAME, TIMESTAMP), timestamp);
                log.insert(metadata_path!("vector", "ingest_timestamp"), Utc::now());
            }
            LogNamespace::Legacy => {
                log.maybe_insert(log_schema().timestamp_key_target_path(), timestamp);
            }
        }

        log_namespace.insert_source_metadata(
            FluentConfig::NAME,
            &mut log,
            Some(LegacyKey::Overwrite(path!(TAG))),
            path!(TAG),
            tag,
        );

        // The record is the event itself in both namespaces.
        for (key, value) in record {
            let value: Value = value.into();
            log.insert(event_path!(key.as_str()), value);
        }
        log
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use chrono::{DateTime, Utc};
    use rmp_serde::Serializer;
    use serde::Serialize;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::{Duration, error::Elapsed, timeout},
    };
    use tokio_util::codec::Decoder;
    use vector_lib::{assert_event_data_eq, schema::Definition};
    use vrl::event_path;
    use vrl::value::{ObjectMap, Value, kind::Collection};

    use super::{message::FluentMessageOptions, *};
    use crate::{
        SourceSender,
        config::{SourceConfig, SourceContext},
        event::EventStatus,
        test_util::{self, addr::next_addr, trace_init, wait_for_tcp},
    };

    #[test]
    fn generate_config() {
        crate::test_util::test_generate_config::<FluentConfig>();
    }

    // useful references for msgpack:
    // Spec: https://github.com/msgpack/msgpack/blob/master/spec.md
    // Encode to array of bytes: https://kawanet.github.io/msgpack-lite/
    // Decode base64: https://toolslick.com/conversion/data/messagepack-to-json

    fn mock_event(name: &str, timestamp: &str) -> Event {
        Event::Log(LogEvent::from(ObjectMap::from([
            ("message".into(), Value::from(name)),
            (
                log_schema().source_type_key().unwrap().to_string().into(),
                Value::from(FluentConfig::NAME),
            ),
            ("tag".into(), Value::from("tag.name")),
            (
                "timestamp".into(),
                Value::Timestamp(DateTime::parse_from_rfc3339(timestamp).unwrap().into()),
            ),
        ])))
    }

    #[test]
    fn decode_message_mode() {
        //[
        //  "tag.name",
        //  1441588984,
        //  {"message": "bar"},
        //]
        let message: Vec<u8> = vec![
            147, 168, 116, 97, 103, 46, 110, 97, 109, 101, 206, 85, 236, 230, 248, 129, 167, 109,
            101, 115, 115, 97, 103, 101, 163, 98, 97, 114,
        ];

        let expected = mock_event("bar", "2015-09-07T01:23:04Z");
        let got = decode_all(&message).unwrap();
        assert_event_data_eq!(got.0[0], expected);
        assert_eq!(got.1, message.len());
    }

    #[test]
    fn decode_message_mode_vector_namespace() {
        //[
        //  "tag.name",
        //  1441588984,
        //  {"message": "bar"},
        //]
        let message: Vec<u8> = vec![
            147, 168, 116, 97, 103, 46, 110, 97, 109, 101, 206, 85, 236, 230, 248, 129, 167, 109,
            101, 115, 115, 97, 103, 101, 163, 98, 97, 114,
        ];

        let mut decoder = FluentDecoder::new(LogNamespace::Vector);
        let (frame, _) = decoder
            .decode(&mut BytesMut::from(&message[..]))
            .unwrap()
            .unwrap();
        let log = frame.events[0].as_log();

        assert_eq!(
            log.value(),
            &Value::Object(ObjectMap::from([("message".into(), Value::from("bar"))]))
        );
        assert_eq!(
            log.get(vrl::metadata_path!("fluent", "tag")),
            Some(&Value::from("tag.name"))
        );
        assert_eq!(log.get(vrl::metadata_path!("fluent", "record")), None);
    }

    #[test]
    fn decode_message_mode_with_options() {
        //[
        //  "tag.name",
        //   1441588984,
        //   { "message": "bar" },
        //   { "size": 1 }
        //]
        let message: Vec<u8> = vec![
            148, 168, 116, 97, 103, 46, 110, 97, 109, 101, 206, 85, 236, 230, 248, 129, 167, 109,
            101, 115, 115, 97, 103, 101, 163, 98, 97, 114, 129, 164, 115, 105, 122, 101, 1,
        ];

        let expected = mock_event("bar", "2015-09-07T01:23:04Z");
        let got = decode_all(&message).unwrap();
        assert_eq!(got.1, message.len());
        assert_event_data_eq!(got.0[0], expected);
    }

    #[test]
    fn decode_forward_mode() {
        //[
        //    "tag.name",
        //    [
        //        [1441588984, {"message": "foo"}],
        //        [1441588985, {"message": "bar"}],
        //        [1441588986, {"message": "baz"}]
        //    ]
        //]
        let message: Vec<u8> = vec![
            146, 168, 116, 97, 103, 46, 110, 97, 109, 101, 147, 146, 206, 85, 236, 230, 248, 129,
            167, 109, 101, 115, 115, 97, 103, 101, 163, 102, 111, 111, 146, 206, 85, 236, 230, 249,
            129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 114, 146, 206, 85, 236, 230,
            250, 129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 122,
        ];

        let expected = [
            mock_event("foo", "2015-09-07T01:23:04Z"),
            mock_event("bar", "2015-09-07T01:23:05Z"),
            mock_event("baz", "2015-09-07T01:23:06Z"),
        ];
        let got = decode_all(&message).unwrap();

        assert_eq!(got.1, message.len());
        assert_event_data_eq!(got.0[0], expected[0]);
        assert_event_data_eq!(got.0[1], expected[1]);
        assert_event_data_eq!(got.0[2], expected[2]);
    }

    #[test]
    fn decode_forward_mode_with_options() {
        //[
        //    "tag.name",
        //    [
        //        [1441588984, {"message": "foo"}],
        //        [1441588985, {"message": "bar"}],
        //        [1441588986, {"message": "baz"}]
        //    ],
        //    {"size": 3}
        //]
        let message: Vec<u8> = vec![
            147, 168, 116, 97, 103, 46, 110, 97, 109, 101, 147, 146, 206, 85, 236, 230, 248, 129,
            167, 109, 101, 115, 115, 97, 103, 101, 163, 102, 111, 111, 146, 206, 85, 236, 230, 249,
            129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 114, 146, 206, 85, 236, 230,
            250, 129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 122, 129, 164, 115, 105,
            122, 101, 3,
        ];

        let expected = [
            mock_event("foo", "2015-09-07T01:23:04Z"),
            mock_event("bar", "2015-09-07T01:23:05Z"),
            mock_event("baz", "2015-09-07T01:23:06Z"),
        ];

        let got = decode_all(&message).unwrap();

        assert_eq!(got.1, message.len());

        assert_event_data_eq!(got.0[0], expected[0]);
        assert_event_data_eq!(got.0[1], expected[1]);
        assert_event_data_eq!(got.0[2], expected[2]);
    }

    #[test]
    fn decode_packed_forward_mode() {
        //[
        //    "tag.name",
        //    <packed messages>
        //]
        //
        //With packed messages as bin:
        // [1441588984, {"message": "foo"}]
        // [1441588985, {"message": "bar"}]
        // [1441588986, {"message": "baz"}]
        let message: Vec<u8> = vec![
            147, 168, 116, 97, 103, 46, 110, 97, 109, 101, 196, 57, 146, 206, 85, 236, 230, 248,
            129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 102, 111, 111, 146, 206, 85, 236, 230,
            249, 129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 114, 146, 206, 85, 236,
            230, 250, 129, 167, 109, 101, 115, 115, 97, 103, 101, 163, 98, 97, 122, 129, 167, 109,
            101, 115, 115, 97, 103, 101, 163, 102, 111, 111,
        ];

        let expected = [
            mock_event("foo", "2015-09-07T01:23:04Z"),
            mock_event("bar", "2015-09-07T01:23:05Z"),
            mock_event("baz", "2015-09-07T01:23:06Z"),
        ];

        let got = decode_all(&message).unwrap();

        assert_eq!(got.1, message.len());
        assert_event_data_eq!(got.0[0], expected[0]);
        assert_event_data_eq!(got.0[1], expected[1]);
        assert_event_data_eq!(got.0[2], expected[2]);
    }

    //  TODO
    #[test]
    fn decode_compressed_packed_forward_mode() {
        //[
        //    "tag.name",
        //    <packed messages>,
        //    {"compressed": "gzip"}
        //]
        //
        //With gzip'd packed messages as bin:
        // [1441588984, {"message": "foo"}]
        // [1441588985, {"message": "bar"}]
        // [1441588986, {"message": "baz"}]
        let message: Vec<u8> = vec![
            147, 168, 116, 97, 103, 46, 110, 97, 109, 101, 196, 55, 31, 139, 8, 0, 245, 10, 168,
            96, 0, 3, 155, 116, 46, 244, 205, 179, 31, 141, 203, 115, 83, 139, 139, 19, 211, 83,
            23, 167, 229, 231, 79, 2, 9, 253, 68, 8, 37, 37, 22, 129, 133, 126, 33, 11, 85, 1, 0,
            53, 3, 158, 28, 57, 0, 0, 0, 129, 170, 99, 111, 109, 112, 114, 101, 115, 115, 101, 100,
            164, 103, 122, 105, 112,
        ];

        let expected = [
            mock_event("foo", "2015-09-07T01:23:04Z"),
            mock_event("bar", "2015-09-07T01:23:05Z"),
            mock_event("baz", "2015-09-07T01:23:06Z"),
        ];

        let got = decode_all(&message).unwrap();

        assert_eq!(got.1, message.len());
        assert_event_data_eq!(got.0[0], expected[0]);
        assert_event_data_eq!(got.0[1], expected[1]);
        assert_event_data_eq!(got.0[2], expected[2]);
    }

    fn decode_all(message: &[u8]) -> Result<(SmallVec<[Event; 1]>, usize), DecodeError> {
        let mut buf = BytesMut::from(message);

        let mut decoder = FluentDecoder::new(LogNamespace::default());

        let (frame, byte_size) = decoder.decode(&mut buf)?.unwrap();
        Ok((frame.into(), byte_size))
    }

    #[test]
    fn decode_incomplete_frame_requests_more_data() {
        // An array of 2 elements (`0x92`) with a tag string declaring 16 bytes
        // (`0xb0`) but only 4 bytes provided: a valid, incomplete frame. The
        // decoder should ask for more data rather than erroring.
        let partial: Vec<u8> = vec![0x92, 0xb0, b't', b'a', b'g'];
        let mut buf = BytesMut::from(&partial[..]);
        let mut decoder = FluentDecoder::new(LogNamespace::default());
        assert!(matches!(decoder.decode(&mut buf), Ok(None)));
        // The buffer is retained so more bytes can complete the frame.
        assert_eq!(buf.len(), partial.len());
    }

    #[test]
    fn decode_oversized_frame_is_rejected() {
        // Same shape as above (a 2-element array whose string is declared far
        // larger than what has arrived), but with a decoder whose frame cap is
        // tiny. Once the buffer grows past the cap without yielding a complete
        // message, the decoder must refuse to keep buffering and signal a
        // non-recoverable error so the connection is dropped.
        let max_frame_size = 8;
        let partial: Vec<u8> = vec![0x92, 0xb0, b't', b'a', b'g', b'.', b'n', b'a', b'm', b'e'];
        assert!(partial.len() > max_frame_size);

        let mut buf = BytesMut::from(&partial[..]);
        let mut decoder = FluentDecoder {
            log_namespace: LogNamespace::default(),
            max_frame_size,
        };

        let Err(error) = decoder.decode(&mut buf) else {
            panic!("expected FrameTooLarge error, got Ok")
        };
        assert!(
            matches!(error, DecodeError::FrameTooLarge { size, max } if size == partial.len() && max == max_frame_size),
            "unexpected error: {error:?}"
        );
        // A frame-too-large error must terminate the connection.
        assert!(!error.can_continue());
    }

    #[tokio::test]
    async fn ack_delivered_without_chunk() {
        let (result, output) = check_acknowledgements(EventStatus::Delivered, false).await;
        assert!(result.is_err()); // the `_` inside this error is `Elapsed`
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn ack_delivered_with_chunk() {
        let (result, output) = check_acknowledgements(EventStatus::Delivered, true).await;
        assert_eq!(result.unwrap().unwrap(), output.len());
        let expected: Vec<u8> = vec![0x81, 0xa3, 0x61, 0x63]; // { "ack": ...
        assert_eq!(output[..expected.len()], expected);
    }

    #[tokio::test]
    async fn ack_failed_without_chunk() {
        let (result, output) = check_acknowledgements(EventStatus::Rejected, false).await;
        assert_eq!(result.unwrap().unwrap(), output.len());
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn ack_failed_with_chunk() {
        let (result, output) = check_acknowledgements(EventStatus::Rejected, true).await;
        assert_eq!(result.unwrap().unwrap(), output.len());
        let expected: Vec<u8> = vec![0x80]; // { }
        assert_eq!(output, expected);
    }

    async fn check_acknowledgements(
        status: EventStatus,
        with_chunk: bool,
    ) -> (Result<Result<usize, std::io::Error>, Elapsed>, Bytes) {
        trace_init();

        let (sender, recv) = SourceSender::new_test_finalize(status);
        let (_guard, address) = next_addr();
        let source = FluentConfig {
            mode: FluentMode::Tcp(FluentTcpConfig {
                address: address.into(),
                tls: None,
                keepalive: None,
                permit_origin: None,
                receive_buffer_bytes: None,
                tls_handshake_timeout_secs: None,
                connection_limit: None,
            }),
            log_namespace: None,
        }
        .build(SourceContext {
            acknowledgements: true,
            ..SourceContext::new_test(sender, None)
        })
        .await
        .unwrap();
        tokio::spawn(source);
        wait_for_tcp(address).await;

        let msg = uuid::Uuid::new_v4().to_string();
        let tag = uuid::Uuid::new_v4().to_string();
        let req = build_req(&tag, &[("field", &msg)], with_chunk);

        let sender = tokio::spawn(async move {
            let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
            socket.write_all(&req).await.unwrap();

            let mut output = BytesMut::new();
            (
                timeout(Duration::from_millis(250), socket.read_buf(&mut output)).await,
                output,
            )
        });
        let events = test_util::collect_n(recv, 1).await;
        let (result, output) = sender.await.unwrap();

        assert_eq!(events.len(), 1);
        let log = events[0].as_log();
        assert_eq!(log.get(event_path!("field")).unwrap(), &msg.into());
        assert_eq!(
            log.get(event_path!("host")).unwrap(),
            &address.ip().to_string().into()
        );
        assert!(matches!(
            log.get(event_path!("timestamp")).unwrap(),
            Value::Timestamp(_)
        ));
        assert_eq!(log.get(event_path!("tag")).unwrap(), &tag.into());

        (result, output.into())
    }

    fn build_req(tag: &str, fields: &[(&str, &str)], with_chunk: bool) -> Vec<u8> {
        let mut record = FluentRecord::default();
        for (tag, value) in fields {
            record.insert((*tag).into(), rmpv::Value::String((*value).into()).into());
        }
        let chunk = with_chunk.then(|| BASE64_STANDARD.encode(uuid::Uuid::new_v4().as_bytes()));
        let req = FluentMessage::MessageWithOptions(
            tag.into(),
            FluentTimestamp::Unix(Utc::now()),
            record,
            FluentMessageOptions {
                chunk,
                ..Default::default()
            },
        );
        let mut buf = Vec::new();
        req.serialize(&mut Serializer::new(&mut buf)).unwrap();
        buf
    }

    #[test]
    fn output_schema_definition_vector_namespace() {
        let config = FluentConfig {
            mode: FluentMode::Tcp(FluentTcpConfig {
                address: SocketListenAddr::SocketAddr("0.0.0.0:24224".parse().unwrap()),
                tls: None,
                keepalive: None,
                permit_origin: None,
                receive_buffer_bytes: None,
                tls_handshake_timeout_secs: None,
                connection_limit: None,
            }),
            log_namespace: Some(true),
        };

        let definitions = config
            .outputs(LogNamespace::Vector)
            .remove(0)
            .schema_definition(true);

        let expected_definition = Definition::new_with_default_metadata(
            Kind::object(Collection::any()),
            [LogNamespace::Vector],
        )
        .optional_field(&owned_value_path!("message"), Kind::any(), Some("message"))
        .with_metadata_field(
            &owned_value_path!("vector", "source_type"),
            Kind::bytes(),
            None,
        )
        .with_metadata_field(&owned_value_path!("fluent", "tag"), Kind::bytes(), None)
        .with_metadata_field(
            &owned_value_path!("fluent", "timestamp"),
            Kind::timestamp(),
            Some("timestamp"),
        )
        .with_metadata_field(
            &owned_value_path!("vector", "ingest_timestamp"),
            Kind::timestamp(),
            None,
        )
        .with_metadata_field(
            &owned_value_path!("fluent", "host"),
            Kind::bytes(),
            Some("host"),
        )
        .with_metadata_field(
            &owned_value_path!("fluent", "tls_client_metadata"),
            Kind::object(Collection::empty().with_unknown(Kind::bytes())).or_undefined(),
            None,
        );

        assert_eq!(definitions, Some(expected_definition));
    }

    #[test]
    fn output_schema_definition_legacy_namespace() {
        let config = FluentConfig {
            mode: FluentMode::Tcp(FluentTcpConfig {
                address: SocketListenAddr::SocketAddr("0.0.0.0:24224".parse().unwrap()),
                tls: None,
                keepalive: None,
                permit_origin: None,
                receive_buffer_bytes: None,
                tls_handshake_timeout_secs: None,
                connection_limit: None,
            }),
            log_namespace: None,
        };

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
        .with_event_field(&owned_value_path!("tag"), Kind::bytes(), None)
        .with_event_field(&owned_value_path!("timestamp"), Kind::timestamp(), None)
        .with_event_field(&owned_value_path!("host"), Kind::bytes(), Some("host"))
        .unknown_fields(Kind::bytes());

        assert_eq!(definitions, Some(expected_definition));
    }
}

#[cfg(all(test, feature = "fluent-integration-tests"))]
mod integration_tests {
    use std::{fs::File, io::Write, net::SocketAddr, time::Duration};

    use futures::Stream;
    use tokio::time::sleep;
    use vector_lib::event::{Event, EventStatus};
    use vrl::event_path;

    use crate::{
        SourceSender,
        config::{SourceConfig, SourceContext},
        docker::Container,
        sources::fluent::{FluentConfig, FluentMode, FluentTcpConfig},
        test_util::{
            addr::{PortGuard, next_addr, next_addr_for_ip},
            collect_ready,
            components::{SOCKET_PUSH_SOURCE_TAGS, assert_source_compliance},
            random_string, wait_for_tcp,
        },
    };

    const FLUENT_BIT_IMAGE: &str = "fluent/fluent-bit";
    const FLUENT_BIT_TAG: &str = "1.7";
    const FLUENTD_IMAGE: &str = "fluent/fluentd";
    const FLUENTD_TAG: &str = "v1.12";

    fn make_file(name: &str, content: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut file = File::create(dir.path().join(name)).unwrap();
        write!(&mut file, "{content}").unwrap();
        dir
    }

    #[tokio::test]
    async fn fluentbit() {
        test_fluentbit(EventStatus::Delivered).await;
    }

    #[tokio::test]
    async fn fluentbit_rejection() {
        test_fluentbit(EventStatus::Rejected).await;
    }

    async fn test_fluentbit(status: EventStatus) {
        assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async move {
            let (_guard, test_address) = next_addr();
            let (out, source_address, _guard) = source(status).await;

            let dir = make_file(
                "fluent-bit.conf",
                &format!(
                    r"
[SERVICE]
    Grace      0
    Flush      1
    Daemon     off

[INPUT]
    Name       http
    Host       {listen_host}
    Port       {listen_port}

[OUTPUT]
    Name          forward
    Match         *
    Host          host.docker.internal
    Port          {send_port}
    Require_ack_response true
    ",
                    listen_host = test_address.ip(),
                    listen_port = test_address.port(),
                    send_port = source_address.port(),
                ),
            );

            let msg = random_string(64);
            let body = serde_json::json!({ "message": msg });

            let events = Container::new(FLUENT_BIT_IMAGE, FLUENT_BIT_TAG)
                .bind(dir.path().display(), "/fluent-bit/etc")
                .run(async move {
                    wait_for_tcp(test_address).await;
                    reqwest::Client::new()
                        .post(format!("http://{test_address}/"))
                        .header("content-type", "application/json")
                        .body(body.to_string())
                        .send()
                        .await
                        .unwrap();
                    sleep(Duration::from_secs(2)).await;

                    collect_ready(out)
                })
                .await;

            assert_eq!(events.len(), 1);
            let log = events[0].as_log();
            assert_eq!(log["tag"], "http.0".into());
            assert_eq!(log["message"], msg.into());
            assert!(log.get(event_path!("timestamp")).is_some());
            assert!(log.get(event_path!("host")).is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn fluentd() {
        Box::pin(test_fluentd(EventStatus::Delivered, "")).await;
    }

    #[tokio::test]
    async fn fluentd_gzip() {
        Box::pin(test_fluentd(EventStatus::Delivered, "compress gzip")).await;
    }

    #[tokio::test]
    async fn fluentd_rejection() {
        Box::pin(test_fluentd(EventStatus::Rejected, "")).await;
    }

    async fn test_fluentd(status: EventStatus, options: &str) {
        Box::pin(assert_source_compliance(
            &SOCKET_PUSH_SOURCE_TAGS,
            async move {
                let (_guard, test_address) = next_addr();
                let (out, source_address, _guard) = source(status).await;

                let config = format!(
                    r"
<source>
  @type http
  bind {http_host}
  port {http_port}
</source>

<match *>
  @type forward
  <server>
    name  local
    host  host.docker.internal
    port  {port}
  </server>
  <buffer>
    flush_mode immediate
  </buffer>
  require_ack_response true
  ack_response_timeout 1
  {options}
</match>
",
                    http_host = test_address.ip(),
                    http_port = test_address.port(),
                    port = source_address.port(),
                    options = options
                );

                let dir = make_file("fluent.conf", &config);

                let msg = random_string(64);
                let body = serde_json::json!({ "message": msg });

                let events = Container::new(FLUENTD_IMAGE, FLUENTD_TAG)
                    .bind(dir.path().display(), "/fluentd/etc")
                    .run(async move {
                        wait_for_tcp(test_address).await;
                        reqwest::Client::new()
                            .post(format!("http://{test_address}/"))
                            .header("content-type", "application/json")
                            .body(body.to_string())
                            .send()
                            .await
                            .unwrap();
                        sleep(Duration::from_secs(2)).await;
                        collect_ready(out)
                    })
                    .await;

                assert_eq!(events.len(), 1);
                assert_eq!(events[0].as_log()["tag"], "".into());
                assert_eq!(events[0].as_log()["message"], msg.into());
                assert!(events[0].as_log().get(event_path!("timestamp")).is_some());
                assert!(events[0].as_log().get(event_path!("host")).is_some());
            },
        ))
        .await;
    }

    async fn source(
        status: EventStatus,
    ) -> (impl Stream<Item = Event> + Unpin, SocketAddr, PortGuard) {
        let (sender, recv) = SourceSender::new_test_finalize(status);
        let (port_guard, address) =
            next_addr_for_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        tokio::spawn(async move {
            FluentConfig {
                mode: FluentMode::Tcp(FluentTcpConfig {
                    address: address.into(),
                    tls: None,
                    keepalive: None,
                    permit_origin: None,
                    receive_buffer_bytes: None,
                    tls_handshake_timeout_secs: None,
                    connection_limit: None,
                }),
                log_namespace: None,
            }
            .build(SourceContext::new_test(sender, None))
            .await
            .unwrap()
            .await
            .unwrap();
        });
        wait_for_tcp(address).await;
        (recv, address, port_guard)
    }
}
