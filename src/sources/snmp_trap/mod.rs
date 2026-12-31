use std::net::SocketAddr;

use chrono::Utc;
use socket2::{Domain, Socket, Type};
use tokio::net::UdpSocket;
use vector_lib::{
    EstimatedJsonEncodedSizeOf,
    config::{LegacyKey, LogNamespace, log_schema},
    configurable::configurable_component,
    internal_event::{ByteSize, BytesReceived, InternalEventHandle as _, Protocol, emit, register},
    lookup::{
        OwnedTargetPath, PathPrefix, event_path,
        lookup_v2::{OptionalValuePath, OwnedSegment},
        owned_value_path, path,
    },
    schema::meaning,
    sensitive_string::SensitiveString,
};
use vrl::value::{Kind, kind::Collection};

use crate::{
    config::{DataType, Resource, SourceConfig, SourceContext, SourceOutput},
    internal_events::{
        SnmpTrapCommunityNotAllowedError, SnmpTrapParseError, SocketBindError,
        SocketEventsReceived, SocketMode, SocketReceiveError, StreamClosedError,
    },
    net,
};

mod parser;

use parser::{ParseError, parse_snmp_trap};

mod field {
    pub(super) const SNMP_VERSION: &str = "snmp_version";
    pub(super) const PDU_TYPE: &str = "pdu_type";
    pub(super) const SOURCE_ADDRESS: &str = "source_address";
    pub(super) const ENTERPRISE_OID: &str = "enterprise_oid";
    pub(super) const AGENT_ADDRESS: &str = "agent_address";
    pub(super) const GENERIC_TRAP: &str = "generic_trap";
    pub(super) const GENERIC_TRAP_NAME: &str = "generic_trap_name";
    pub(super) const SPECIFIC_TRAP: &str = "specific_trap";
    pub(super) const REQUEST_ID: &str = "request_id";
    pub(super) const TRAP_OID: &str = "trap_oid";
    pub(super) const UPTIME: &str = "uptime";
    pub(super) const VARBINDS: &str = "varbinds";
    pub(super) const OID: &str = "oid";
    pub(super) const TYPE: &str = "type";
    pub(super) const VALUE: &str = "value";
    pub(super) const VALUE_BYTES_HEX: &str = "value_bytes_hex";
}

/// Configuration for the `snmp_trap` source.
#[configurable_component(source("snmp_trap", "Receive SNMP traps over UDP."))]
#[derive(Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SnmpTrapConfig {
    /// The IPv4 or IPv6 socket address to listen for SNMP traps on.
    ///
    /// SNMP traps are typically sent to UDP port 162.
    #[configurable(metadata(docs::examples = "0.0.0.0:162"))]
    #[configurable(metadata(docs::examples = "127.0.0.1:1162"))]
    address: SocketAddr,

    /// The size of the receive buffer used for the listening socket.
    ///
    /// This should not typically need to be changed.
    #[configurable(metadata(docs::type_unit = "bytes"))]
    receive_buffer_bytes: Option<usize>,

    /// Overrides the peer host field in the legacy log namespace.
    ///
    /// In the legacy namespace, use event field paths without array indices for metadata.
    /// Metadata keys cannot overlap trap fields or one another.
    /// The value is the peer host's IP address. For example, `192.168.1.1`.
    ///
    /// By default, the [global `log_schema.host_key` option][global_host_key] is used.
    ///
    /// Set to `""` to suppress this key. The Vector namespace always uses `%snmp_trap.host`.
    ///
    /// [global_host_key]: https://vector.dev/docs/reference/configuration/global-options/#log_schema.host_key
    host_key: Option<OptionalValuePath>,

    /// A list of SNMP community strings to accept.
    ///
    /// Omit this option to accept all communities. An empty list rejects all traps.
    /// Vector compares the exact bytes and never adds the community field to the event.
    #[configurable(metadata(docs::examples = "communities_example()"))]
    communities: Option<Vec<SensitiveString>>,

    /// The namespace to use for logs. This overrides the global setting.
    #[configurable(metadata(docs::hidden))]
    #[serde(default)]
    log_namespace: Option<bool>,
}

fn communities_example() -> Vec<String> {
    vec!["public".to_owned()]
}

