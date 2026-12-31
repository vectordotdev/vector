use std::{
    collections::BTreeMap,
    net::SocketAddr,
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use snmp2::{MessageType, Oid, Pdu, Value, Version, asn1, snmp};
use tokio::{
    net::UdpSocket,
    time::{Instant, advance},
};
use vector_lib::EstimatedJsonEncodedSizeOf;

use super::{
    SnmpConfig,
    config::{BuildError, FieldConfig, parse_endpoint},
    next_poll, poll_timer,
    poller::{PollError, PollOutcome},
};
use crate::{
    SourceSender,
    config::{SourceConfig, SourceContext},
    event::{Event, Metric, MetricValue},
    shutdown::ShutdownSignal,
    test_util::components::{
        COMPONENT_ERROR_TAGS, PULL_SOURCE_TAGS, run_and_assert_source_compliance,
        run_and_assert_source_error,
    },
};

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<SnmpConfig>();
}

fn parse(yaml: &str) -> SnmpConfig {
    serde_yaml::from_str(yaml).expect("config should parse")
}

#[test]
fn parses_full_config() {
    let config = parse(
        r#"
endpoints: ["udp://10.0.0.1:161", "10.0.0.2"]
scrape_interval_secs: 30
scrape_timeout_secs: 2.5
retries: 1
version: v3
max_repetitions: 25
usm:
  username: monitor
  security_level: auth_priv
  auth_protocol: sha256
  auth_password: authpass123
  privacy_protocol: aes128
  privacy_password: privpass123
  context_name: ctx
namespace: network
endpoint_tag: device
tags:
  site: dc1
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
  - name: sys_name
    oid: .1.3.6.1.2.1.1.5.0
    is_tag: true
  - name: temperature
    oid: 1.3.6.1.4.1.9.9.13.1.3.1.3.1
    scale: 0.1
tables:
  - name: interface
    inherit_tags: [sys_name]
    columns:
      - name: if_descr
        oid: 1.3.6.1.2.1.2.2.1.2
        is_tag: true
      - name: mac
        oid: 1.3.6.1.2.1.2.2.1.6
        is_tag: true
        conversion: hwaddr
      - name: in_octets
        oid: 1.3.6.1.2.1.31.1.1.1.6
      - name: oper_status
        oid: 1.3.6.1.2.1.2.2.1.8
        metric_type: gauge
"#,
    );
    assert_eq!(config.scrape_interval, Duration::from_secs(30));
    assert_eq!(config.scrape_timeout, Duration::from_millis(2500));

    let (agents, plan) = config.prepare().expect("config should be valid");
    assert_eq!(agents.len(), 2);
    assert_eq!(plan.namespace.as_deref(), Some("network"));
    assert_eq!(plan.endpoint_tag.as_deref(), Some("device"));
    assert_eq!(plan.fields.len(), 3);
    assert_eq!(plan.fields[1].oid.arcs(), [1, 3, 6, 1, 2, 1, 1, 5, 0]);
    assert_eq!(plan.tables[0].index_tag.as_deref(), Some("index"));
    assert_eq!(plan.tables[0].columns.len(), 4);
}

#[test]
fn rejects_unknown_fields() {
    let result = serde_yaml::from_str::<SnmpConfig>(
        r#"
endpoints: ["10.0.0.1"]
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
    kind: gauge
"#,
    );
    assert!(result.is_err());
}

/// Returns the error that rejects a config. `Agent` has no `Debug`, so `expect_err` cannot be used.
fn config_error(yaml: &str) -> BuildError {
    parse(yaml)
        .prepare()
        .err()
        .expect("config should be rejected")
}

#[test]
fn rejects_invalid_plans() {
    assert_eq!(config_error("endpoints: [a]"), BuildError::NothingToCollect);

    let error = config_error(
        r#"
endpoints: [a]
fields: [{ name: x, oid: "sysUpTime.0" }]
"#,
    );
    assert!(matches!(error, BuildError::InvalidField { ref path, .. } if path == "fields[0].oid"));

    let error = config_error(
        r"
endpoints: [a]
fields: [{ name: mac, oid: 1.3.6.1, conversion: hwaddr }]
",
    );
    assert!(
        matches!(error, BuildError::InvalidField { ref path, .. } if path == "fields[0].conversion")
    );

    let error = config_error(
        r"
endpoints: [a]
fields: [{ name: n, oid: 1.3.6.1, is_tag: true, scale: 2.0 }]
",
    );
    assert!(
        matches!(error, BuildError::InvalidField { ref path, .. } if path == "fields[0].scale")
    );

    let error = config_error(
        r"
endpoints: [a]
fields: [{ name: uptime, oid: 1.3.6.1 }]
tables:
  - name: t
    inherit_tags: [uptime]
    columns: [{ name: c, oid: 1.3.6.2 }]
",
    );
    assert!(matches!(error, BuildError::InvalidTable { .. }));

    let error = config_error(
        r"
endpoints: [a]
tables: [{ name: t, columns: [] }]
",
    );
    assert!(matches!(error, BuildError::InvalidTable { .. }));

    let error = config_error(
        r"
endpoints: [a]
fields: [{ name: up, oid: 1.3.6.1 }]
",
    );
    assert!(matches!(error, BuildError::InvalidField { ref path, .. } if path == "fields[0].name"));
}

