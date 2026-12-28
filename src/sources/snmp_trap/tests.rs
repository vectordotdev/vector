use std::{net::SocketAddr, time::Duration};

use futures::StreamExt as _;
use proptest::prelude::*;
use tokio::time::timeout;
use vector_lib::{
    event::{LogEvent, Value},
    event_test_util,
};

use super::*;
use crate::{
    SourceSender,
    config::ComponentKey,
    test_util::{
        addr::next_addr,
        components::{SOCKET_PUSH_SOURCE_TAGS, assert_source_compliance},
    },
};

// BER contents of sysUpTime.0, snmpTrapOID.0 and linkDown.
const UPTIME: &[u8] = &[43, 6, 1, 2, 1, 1, 3, 0];
const TRAP: &[u8] = &[43, 6, 1, 6, 3, 1, 1, 4, 1, 0];
const LINK_DOWN: &[u8] = &[43, 6, 1, 6, 3, 1, 1, 5, 3];

fn tlv(tag: u8, data: &[u8]) -> Vec<u8> {
    let mut result = vec![tag];
    if data.len() < 128 {
        result.push(u8::try_from(data.len()).unwrap());
    } else {
        result.push(0x82);
        result.extend(u16::try_from(data.len()).unwrap().to_be_bytes());
    }
    result.extend(data);
    result
}

fn message(version: u8, community: &[u8], tag: u8, pdu: &[u8]) -> Vec<u8> {
    tlv(
        0x30,
        &[tlv(2, &[version]), tlv(4, community), tlv(tag, pdu)].concat(),
    )
}

fn v1(generic: &[u8], specific: &[u8]) -> Vec<u8> {
    let fields = [
        tlv(6, &[43, 6, 1, 4, 1, 42]),
        tlv(0x40, &[192, 0, 2, 1]),
        tlv(2, generic),
        tlv(2, specific),
        tlv(0x43, &[123]),
        tlv(0x30, &[]),
    ];
    message(0, b"secret", 0xa4, &fields.concat())
}

fn binding(oid: &[u8], tag: u8, value: &[u8]) -> Vec<u8> {
    tlv(0x30, &[tlv(6, oid), tlv(tag, value)].concat())
}

fn mandatory() -> Vec<u8> {
    [binding(UPTIME, 0x43, &[123]), binding(TRAP, 6, LINK_DOWN)].concat()
}

fn v2_pdu(id: &[u8], status: u8, index: u8, list: &[u8]) -> Vec<u8> {
    [
        tlv(2, id),
        tlv(2, &[status]),
        tlv(2, &[index]),
        tlv(0x30, list),
    ]
    .concat()
}

fn v2(list: &[u8]) -> Vec<u8> {
    message(1, b"secret", 0xa7, &v2_pdu(&[0xff], 0, 0, list))
}

fn peer() -> SocketAddr {
    "127.0.0.1:1234".parse().unwrap()
}

fn parse(data: &[u8]) -> Result<LogEvent, ParseError> {
    parse_snmp_trap(data, peer(), None)
}

#[test]
fn generate_config() {
    crate::test_util::test_generate_config::<SnmpTrapConfig>();
}

#[test]
fn v1_trap_identity() {
    for generic in 0..=5 {
        let log = parse(&v1(&[generic], &[0xff])).unwrap();
        assert_eq!(
            log["trap_oid"],
            format!("1.3.6.1.6.3.1.1.5.{}", generic + 1).into()
        );
        assert_eq!(log["specific_trap"], (-1).into());
        assert_eq!(log["uptime"], 123.into());
    }
    let log = parse(&v1(&[6], &[7])).unwrap();
    assert_eq!(log["trap_oid"], "1.3.6.1.4.1.42.0.7".into());
    assert_eq!(log["generic_trap_name"], "enterpriseSpecific".into());
    assert_eq!(log["agent_address"], "192.0.2.1".into());
    for invalid in [v1(&[7], &[0]), v1(&[1, 0], &[0]), v1(&[6], &[0xff])] {
        assert!(parse(&invalid).is_err());
    }
}