impl SnmpTrapConfig {
    fn bind_socket(&self) -> std::io::Result<UdpSocket> {
        let socket = Socket::new(
            Domain::for_address(self.address),
            Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        // Traps can queue as soon as bind succeeds, before the source is polled.
        if let Some(size) = self.receive_buffer_bytes
            && let Err(error) = net::set_receive_buffer_size(&socket, size)
        {
            warn!(message = "Failed configuring receive buffer size on UDP socket.", %error);
        }
        socket.set_nonblocking(true)?;
        socket.bind(&self.address.into())?;
        UdpSocket::from_std(socket.into())
    }

    fn host_key(&self) -> Option<OwnedTargetPath> {
        match &self.host_key {
            Some(host_key) => host_key.path.clone().map(OwnedTargetPath::event),
            None => log_schema().host_key_target_path().cloned(),
        }
    }

    fn payload_schema(log_namespace: LogNamespace) -> vector_lib::schema::Definition {
        let varbind_kind = Kind::array(
            Collection::empty().with_unknown(Kind::object(
                Collection::empty()
                    .with_known(field::OID, Kind::bytes())
                    .with_known(field::TYPE, Kind::bytes())
                    .with_known(field::VALUE, Kind::bytes())
                    .with_known(field::VALUE_BYTES_HEX, Kind::bytes().or_undefined()),
            )),
        );

        vector_lib::schema::Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [log_namespace],
        )
        .with_event_field(&owned_value_path!(field::SNMP_VERSION), Kind::bytes(), None)
        .with_event_field(&owned_value_path!(field::PDU_TYPE), Kind::bytes(), None)
        .with_event_field(
            &owned_value_path!(field::SOURCE_ADDRESS),
            Kind::bytes(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::ENTERPRISE_OID),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::AGENT_ADDRESS),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::GENERIC_TRAP),
            Kind::integer().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::GENERIC_TRAP_NAME),
            Kind::bytes().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::SPECIFIC_TRAP),
            Kind::integer().or_undefined(),
            None,
        )
        .with_event_field(
            &owned_value_path!(field::REQUEST_ID),
            Kind::integer().or_undefined(),
            None,
        )
        .with_event_field(&owned_value_path!(field::TRAP_OID), Kind::bytes(), None)
        .with_event_field(&owned_value_path!(field::UPTIME), Kind::integer(), None)
        .with_event_field(&owned_value_path!(field::VARBINDS), varbind_kind, None)
    }

    // InsertIfEmpty checks just the leaf. Inserting "varbinds.host" would
    // replace the entire array. Reserve optional fields for both versions.
    fn validate_legacy_keys(&self, payload: &vector_lib::schema::Definition) -> crate::Result<()> {
        let host_key = self.host_key();
        let keys = [
            host_key.as_ref(),
            log_schema().message_key_target_path(),
            log_schema().source_type_key_target_path(),
            log_schema().timestamp_key_target_path(),
        ];
        for (i, key) in keys.iter().enumerate() {
            let Some(key) = key else { continue };
            let segments = &key.path.segments;
            let Some(OwnedSegment::Field(root)) = segments.first() else {
                return Err(format!("Legacy metadata path {key} must start with a field").into());
            };
            if key.prefix != PathPrefix::Event || segments.iter().any(OwnedSegment::is_index) {
                return Err(
                    format!("Legacy metadata path {key} must contain only event fields").into(),
                );
            }
            if !payload
                .event_kind()
                .at_path(path!(root.as_str()))
                .is_undefined()
            {
                return Err(
                    format!("Legacy metadata path {key} conflicts with SNMP field {root}").into(),
                );
            }
            for other in keys[..i].iter().flatten() {
                if segments.starts_with(&other.path.segments)
                    || other.path.segments.starts_with(segments)
                {
                    return Err(
                        format!("Conflicting legacy metadata paths {key} and {other}").into(),
                    );
                }
            }
        }
        Ok(())
    }

    fn schema_definition(&self, log_namespace: LogNamespace) -> vector_lib::schema::Definition {
        let payload = Self::payload_schema(log_namespace);
        // Vector asks for outputs before build can report a configuration error.
        if log_namespace == LogNamespace::Legacy && self.validate_legacy_keys(&payload).is_err() {
            return payload;
        }
        payload
            .with_source_metadata(
                Self::NAME,
                log_schema()
                    .message_key()
                    .cloned()
                    .map(LegacyKey::InsertIfEmpty),
                &owned_value_path!(meaning::MESSAGE),
                Kind::bytes(),
                Some(meaning::MESSAGE),
            )
            .with_standard_vector_source_metadata()
            .with_source_metadata(
                Self::NAME,
                self.host_key()
                    .map(|key| LegacyKey::InsertIfEmpty(key.path)),
                &owned_value_path!(meaning::HOST),
                Kind::bytes(),
                Some(meaning::HOST),
            )
    }
}