#[test]
fn rejects_tags_that_overwrite_the_row_index() {
    for table in [
        "{ name: t, columns: [{ name: index, oid: 1.3.6.1, is_tag: true }] }",
        "{ name: t, index_tag: row, columns: [{ name: row, oid: 1.3.6.1, is_tag: true }] }",
        "{ name: t, index_tag: sys_name, inherit_tags: [sys_name], columns: [{ name: c, oid: 1.3.6.1 }] }",
    ] {
        let error = config_error(&format!(
            "endpoints: [a]\nfields: [{{ name: sys_name, oid: 1.3.6.2, is_tag: true }}]\ntables: [{table}]"
        ));
        assert!(
            matches!(error, BuildError::InvalidTable { ref reason, .. } if reason.contains("row index")),
            "unexpected error: {error}"
        );
    }

    // A value column does not become a tag, and without an index tag there is nothing to overwrite.
    for table in [
        "{ name: t, columns: [{ name: index, oid: 1.3.6.1 }] }",
        "{ name: t, index_tag: '', columns: [{ name: index, oid: 1.3.6.1, is_tag: true }] }",
    ] {
        parse(&format!("endpoints: [a]\ntables: [{table}]"))
            .prepare()
            .expect("config should be valid");
    }
}

#[test]
fn rejects_tags_that_overwrite_the_endpoint() {
    for collection in [
        "fields: [{ name: device, oid: 1.3.6.1, is_tag: true }]",
        "tables: [{ name: t, index_tag: device, columns: [{ name: c, oid: 1.3.6.1 }] }]",
        "tables: [{ name: t, columns: [{ name: device, oid: 1.3.6.1, is_tag: true }] }]",
    ] {
        assert_eq!(
            config_error(&format!(
                "endpoints: [a]\nendpoint_tag: device\n{collection}"
            )),
            BuildError::EndpointTagConflict {
                tag: "device".to_string()
            }
        );
        // Without an endpoint tag there is nothing to overwrite.
        parse(&format!("endpoints: [a]\nendpoint_tag: ''\n{collection}"))
            .prepare()
            .expect("config should be valid");
    }
}

#[test]
fn rejects_invalid_security() {
    const FIELDS: &str = "fields: [{ name: u, oid: 1.3.6.1 }]\n";

    assert_eq!(
        config_error(&format!("endpoints: [a]\nversion: v3\n{FIELDS}")),
        BuildError::MissingUsm
    );
    assert_eq!(
        config_error(&format!(
            "endpoints: [a]\nversion: v2c\nusm: {{ username: u }}\n{FIELDS}"
        )),
        BuildError::UnexpectedUsm
    );
    assert_eq!(
        config_error(&format!(
            "endpoints: [a]\nversion: v3\ncommunity: c\nusm: {{ username: u, security_level: no_auth_no_priv }}\n{FIELDS}"
        )),
        BuildError::UnexpectedCommunity
    );
    assert!(matches!(
        config_error(&format!(
            "endpoints: [a]\nversion: v3\nusm: {{ username: u, security_level: auth_no_priv }}\n{FIELDS}"
        )),
        BuildError::InvalidUsm { .. }
    ));
    assert!(matches!(
        config_error(&format!(
            "endpoints: [a]\nversion: v3\nusm: {{ username: u, security_level: no_auth_no_priv, auth_protocol: md5 }}\n{FIELDS}"
        )),
        BuildError::InvalidUsm { .. }
    ));
    assert!(matches!(
        config_error(&format!(
            "endpoints: [a]\nversion: v3\nusm: {{ username: u, security_level: auth_priv, auth_protocol: sha1, auth_password: p }}\n{FIELDS}"
        )),
        BuildError::InvalidUsm { .. }
    ));

    let no_auth = parse(&format!(
        "endpoints: [a]\nversion: v3\nusm: {{ username: u, security_level: no_auth_no_priv }}\n{FIELDS}"
    ));
    assert!(
        no_auth.prepare().is_ok(),
        "no_auth_no_priv needs no passwords"
    );
}

#[test]
fn requires_key_extension_for_short_digests() {
    let prepare = |auth: &str, privacy: &str, extra: &str| {
        parse(&format!(
            "endpoints: [a]\nversion: v3\nfields: [{{ name: u, oid: 1.3.6.1 }}]\nusm: {{ username: u, security_level: auth_priv, auth_protocol: {auth}, auth_password: p, privacy_protocol: {privacy}, privacy_password: p{extra} }}"
        ))
        .prepare()
        .map(|_| ())
    };

    for (auth, privacy) in [("sha1", "aes256"), ("md5", "aes192"), ("sha224", "aes256")] {
        let error = prepare(auth, privacy, "").expect_err("key_extension should be required");
        assert!(
            error.to_string().contains("`key_extension` is required"),
            "unexpected error: {error}"
        );
        assert_eq!(
            prepare(auth, privacy, ", key_extension: blumenthal"),
            Ok(())
        );
    }
    assert_eq!(prepare("sha1", "aes128", ""), Ok(()));
    assert_eq!(prepare("sha256", "aes256", ""), Ok(()));
}