#[test]
fn only_accept_trap_pdus_for_the_right_version() {
    let pdu = v2_pdu(&[42], 0, 0, &mandatory());
    for tag in [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa8] {
        assert_eq!(
            parse(&message(1, b"", tag, &pdu)).unwrap_err(),
            ParseError::InvalidPdu
        );
    }
    assert_eq!(
        parse(&message(0, b"", 0xa7, &pdu)).unwrap_err(),
        ParseError::InvalidPdu
    );
    assert_eq!(
        parse(&message(3, b"", 0xa7, &pdu)).unwrap_err(),
        ParseError::UnsupportedVersion
    );
}

#[test]
fn v2_requires_both_names_and_types_in_order() {
    let ticks = binding(UPTIME, 0x43, &[123]);
    let oid = binding(TRAP, 6, LINK_DOWN);
    for list in [
        vec![],
        ticks.clone(),
        [oid.clone(), ticks.clone()].concat(),
        [binding(UPTIME, 2, &[123]), oid.clone()].concat(),
        [binding(TRAP, 0x43, &[123]), oid].concat(),
        [ticks.clone(), binding(TRAP, 4, LINK_DOWN)].concat(),
        [ticks, binding(UPTIME, 6, LINK_DOWN)].concat(),
    ] {
        assert_eq!(parse(&v2(&list)).unwrap_err(), ParseError::InvalidVarbind);
    }
}

#[test]
fn error_status_requires_a_valid_integer_but_has_no_range_constraint() {
    let trap = |status| {
        let pdu = [tlv(2, &[42]), status, tlv(2, &[0]), tlv(0x30, &mandatory())].concat();
        message(1, b"", 0xa7, &pdu)
    };
    for status in [tlv(2, &[19]), tlv(2, &[0xff]), tlv(2, &[1; 16])] {
        let log = parse(&trap(status)).unwrap();
        assert_eq!(log["request_id"], 42.into());
        assert_eq!(log["uptime"], 123.into());
    }
    for status in [
        tlv(4, &[0]),
        tlv(2, &[]),
        tlv(2, &[0, 1]),
        tlv(2, &[0xff, 0xff]),
    ] {
        assert_eq!(parse(&trap(status)).unwrap_err(), ParseError::Malformed);
    }
}

#[test]
fn request_id_and_error_index_are_range_checked() {
    let trap =
        |id: &[u8], status, index| message(1, b"", 0xa7, &v2_pdu(id, status, index, &mandatory()));
    for id in [i32::MIN, -1, 0, i32::MAX] {
        let bytes = if id == -1 || id == 0 {
            vec![id.to_be_bytes()[3]]
        } else {
            id.to_be_bytes().to_vec()
        };
        let log = parse(&trap(&bytes, 5, 1)).unwrap();
        assert_eq!(log["request_id"], id.into());
        assert_eq!(log["uptime"], 123.into());
        assert_eq!(log["trap_oid"], "1.3.6.1.6.3.1.1.5.3".into());
    }
    for packet in [
        trap(&[0, 128, 0, 0, 0], 0, 0),
        trap(&[0], 0, 255),
        trap(&[0, 1], 0, 0),
    ] {
        assert!(parse(&packet).is_err());
    }
}