impl Default for SnmpTrapConfig {
    fn default() -> Self {
        Self {
            address: "0.0.0.0:162".parse().unwrap(),
            receive_buffer_bytes: None,
            host_key: None,
            communities: None,
            log_namespace: None,
        }
    }
}

impl_generate_config_from_default!(SnmpTrapConfig);

#[async_trait::async_trait]
#[typetag::serde(name = "snmp_trap")]
impl SourceConfig for SnmpTrapConfig {
    async fn build(&self, cx: SourceContext) -> crate::Result<super::Source> {
        let namespace = cx.log_namespace(self.log_namespace);
        if namespace == LogNamespace::Legacy {
            self.validate_legacy_keys(&Self::payload_schema(namespace))?;
        }
        // Bind while building so that address conflicts fail the configuration load.
        let socket = self.bind_socket().inspect_err(|error| {
            emit(SocketBindError {
                mode: SocketMode::Udp,
                error,
            });
        })?;

        Ok(Box::pin(run(self.clone(), socket, cx)))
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
        vec![Resource::udp(self.address)]
    }

    fn can_acknowledge(&self) -> bool {
        false
    }
}

async fn run(
    config: SnmpTrapConfig,
    socket: UdpSocket,
    mut cx: SourceContext,
) -> Result<(), super::SourceError> {
    let namespace = cx.log_namespace(config.log_namespace);
    let host_key = config.host_key().map(|key| key.path);

    info!(message = "Listening for SNMP traps.", addr = %config.address, r#type = "udp");
    let bytes_received = register(BytesReceived::from(Protocol::UDP));
    // Cover the entire UDP length range, including IPv6 payloads larger than 65,507.
    let mut buf = vec![0; usize::from(u16::MAX)];
    loop {
        let received = tokio::select! {
            biased;
            _ = &mut cx.shutdown => return Ok(()),
            result = socket.recv_from(&mut buf) => result,
        };
        let (size, peer) = match received {
            Ok(result) => result,
            Err(error) => {
                emit(SocketReceiveError {
                    mode: SocketMode::Udp,
                    error: &error,
                });
                return Err(error.into());
            }
        };
        bytes_received.emit(ByteSize(size));
        let mut log = match parse_snmp_trap(&buf[..size], peer, config.communities.as_deref()) {
            Ok(log) => log,
            Err(ParseError::CommunityNotAllowed) => {
                emit(SnmpTrapCommunityNotAllowedError { peer_addr: peer });
                continue;
            }
            Err(error) => {
                emit(SnmpTrapParseError {
                    error_code: error.code(),
                });
                continue;
            }
        };
        emit(SocketEventsReceived {
            mode: SocketMode::Udp,
            byte_size: log.estimated_json_encoded_size_of(),
            count: 1,
        });

        let summary = format!(
            "SNMP trap from {peer}: {}",
            log.get(event_path!(field::TRAP_OID))
                .expect("validated trap has an OID")
                .to_string_lossy()
        );
        namespace.insert_source_metadata(
            SnmpTrapConfig::NAME,
            &mut log,
            log_schema().message_key().map(LegacyKey::InsertIfEmpty),
            path!(meaning::MESSAGE),
            summary,
        );
        namespace.insert_standard_vector_source_metadata(
            &mut log,
            SnmpTrapConfig::NAME,
            Utc::now(),
        );
        namespace.insert_source_metadata(
            SnmpTrapConfig::NAME,
            &mut log,
            host_key.as_ref().map(LegacyKey::InsertIfEmpty),
            path!(meaning::HOST),
            peer.ip().to_string(),
        );
        // Poll the send once so the sender accounts for the trap even if
        // shutdown arrived while we were decoding it.
        tokio::select! {
            biased;
            result = cx.out.send_batch([log]) => {
                if result.is_err() {
                    emit(StreamClosedError { count: 1 });
                    return Ok(());
                }
            }
            _ = &mut cx.shutdown => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "snmp-trap-integration-tests"))]
mod integration_tests;