#[test]
fn rejects_zero_and_empty_options() {
    const FIELDS: &str = "fields: [{ name: u, oid: 1.3.6.1 }]\n";

    for option in [
        "scrape_interval_secs",
        "scrape_timeout_secs",
        "max_repetitions",
    ] {
        assert_eq!(
            config_error(&format!("endpoints: [a]\n{option}: 0\n{FIELDS}")),
            BuildError::Zero { option }
        );
    }
    assert_eq!(
        config_error(&format!("endpoints: []\n{FIELDS}")),
        BuildError::NoEndpoints
    );
}

#[test]
fn reports_config_errors_during_validation() {
    let config = parse("endpoints: [a]");
    assert_eq!(
        config.validate_structure(),
        Err(vec![BuildError::NothingToCollect.to_string()])
    );
}

#[test]
fn parses_endpoints() {
    let ok = |endpoint: &str| parse_endpoint(endpoint).expect("endpoint should parse");
    assert_eq!(ok("10.0.0.1"), ("10.0.0.1".into(), 161));
    assert_eq!(ok("10.0.0.1:1161"), ("10.0.0.1".into(), 1161));
    assert_eq!(
        ok("udp://router.example.com"),
        ("router.example.com".into(), 161)
    );
    assert_eq!(
        ok("udp://router.example.com:162/"),
        ("router.example.com".into(), 162)
    );
    assert_eq!(ok("[2001:db8::1]"), ("[2001:db8::1]".into(), 161));
    assert_eq!(
        ok("udp://[2001:db8::1]:1161"),
        ("[2001:db8::1]".into(), 1161)
    );

    for bad in [
        "tcp://10.0.0.1",
        "udp://",
        "10.0.0.1:0",
        "10.0.0.1:x",
        "[::1",
        "udp://10.0.0.1/path",
        "2001:db8::1",
        "udp://public@10.0.0.1:161",
        "udp://public@10.0.0.1",
        "public@[::1]:161",
    ] {
        assert!(parse_endpoint(bad).is_err(), "{bad} should be rejected");
    }

    // Credentials are rejected without repeating them, even if the endpoint is malformed.
    for endpoint in [
        "udp://user:s3cret@10.0.0.1",
        "s3cret@10.0.0.1:x",
        "tcp://s3cret@10.0.0.1/path",
        "udp://s3cret @",
    ] {
        let error = parse_endpoint(endpoint)
            .expect_err("credentials are rejected")
            .to_string();
        assert!(
            error.contains("credentials are not allowed") && !error.contains("s3cret"),
            "unexpected error: {error}"
        );
    }
}

// A minimal SNMP agent for end-to-end tests.

type Mib = BTreeMap<Vec<u64>, Value<'static>>;

fn oid(text: &str) -> Vec<u64> {
    text.split('.').map(|arc| arc.parse().unwrap()).collect()
}

fn test_mib() -> Mib {
    let mut mib = Mib::new();
    mib.insert(oid("1.3.6.1.2.1.1.3.0"), Value::Timeticks(123_456));
    mib.insert(oid("1.3.6.1.2.1.1.5.0"), Value::OctetString(b"router1"));
    mib.insert(oid("1.3.6.1.4.1.1.1.0"), Value::Integer(235));
    for (index, name, mac, octets, status) in [
        (1, "lo", &[0; 6], 1000, 1),
        (2, "eth0", &[0x00, 0x1a, 0x2b, 0x3c, 0x4d, 0x5e], 5000, 2),
    ] {
        mib.insert(
            oid(&format!("1.3.6.1.2.1.2.2.1.2.{index}")),
            Value::OctetString(name.as_bytes()),
        );
        mib.insert(
            oid(&format!("1.3.6.1.2.1.2.2.1.6.{index}")),
            Value::OctetString(mac),
        );
        mib.insert(
            oid(&format!("1.3.6.1.2.1.2.2.1.8.{index}")),
            Value::Integer(status),
        );
        mib.insert(
            oid(&format!("1.3.6.1.2.1.31.1.1.1.6.{index}")),
            Value::Counter64(octets),
        );
    }
    mib.insert(oid("1.3.6.1.2.1.2.2.1.10.1"), Value::Counter32(1));
    // The second row of this column cannot be decoded.
    mib.insert(oid("1.3.6.1.4.1.1.3.1"), Value::OctetString(b"a"));
    mib.insert(oid("1.3.6.1.4.1.1.3.2"), Value::OctetString(UNREADABLE));
    mib.insert(oid("1.3.6.1.4.1.1.3.3"), Value::OctetString(b"c"));
    // This column can be read completely, but the object after it cannot.
    mib.insert(oid("1.3.6.1.4.1.1.4.1"), Value::Integer(1));
    mib.insert(oid("1.3.6.1.4.1.1.5.1"), Value::OctetString(UNREADABLE));
    mib
}