#[test]
fn preserves_unknown_oids_duplicate_bindings_binary_and_large_counters() {
    let name = &[0x81, 0x34, 0x8f, 0xff, 0xff, 0xff, 0x7f];
    let list = [
        mandatory(),
        binding(name, 4, &[0, 255]),
        binding(name, 4, b""),
        binding(name, 0x44, &[254]),
        binding(name, 0x46, &[0, 255, 255, 255, 255, 255, 255, 255, 255]),
    ]
    .concat();
    let log = parse(&v2(&list)).unwrap();
    let values = log["varbinds"].as_array().unwrap();
    assert_eq!(values.len(), 6);
    assert_eq!(
        values[2].get(path!("oid")),
        Some(&Value::from("2.100.4294967295"))
    );
    for (value, expected) in values[2..]
        .iter()
        .zip(["00ff", "", "fe", "18446744073709551615"])
    {
        assert_eq!(value.get(path!("value")), Some(&expected.into()));
    }
    assert_eq!(
        values[2].get(path!("value_bytes_hex")),
        Some(&"00ff".into())
    );
}

#[test]
fn filters_exact_octets_and_redacts_forwarded_communities() {
    let config = SnmpTrapConfig {
        communities: Some(vec![SensitiveString::from("secret".to_owned())]),
        ..Default::default()
    };
    assert!(!format!("{config:?}").contains("secret"));
    let forwarded = binding(&[43, 6, 1, 6, 3, 18, 1, 4, 0], 4, b"original");
    let column = binding(&[43, 6, 1, 6, 3, 18, 1, 1, 1, 2, 97], 4, b"original");
    let neighbor = binding(&[43, 6, 1, 6, 3, 18, 1, 1, 1, 20, 97], 4, b"visible");
    let packet = v2(&[mandatory(), forwarded, column, neighbor].concat());
    for data in [&v1(&[1], &[0]), &packet] {
        let log = parse_snmp_trap(data, peer(), config.communities.as_deref()).unwrap();
        let output = serde_json::to_string(&log).unwrap();
        assert!(
            !output.contains("secret")
                && !output.contains(&hex::encode("secret"))
                && !output.contains("original")
                && !output.contains(&hex::encode("original"))
        );
        assert_eq!(
            parse_snmp_trap(data, peer(), Some(&[])).unwrap_err(),
            ParseError::CommunityNotAllowed
        );
    }
    let log = parse(&packet).unwrap();
    for redacted in &log["varbinds"].as_array().unwrap()[2..4] {
        assert_eq!(redacted.get(path!("value")), Some(&"**REDACTED**".into()));
        assert!(redacted.get(path!("value_bytes_hex")).is_none());
    }
    assert_eq!(log["varbinds[4].value"], "visible".into());
    for community in [b"Secret".as_slice(), b"secret\0", b"\xff"] {
        let data = message(1, community, 0xa7, &v2_pdu(&[1], 0, 0, &mandatory()));
        assert!(parse(&data).is_ok());
        assert_eq!(
            parse_snmp_trap(&data, peer(), config.communities.as_deref()).unwrap_err(),
            ParseError::CommunityNotAllowed
        );
    }
}

