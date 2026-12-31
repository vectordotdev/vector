//! Requires Net-SNMP's snmptrap on PATH. Use numeric OIDs to avoid local MIB dependencies.
use std::{net::SocketAddr, time::Duration};

use futures::StreamExt as _;
use tokio::{process::Command, time::timeout};
use vector_lib::{
    event::LogEvent,
    lookup::{event_path, path},
};

use super::SnmpTrapConfig;
use crate::{
    SourceSender,
    config::{ComponentKey, SourceConfig, SourceContext},
    test_util::addr::next_addr,
};

const ENTERPRISE: &str = "1.3.6.1.4.1.8072.9999";
const TRAP: &str = "1.3.6.1.4.1.8072.9999.0.1";
const OBJECT: &str = "1.3.6.1.4.1.8072.9999.1.0";

async fn send(addr: SocketAddr, version: &str, args: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new("snmptrap")
        .env("MIBS", "")
        .env("SNMPCONFPATH", dir.path())
        .env("SNMP_PERSISTENT_DIR", dir.path())
        .args(["-v", version, "-c", "public"])
        .arg(format!("udp:{addr}"))
        .args(args)
        .output()
        .await
        .expect("Install Net-SNMP's snmptrap to run this suite");
    assert!(
        output.status.success(),
        "snmptrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn receive(version: &str, traps: &[&[&str]]) -> Vec<LogEvent> {
    let (_guard, addr) = next_addr();
    let config = SnmpTrapConfig {
        address: addr,
        ..Default::default()
    };
    let (tx, mut rx) = SourceSender::new_test();
    let (cx, shutdown) = SourceContext::new_shutdown(&ComponentKey::from("traps"), tx);
    let task = tokio::spawn(config.build(cx).await.unwrap());
    let mut logs = vec![];
    for args in traps {
        send(addr, version, args).await;
        let log = timeout(Duration::from_secs(3), rx.next())
            .await
            .expect("trap timeout")
            .unwrap()
            .into_log();
        assert_eq!(log["snmp_version"], version.into());
        assert_eq!(log["host"], "127.0.0.1".into());
        assert!(log.get(event_path!("community")).is_none());
        logs.push(log);
    }
    timeout(Duration::from_secs(3), shutdown.shutdown_all(None))
        .await
        .unwrap();
    task.await.unwrap().unwrap();
    assert!(rx.next().await.is_none(), "unexpected extra trap");
    logs
}

#[tokio::test]
async fn net_snmp_v1_generic_and_enterprise() {
    let logs = receive(
        "1",
        &[
            &[ENTERPRISE, "192.0.2.55", "2", "0", "12345"],
            &[
                ENTERPRISE,
                "192.0.2.55",
                "6",
                "42",
                "23456",
                OBJECT,
                "i",
                "11",
            ],
        ],
    )
    .await;
    assert_eq!(logs[0]["trap_oid"], "1.3.6.1.6.3.1.1.5.3".into());
    assert_eq!(logs[0]["uptime"], 12345.into());
    assert_eq!(logs[1]["trap_oid"], "1.3.6.1.4.1.8072.9999.0.42".into());
    assert_eq!(logs[1]["agent_address"], "192.0.2.55".into());
    assert_eq!(logs[1]["uptime"], 23456.into());
    assert_eq!(logs[1]["varbinds[0].value"], "11".into());
}

#[tokio::test]
async fn net_snmp_v2c_types_and_order() {
    let cases = [
        ("i", "-7", "integer", "-7"),
        ("u", "4294967295", "gauge32", "4294967295"),
        ("c", "123456", "counter32", "123456"),
        ("t", "654321", "timeticks", "654321"),
        ("a", "192.0.2.55", "ip_address", "192.0.2.55"),
        ("o", TRAP, "object_identifier", TRAP),
        ("n", "", "unspecified", "unspecified"),
        ("s", "hello", "octet_string", "hello"),
        ("x", "DE AD BE EF", "octet_string", "deadbeef"),
    ];
    let mut args = vec!["12345", TRAP];
    for (tag, value, _, _) in cases {
        args.extend([OBJECT, tag, value]);
    }
    let logs = receive("2c", &[&args]).await;
    let log = &logs[0];
    assert_eq!(log["trap_oid"], TRAP.into());
    assert_eq!(log["uptime"], 12345.into());
    let bindings = log["varbinds"].as_array().unwrap();
    assert_eq!(bindings.len(), 2 + cases.len());
    for (binding, (_, _, kind, value)) in bindings[2..].iter().zip(cases) {
        assert_eq!(binding.get(path!("oid")), Some(&OBJECT.into()));
        assert_eq!(binding.get(path!("type")), Some(&kind.into()));
        assert_eq!(binding.get(path!("value")), Some(&value.into()));
    }
    assert_eq!(log["varbinds[10].value_bytes_hex"], "deadbeef".into());
}