/// Encodes one variable binding, which `snmp2` can only do as part of a whole message.
///
/// Everything the fake agent serves is short enough for one-byte lengths. Integers are written at
/// full width, and `Pdu::to_bytes` shortens them when it encodes the message.
fn encode_varbind(oid: &[u64], value: &Value<'_>) -> Vec<u8> {
    fn field(tag: u8, content: &[u8]) -> Vec<u8> {
        let len = u8::try_from(content.len()).expect("length should fit in one byte");
        assert!(len < 0x80, "length should fit in one byte");
        [&[tag, len], content].concat()
    }

    let oid = Oid::from(oid).expect("OID should be valid");
    let value = match value {
        Value::Integer(n) => field(asn1::TYPE_INTEGER, &n.to_be_bytes()),
        Value::OctetString(bytes) => field(asn1::TYPE_OCTETSTRING, bytes),
        Value::Counter32(n) => field(snmp::TYPE_COUNTER32, &i64::from(*n).to_be_bytes()),
        Value::Timeticks(n) => field(snmp::TYPE_TIMETICKS, &i64::from(*n).to_be_bytes()),
        Value::Counter64(n) => field(snmp::TYPE_COUNTER64, &n.to_be_bytes()),
        Value::EndOfMibView => field(snmp::SNMP_ENDOFMIBVIEW, &[]),
        Value::NoSuchObject => field(snmp::SNMP_NOSUCHOBJECT, &[]),
        other => panic!("the fake agent cannot encode {other:?}"),
    };
    let name = field(asn1::TYPE_OBJECTIDENTIFIER, oid.as_bytes());
    field(asn1::TYPE_SEQUENCE, &[name, value].concat())
}

fn encode_response(
    request: &Pdu<'_>,
    error_status: u32,
    error_index: u32,
    varbinds: &[u8],
) -> Vec<u8> {
    let mut response = request.clone();
    response.message_type = MessageType::Response;
    response.error_status = error_status;
    response.error_index = error_index;
    response.varbinds = snmp2::Varbinds::from_bytes(varbinds);
    let mut bytes = response.to_bytes().expect("response should encode");
    // Change the type here, because `Pdu` cannot encode a value that it cannot decode.
    let mut position = 0;
    while let Some(found) = bytes[position..]
        .windows(UNREADABLE.len())
        .position(|window| window == UNREADABLE)
    {
        position += found;
        bytes[position - 2] = UNSUPPORTED_TYPE;
        position += UNREADABLE.len();
    }
    bytes
}

/// The fake agent sends this value with a type that `snmp2` does not support.
const UNREADABLE: &[u8] = b"unreadable";

/// The obsolete `UInteger32` type.
const UNSUPPORTED_TYPE: u8 = 0x47;

/// The fake agent answers `tooBig` to a GET for more OIDs than this.
const MAX_OIDS_PER_RESPONSE: usize = 4;

/// OIDs under this prefix make the fake agent answer with an error status.
const ERROR_SUBTREE: &[u64] = &[1, 3, 6, 1, 4, 1, 66666];

/// Finds the first object after `oid`.
fn next_object<'a>(mib: &'a Mib, oid: &[u64]) -> Option<(&'a Vec<u64>, &'a Value<'static>)> {
    mib.range::<[u64], _>((Excluded(oid), Unbounded)).next()
}

/// Builds the response to one request, or `None` to stay silent.
fn answer(mib: &Mib, community: &[u8], request: &[u8]) -> Option<Vec<u8>> {
    let pdu = Pdu::from_bytes(request).ok()?;
    if pdu.community != community {
        return None;
    }
    let is_v1 = pdu.version().ok()? == Version::V1;
    let requested: Vec<Vec<u64>> = pdu
        .varbinds
        .clone()
        .map(|(oid, _)| oid.iter().unwrap().collect())
        .collect();

    // Requests under this subtree fail, like a broken agent subsystem.
    if requested.iter().any(|oid| oid.starts_with(ERROR_SUBTREE)) {
        return Some(encode_response(&pdu, snmp::ERRSTATUS_GENERR, 1, &[]));
    }

    let mut varbinds = Vec::new();
    match pdu.message_type {
        MessageType::GetRequest if requested.len() > MAX_OIDS_PER_RESPONSE => {
            return Some(encode_response(&pdu, snmp::ERRSTATUS_TOOBIG, 0, &[]));
        }
        MessageType::GetRequest => {
            for (position, oid) in (1..).zip(&requested) {
                match mib.get(oid) {
                    Some(value) => varbinds.extend(encode_varbind(oid, value)),
                    // SNMPv1 fails the whole request and points at the first unknown OID.
                    None if is_v1 => {
                        let status = snmp::ERRSTATUS_NOSUCHNAME;
                        return Some(encode_response(&pdu, status, position, &[]));
                    }
                    None => varbinds.extend(encode_varbind(oid, &Value::NoSuchObject)),
                }
            }
        }
        MessageType::GetNextRequest => {
            for (position, oid) in (1..).zip(&requested) {
                match next_object(mib, oid) {
                    Some((next, value)) => varbinds.extend(encode_varbind(next, value)),
                    None if is_v1 => {
                        let status = snmp::ERRSTATUS_NOSUCHNAME;
                        return Some(encode_response(&pdu, status, position, &[]));
                    }
                    None => varbinds.extend(encode_varbind(oid, &Value::EndOfMibView)),
                }
            }
        }
        MessageType::GetBulkRequest => {
            let mut cursor = &requested[0];
            // For GETBULK, the error index field carries max-repetitions.
            for _ in 0..pdu.error_index {
                let Some((next, value)) = next_object(mib, cursor) else {
                    varbinds.extend(encode_varbind(cursor, &Value::EndOfMibView));
                    break;
                };
                varbinds.extend(encode_varbind(next, value));
                cursor = next;
            }
        }
        _ => return None,
    }
    Some(encode_response(&pdu, snmp::ERRSTATUS_NOERROR, 0, &varbinds))
}