#[test]
fn validates_lengths_and_nested_boundaries() {
    let valid = v2(&mandatory());
    for end in 0..valid.len() {
        assert!(parse(&valid[..end]).is_err());
    }
    let padded = [&[0x30, 0x82, 0][..], &valid[1..]].concat();
    assert!(parse(&padded).is_ok());
    assert!(parse(&[valid, vec![0]].concat()).is_err());
    let mut pdu = v2_pdu(&[1], 0, 0, &mandatory());
    pdu.push(0);
    assert!(parse(&message(1, b"", 0xa7, &pdu)).is_err());
    for bad in [
        vec![0x30, 0x80, 0, 0],
        vec![0x30, 0xff],
        vec![0x30, 0x89, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        binding(&[], 6, &[1]),
        binding(&[0x80, 1], 2, &[1]),
        binding(&[43, 0x81], 2, &[1]),
        binding(&[43; 128], 2, &[1]),
        binding(&[43], 0x43, &[255]),
        binding(&[43], 0x40, &[1]),
        binding(&[43], 5, &[0]),
        binding(&[43], 0x41, &[1, 0, 0, 0, 0]),
        binding(&[43], 0x46, &[1; 9]),
        binding(&[43], 0x30, &[]),
    ] {
        assert!(parse(&v2(&[mandatory(), bad].concat())).is_err());
    }
}

proptest! {
    #[test]
    fn mutations_do_not_panic_or_expose_community(
        v1_packet in any::<bool>(), edits in proptest::collection::vec((any::<usize>(), any::<u8>()), 0..8)
    ) {
        let mut data = if v1_packet { v1(&[6], &[42]) } else { v2(&mandatory()) };
        let len = data.len();
        for (i,byte) in edits { data[i % len] = byte; }
        if let Ok(log) = parse(&data) {
            prop_assert!(log.get(event_path!("community")).is_none());
        }
    }
}

#[tokio::test]
async fn receive_buffer_is_configured_before_the_source_runs() {
    use socket2::SockRef;

    // The OS may clamp or double the requested size. Compare two local sockets.
    let size = 32 * 1024;
    let reference = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    net::set_receive_buffer_size(&reference, size).unwrap();
    let config = SnmpTrapConfig {
        address: "127.0.0.1:0".parse().unwrap(),
        receive_buffer_bytes: Some(size),
        ..Default::default()
    };
    let socket = config.bind_socket().unwrap();
    assert_eq!(
        SockRef::from(&socket).recv_buffer_size().unwrap(),
        SockRef::from(&reference).recv_buffer_size().unwrap(),
    );
}

#[tokio::test]
async fn bind_conflicts_fail_at_build_time() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = occupied.local_addr().unwrap();
    let config = SnmpTrapConfig {
        address: addr,
        ..Default::default()
    };
    assert_eq!(config.resources(), vec![Resource::udp(addr)]);
    assert!(!config.can_acknowledge());
    let (tx, _rx) = SourceSender::new_test();
    assert!(
        config
            .build(SourceContext::new_test(tx, None))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rejects_legacy_metadata_that_would_overwrite_the_payload() {
    for key in [
        "[0]",
        "meta[0]",
        "trap_oid",
        "varbinds.peer",
        "agent_address",
        "message.peer",
    ] {
        let config = SnmpTrapConfig {
            address: "127.0.0.1:0".parse().unwrap(),
            host_key: Some(serde_json::from_value(key.into()).unwrap()),
            ..Default::default()
        };
        // Topology construction asks for a schema before the source is built.
        config
            .outputs(LogNamespace::Legacy)
            .remove(0)
            .schema_definition(false)
            .unwrap();
        let (tx, _rx) = SourceSender::new_test();
        let Err(error) = config.build(SourceContext::new_test(tx, None)).await else {
            panic!("accepted conflicting key {key}");
        };
        assert!(error.to_string().contains(key), "{error}");
    }
}

#[tokio::test]
async fn udp_schema_metadata_and_recovery() {
    assert_source_compliance(&SOCKET_PUSH_SOURCE_TAGS, async {
        for (vector, host) in [
            (false, None),
            (false, Some("agent")),
            (false, Some("meta.sender")),
            (false, Some("")),
            (true, Some("varbinds.peer")),
        ] {
            event_test_util::clear_recorded_events();
            let (_guard, addr) = next_addr();
            let config = SnmpTrapConfig {
                address: addr,
                receive_buffer_bytes: Some(65536),
                host_key: host.map(|key| serde_json::from_value(key.into()).unwrap()),
                communities: Some(vec![SensitiveString::from("secret".to_owned())]),
                log_namespace: Some(vector),
            };
            let schema = config
                .outputs(LogNamespace::Legacy)
                .remove(0)
                .schema_definition(true)
                .unwrap();
            let (tx, mut rx) = SourceSender::new_test();
            let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("traps"), tx);
            let task = tokio::spawn(config.build(cx).await.unwrap());
            let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let denied = message(1, b"other", 0xa7, &v2_pdu(&[1], 0, 0, &mandatory()));
            socket.send_to(&denied, addr).await.unwrap();
            socket.send_to(&[0xff; 64], addr).await.unwrap();
            for (packet, version) in [(v1(&[6], &[42]), "1"), (v2(&mandatory()), "2c")] {
                socket.send_to(&packet, addr).await.unwrap();
                let event = timeout(Duration::from_secs(3), rx.next())
                    .await
                    .unwrap()
                    .unwrap();
                schema.assert_valid_for_event(&event);
                let log = event.as_log();
                assert_eq!(log["snmp_version"], Value::from(version));
                assert_eq!(
                    log["source_address"],
                    socket.local_addr().unwrap().to_string().into()
                );
                assert!(log.get(event_path!("community")).is_none());
                if vector {
                    let metadata = log.metadata().value();
                    assert_eq!(
                        metadata.get(path!("snmp_trap", "host")),
                        Some(&"127.0.0.1".into())
                    );
                    assert_eq!(
                        metadata.get(path!("vector", "source_type")),
                        Some(&"snmp_trap".into())
                    );
                    assert!(metadata.get(path!("snmp_trap", "message")).is_some());
                    assert!(log.get(event_path!("host")).is_none());
                } else {
                    assert_eq!(log["source_type"], "snmp_trap".into());
                    assert!(log.get(event_path!("message")).is_some());
                    assert_eq!(log.get(event_path!("host")).is_some(), host.is_none());
                    if let Some(key) = host.filter(|key| !key.is_empty()) {
                        assert_eq!(log[key], "127.0.0.1".into());
                    }
                }
            }
            event_test_util::contains_name_once("SnmpTrapCommunityNotAllowedError").unwrap();
            event_test_util::contains_name_once("SnmpTrapParseError").unwrap();
            timeout(Duration::from_secs(3), shutdown.shutdown_all(None))
                .await
                .unwrap();
            task.await.unwrap().unwrap();
            UdpSocket::bind(addr).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn shutdown_interrupts_a_full_output_channel() {
    let (_guard, addr) = next_addr();
    let config = SnmpTrapConfig {
        address: addr,
        ..Default::default()
    };
    let (mut tx, _rx) = SourceSender::new_test_sender_with_options(1, None);
    tx.send_event(LogEvent::default()).await.unwrap();
    let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("traps"), tx);
    event_test_util::clear_recorded_events();
    let task = tokio::spawn(config.build(cx).await.unwrap());
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.send_to(&v2(&mandatory()), addr).await.unwrap();
    // Wait for decoding to finish so shutdown actually interrupts a blocked send.
    crate::test_util::wait_for(|| async {
        event_test_util::contains_name_count("SocketEventsReceived") > 0
    })
    .await;
    timeout(Duration::from_secs(3), shutdown.shutdown_all(None))
        .await
        .unwrap();
    task.await.unwrap().unwrap();
    event_test_util::contains_name_once("ComponentEventsDropped").unwrap();
}

#[tokio::test]
async fn closed_output_counts_one_discarded_trap() {
    use vector_lib::{event::MetricValue, metrics::Controller};

    vector_lib::metrics::init_test();
    let metrics = Controller::get().unwrap();
    metrics.reset();
    let (_guard, addr) = next_addr();
    let config = SnmpTrapConfig {
        address: addr,
        ..Default::default()
    };
    let (tx, rx) = SourceSender::new_test();
    drop(rx);
    let (cx, _shutdown) = SourceContext::new_shutdown(&ComponentKey::from("traps"), tx);
    let source = config.build(cx).await.unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.send_to(&v2(&mandatory()), addr).await.unwrap();
    timeout(Duration::from_secs(3), source)
        .await
        .unwrap()
        .unwrap();
    let discarded: f64 = metrics
        .capture_metrics()
        .into_iter()
        .filter(|metric| metric.name() == "component_discarded_events_total")
        .filter_map(|metric| match metric.value() {
            MetricValue::Counter { value } => Some(*value),
            _ => None,
        })
        .sum();
    assert_eq!(discarded, 1.0);
}