pub(super) async fn spawn_agent(community: &'static [u8]) -> SocketAddr {
    spawn_counting_agent(community).await.0
}

/// Spawns an agent, and returns its address and the number of bytes it has sent.
async fn spawn_counting_agent(community: &'static [u8]) -> (SocketAddr, Arc<AtomicUsize>) {
    let sent_bytes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sent_bytes);
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let mib = test_mib();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_535];
        loop {
            let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                return;
            };
            if let Some(response) = answer(&mib, community, &buf[..len]) {
                counter.fetch_add(response.len(), Ordering::Relaxed);
                _ = socket.send_to(&response, peer).await;
            }
        }
    });
    (address, sent_bytes)
}

fn agent_config(address: SocketAddr, version: &str) -> SnmpConfig {
    parse(&format!(
        r#"
endpoints: ["udp://{address}"]
version: {version}
community: secret
max_repetitions: 3
tags:
  site: dc1
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
  - name: sys_name
    oid: 1.3.6.1.2.1.1.5.0
    is_tag: true
  - name: temperature
    oid: 1.3.6.1.4.1.1.1.0
    scale: 0.1
  - name: missing
    oid: 1.3.6.1.4.1.1.2.0
tables:
  - name: interface
    inherit_tags: [sys_name]
    columns:
      - name: descr
        oid: 1.3.6.1.2.1.2.2.1.2
        is_tag: true
      - name: mac
        oid: 1.3.6.1.2.1.2.2.1.6
        is_tag: true
        conversion: hwaddr
      - name: oper_status
        oid: 1.3.6.1.2.1.2.2.1.8
      - name: in_octets
        oid: 1.3.6.1.2.1.31.1.1.1.6
"#
    ))
}

/// Finds a metric by name and, for table metrics, by the value of its `index` tag.
pub(super) fn find<'a>(
    metrics: impl IntoIterator<Item = &'a Metric>,
    name: &str,
    index: Option<&str>,
) -> &'a Metric {
    metrics
        .into_iter()
        .find(|metric| {
            metric.name() == name
                && index.is_none_or(|index| metric.tag_value("index").as_deref() == Some(index))
        })
        .unwrap_or_else(|| panic!("metric {name} with index {index:?} not found"))
}

/// Polls the only agent of a config once.
async fn poll_once(config: &SnmpConfig) -> PollOutcome {
    let (mut agents, plan) = config.prepare().expect("config should be valid");
    agents[0].poll(&plan).await
}

fn metric_names(outcome: &PollOutcome) -> Vec<&str> {
    outcome.metrics.iter().map(Metric::name).collect()
}

async fn assert_collects(version: &str) {
    let address = spawn_agent(b"secret").await;
    let events = run_and_assert_source_compliance(
        agent_config(address, version),
        Duration::from_secs(1),
        &PULL_SOURCE_TAGS,
    )
    .await;

    // One poll: uptime, temperature, 2 rows x 2 value columns, and `up`.
    assert_eq!(events.len(), 7, "{events:#?}");

    let up = find(events.iter().map(Event::as_metric), "up", None);
    assert_eq!(up.value(), &MetricValue::Gauge { value: 1.0 });

    let uptime = find(events.iter().map(Event::as_metric), "uptime", None);
    assert_eq!(uptime.namespace(), Some("snmp"));
    assert_eq!(uptime.value(), &MetricValue::Gauge { value: 123_456.0 });
    assert_eq!(uptime.tag_value("sys_name").as_deref(), Some("router1"));
    assert_eq!(uptime.tag_value("site").as_deref(), Some("dc1"));
    assert_eq!(
        uptime.tag_value("endpoint").as_deref(),
        Some(format!("udp://{address}").as_str())
    );

    match find(events.iter().map(Event::as_metric), "temperature", None).value() {
        MetricValue::Gauge { value } => assert!((value - 23.5).abs() < 1e-9),
        other => panic!("unexpected temperature {other:?}"),
    }

    let in_octets = find(
        events.iter().map(Event::as_metric),
        "interface_in_octets",
        Some("2"),
    );
    assert_eq!(in_octets.value(), &MetricValue::Counter { value: 5000.0 });
    assert_eq!(in_octets.tag_value("descr").as_deref(), Some("eth0"));
    assert_eq!(
        in_octets.tag_value("mac").as_deref(),
        Some("00:1a:2b:3c:4d:5e")
    );
    assert_eq!(in_octets.tag_value("sys_name").as_deref(), Some("router1"));

    let status = find(
        events.iter().map(Event::as_metric),
        "interface_oper_status",
        Some("1"),
    );
    assert_eq!(status.value(), &MetricValue::Gauge { value: 1.0 });
    assert_eq!(status.tag_value("descr").as_deref(), Some("lo"));
    assert_eq!(
        status.tag_value("mac").as_deref(),
        Some("00:00:00:00:00:00")
    );
}

#[tokio::test]
async fn collects_from_v2c_agent() {
    assert_collects("v2c").await;
}

#[tokio::test]
async fn collects_from_v1_agent() {
    assert_collects("v1").await;
}

#[tokio::test]
async fn reports_unreachable_agent() {
    let address = spawn_agent(b"other").await;
    let mut config = agent_config(address, "v2c");
    config.scrape_timeout = Duration::from_millis(100);
    config.retries = 1;

    let events =
        run_and_assert_source_error(config, Duration::from_secs(1), &COMPONENT_ERROR_TAGS).await;

    assert_ne!(events, [] as [Event; 0]);
    for event in &events {
        let metric = event.as_metric();
        assert_eq!(metric.name(), "up");
        assert_eq!(metric.value(), &MetricValue::Gauge { value: 0.0 });
    }

    // The `up` event is counted, so its size must be counted too.
    let endpoint = format!("udp://{address}");
    let event_bytes = crate::metrics::Controller::get()
        .expect("metrics controller should be initialized")
        .capture_metrics()
        .into_iter()
        .find(|metric| {
            metric.name() == "component_received_event_bytes_total"
                && metric.tag_value("endpoint").as_deref() == Some(endpoint.as_str())
        })
        .expect("event bytes should be reported for the endpoint");
    // Each poll emitted exactly one `up` metric, sized as a batch of one.
    let expected: usize = events
        .iter()
        .map(|event| {
            vec![event.as_metric().clone()]
                .estimated_json_encoded_size_of()
                .get()
        })
        .sum();
    assert_eq!(
        event_bytes.value(),
        &MetricValue::Counter {
            value: f64::from(u32::try_from(expected).expect("size should fit in 32 bits"))
        }
    );
}

#[tokio::test]
async fn table_walk_error_keeps_agent_up() {
    let address = spawn_agent(b"secret").await;
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
tables:
  - name: broken
    columns:
      - name: value
        oid: 1.3.6.1.4.1.66666.1
"#
    ));

    let events =
        run_and_assert_source_error(config, Duration::from_secs(1), &COMPONENT_ERROR_TAGS).await;

    assert_ne!(events, [] as [Event; 0]);
    for event in &events {
        let metric = event.as_metric();
        assert_eq!(metric.name(), "up");
        assert_eq!(metric.value(), &MetricValue::Gauge { value: 1.0 });
    }
}

#[tokio::test]
async fn stops_polling_an_unresponsive_agent() {
    let address = spawn_agent(b"other").await;
    let mut config = agent_config(address, "v2c");
    config.scrape_timeout = Duration::from_millis(50);
    config.retries = 1;
    // Otherwise the table is skipped because the inherited tag is unknown.
    config.tables[0].inherit_tags.clear();

    let outcome = poll_once(&config).await;

    // The config needs one GET and four table walks, but only the GET is tried.
    assert!(
        matches!(outcome.request_errors[..], [PollError::Timeout { .. }]),
        "{:?}",
        outcome.request_errors
    );
    assert!(!outcome.reachable);
    assert_eq!(metric_names(&outcome), ["up"]);
}

#[tokio::test]
async fn stops_polling_a_closed_port() {
    // Nothing listens on this port once the socket is dropped, so the host rejects each request.
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let mut config = agent_config(address, "v2c");
    // Otherwise the table is skipped because the inherited tag is unknown.
    config.tables[0].inherit_tags.clear();

    let outcome = poll_once(&config).await;

    assert_eq!(
        outcome.request_errors.len(),
        1,
        "{:?}",
        outcome.request_errors
    );
    assert!(!outcome.reachable);
    assert_eq!(metric_names(&outcome), ["up"]);
}

#[tokio::test]
async fn skips_tables_with_unknown_inherited_tags() {
    let address = spawn_agent(b"secret").await;
    // The agent answers the GET with an error, so it is unknown whether `failing` has a value.
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - name: failing
    oid: 1.3.6.1.4.1.66666.1
    is_tag: true
tables:
  - name: inherits
    inherit_tags: [failing]
    columns: [{{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}]
  - name: independent
    columns: [{{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}]
"#
    ));

    let outcome = poll_once(&config).await;

    assert!(outcome.reachable);
    assert_eq!(
        metric_names(&outcome),
        ["independent_status", "independent_status", "up"]
    );
}

#[tokio::test]
async fn skips_scalars_with_unknown_tags() {
    let address = spawn_agent(b"secret").await;
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - name: failing
    oid: 1.3.6.1.4.1.66666.1
    is_tag: true
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
"#
    ));

    let outcome = poll_once(&config).await;

    assert_eq!(outcome.request_errors.len(), 1);
    assert_eq!(metric_names(&outcome), ["up"]);
}

#[tokio::test]
async fn one_bad_scalar_does_not_affect_the_others() {
    let address = spawn_agent(b"secret").await;
    // The agent answers the first bad OID with an error. The value of the second one cannot be
    // decoded.
    for bad_oid in ["1.3.6.1.4.1.66666.1", "1.3.6.1.4.1.1.3.2"] {
        let config = parse(&format!(
            r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - {{ name: uptime, oid: 1.3.6.1.2.1.1.3.0 }}
  - {{ name: bad, oid: {bad_oid} }}
  - {{ name: temperature, oid: 1.3.6.1.4.1.1.1.0 }}
  - {{ name: sys_name, oid: 1.3.6.1.2.1.1.5.0, is_tag: true }}
"#
        ));

        let outcome = poll_once(&config).await;

        assert_eq!(metric_names(&outcome), ["uptime", "temperature", "up"]);
        assert_eq!(
            outcome.metrics[0].tag_value("sys_name").as_deref(),
            Some("router1")
        );
        assert_eq!(outcome.request_errors.len(), 1, "{bad_oid}");
    }
}

#[tokio::test]
async fn skips_rows_after_an_unreadable_tag() {
    let address = spawn_agent(b"secret").await;
    for version in ["v1", "v2c"] {
        // The label of the second row cannot be read, so its status must not be sent without it.
        let config = parse(&format!(
            r#"
endpoints: ["udp://{address}"]
version: {version}
community: secret
tables:
  - name: unreadable
    columns:
      - {{ name: label, oid: 1.3.6.1.4.1.1.3, is_tag: true }}
      - {{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}
  - name: independent
    columns: [{{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}]
"#
        ));

        let outcome = poll_once(&config).await;

        assert_eq!(
            metric_names(&outcome),
            [
                "unreadable_status",
                "independent_status",
                "independent_status",
                "up"
            ]
        );
        assert_eq!(outcome.metrics[0].tag_value("label").as_deref(), Some("a"));
        assert!(
            matches!(
                outcome.request_errors[..],
                [PollError::UnreadableValue { .. }]
            ),
            "{:?}",
            outcome.request_errors
        );
    }
}

#[tokio::test]
async fn keeps_columns_that_are_followed_by_an_unreadable_value() {
    let address = spawn_agent(b"secret").await;
    for version in ["v1", "v2c"] {
        let config = parse(&format!(
            r#"
endpoints: ["udp://{address}"]
version: {version}
community: secret
tables:
  - name: readable
    columns: [{{ name: value, oid: 1.3.6.1.4.1.1.4 }}]
"#
        ));

        let outcome = poll_once(&config).await;

        assert_eq!(metric_names(&outcome), ["readable_value", "up"]);
        assert!(outcome.request_errors.is_empty());
    }
}

#[tokio::test]
async fn keeps_sparse_tables_that_are_followed_by_an_unreadable_value() {
    let address = spawn_agent(b"secret").await;
    for version in ["v1", "v2c"] {
        // `value` has only the first row, and the object after it cannot be read.
        let config = parse(&format!(
            r#"
endpoints: ["udp://{address}"]
version: {version}
community: secret
tables:
  - name: sparse
    columns:
      - {{ name: value, oid: 1.3.6.1.4.1.1.4 }}
      - {{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}
"#
        ));

        let outcome = poll_once(&config).await;

        assert_eq!(
            metric_names(&outcome),
            ["sparse_value", "sparse_status", "sparse_status", "up"]
        );
    }
}

#[tokio::test]
async fn ignores_duplicate_responses() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut config = agent_config(socket.local_addr().unwrap(), "v2c");
    config.retries = 0;
    let mib = test_mib();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_535];
        while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
            let response = answer(&mib, b"secret", &buf[..len]).expect("request should be valid");
            for _ in 0..2 {
                _ = socket.send_to(&response, peer).await;
            }
        }
    });

    let outcome = poll_once(&config).await;

    assert!(
        outcome.request_errors.is_empty(),
        "{:?}",
        outcome.request_errors
    );
}

#[tokio::test]
async fn skips_metrics_when_a_tag_cannot_be_converted() {
    let address = spawn_agent(b"secret").await;
    // `sysName` and the name of every interface are text, so they cannot become numbers.
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
  - name: sys_name
    oid: 1.3.6.1.2.1.1.5.0
    is_tag: true
    conversion: int
tables:
  - name: inherits
    inherit_tags: [sys_name]
    columns: [{{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}]
  - name: bad_column
    columns:
      - {{ name: descr, oid: 1.3.6.1.2.1.2.2.1.2, is_tag: true, conversion: int }}
      - {{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}
  - name: independent
    columns: [{{ name: status, oid: 1.3.6.1.2.1.2.2.1.8 }}]
"#
    ));

    let outcome = poll_once(&config).await;
    assert_eq!(
        metric_names(&outcome),
        ["independent_status", "independent_status", "up"]
    );
    // One error for the scalar, and one for each of the two rows.
    assert_eq!(outcome.value_errors.len(), 3);
}

#[tokio::test]
async fn keeps_metrics_when_a_tag_does_not_exist() {
    let address = spawn_agent(b"secret").await;
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
  - name: missing
    oid: 1.3.6.1.4.1.1.2.0
    is_tag: true
"#
    ));

    assert_eq!(metric_names(&poll_once(&config).await), ["uptime", "up"]);
}

#[tokio::test]
async fn splits_requests_that_are_too_big() {
    let address = spawn_agent(b"secret").await;
    let mut config = agent_config(address, "v2c");
    config.tables.clear();
    let mut expected = vec!["uptime".to_string(), "temperature".to_string()];
    for index in 1..=2 {
        for (column, name) in [(8, "status"), (6, "mac")] {
            config.fields.push(FieldConfig {
                name: format!("{name}_{index}"),
                oid: format!("1.3.6.1.2.1.2.2.1.{column}.{index}"),
                is_tag: name == "mac",
                ..config.fields[0].clone()
            });
        }
        expected.push(format!("status_{index}"));
    }
    expected.push("up".to_string());
    assert!(config.fields.len() > MAX_OIDS_PER_RESPONSE);

    let outcome = poll_once(&config).await;
    assert_eq!(metric_names(&outcome), expected);
    assert!(outcome.request_errors.is_empty());
}

#[tokio::test]
async fn counts_the_bytes_of_every_datagram() {
    let (address, sent_bytes) = spawn_counting_agent(b"secret").await;
    let mut config = agent_config(address, "v2c");
    // Enough fields for the agent to answer `tooBig`, which has no values but is still received.
    config.fields.push(FieldConfig {
        name: "extra".to_string(),
        ..config.fields[0].clone()
    });
    assert!(config.fields.len() > MAX_OIDS_PER_RESPONSE);
    let (mut agents, plan) = config.prepare().expect("config should be valid");

    // Each poll reports only what it received itself.
    for _ in 0..2 {
        let outcome = agents[0].poll(&plan).await;
        assert!(outcome.request_errors.is_empty());
        assert_ne!(outcome.bytes, 0);
        assert_eq!(outcome.bytes, sent_bytes.swap(0, Ordering::Relaxed));
    }
}

#[tokio::test]
async fn polls_localhost() {
    let port = spawn_agent(b"secret").await.port();
    let mut config = agent_config(SocketAddr::from(([127, 0, 0, 1], port)), "v2c");
    config.endpoints = vec![format!("localhost:{port}")];

    let outcome = poll_once(&config).await;
    assert!(outcome.request_errors.is_empty());
}

#[tokio::test]
async fn emits_every_field_sharing_an_oid() {
    let address = spawn_agent(b"secret").await;
    let config = parse(&format!(
        r#"
endpoints: ["udp://{address}"]
community: secret
fields:
  - name: uptime
    oid: 1.3.6.1.2.1.1.3.0
  - name: uptime_seconds
    oid: 1.3.6.1.2.1.1.3.0
    scale: 0.01
"#
    ));
    let events =
        run_and_assert_source_compliance(config, Duration::from_secs(1), &PULL_SOURCE_TAGS).await;

    assert_eq!(
        find(events.iter().map(Event::as_metric), "uptime", None).value(),
        &MetricValue::Gauge { value: 123_456.0 }
    );
    match find(events.iter().map(Event::as_metric), "uptime_seconds", None).value() {
        MetricValue::Gauge { value } => assert!((value - 1_234.56).abs() < 1e-9),
        other => panic!("unexpected value {other:?}"),
    }
}

#[tokio::test]
async fn shutdown_interrupts_a_poll_in_progress() {
    // The agent never answers, so without interruption a poll would take minutes.
    let address = spawn_agent(b"other").await;
    let mut config = agent_config(address, "v2c");
    config.scrape_timeout = Duration::from_secs(30);
    config.retries = 3;

    let (tx, _rx) = SourceSender::new_test();
    let mut cx = SourceContext::new_test(tx, None);
    let (trigger, shutdown, _done) = ShutdownSignal::new_wired();
    cx.shutdown = shutdown;
    let source = tokio::spawn(config.build(cx).await.expect("source should build"));

    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(trigger);

    let result = tokio::time::timeout(Duration::from_secs(5), source)
        .await
        .expect("source should stop promptly after shutdown")
        .expect("source task should not panic");
    assert!(result.is_ok());
}

#[tokio::test]
async fn slow_agent_does_not_delay_others() {
    let fast = spawn_agent(b"secret").await;
    // This agent never answers, so its poll lasts several timeouts.
    let silent = spawn_agent(b"other").await;
    let mut config = agent_config(fast, "v2c");
    config.endpoints.push(format!("udp://{silent}"));
    config.scrape_interval = Duration::from_millis(100);
    config.scrape_timeout = Duration::from_secs(5);
    config.retries = 0;

    let events =
        run_and_assert_source_compliance(config, Duration::from_secs(1), &PULL_SOURCE_TAGS).await;

    // The fast agent is polled again and again before the silent agent's first timeout.
    let fast_endpoint = format!("udp://{fast}");
    for event in &events {
        assert_eq!(
            event.as_metric().tag_value("endpoint").as_deref(),
            Some(fast_endpoint.as_str())
        );
    }
    let polls = events
        .iter()
        .filter(|event| event.as_metric().name() == "up")
        .count();
    assert!(polls >= 3, "expected several polls, got {polls}");
}

#[tokio::test(start_paused = true)]
async fn polls_stay_aligned_after_an_overrun() {
    let start = Instant::now();
    let mut timer = poll_timer(Duration::from_secs(1));

    // A quick poll is followed by the next tick.
    next_poll(&mut timer).await;
    assert_eq!(start.elapsed(), Duration::from_secs(1));

    // A poll that ends at 3.2s has missed the ticks at 2s and 3s. The next poll waits for 4s
    // instead of starting right away.
    advance(Duration::from_millis(2_200)).await;
    next_poll(&mut timer).await;
    assert_eq!(start.elapsed(), Duration::from_secs(4));

    next_poll(&mut timer).await;
    assert_eq!(start.elapsed(), Duration::from_secs(5));
}
