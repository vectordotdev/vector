use std::{
    collections::HashSet,
    net::{SocketAddr, TcpListener},
    num::{NonZeroU64, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use tokio::{sync::oneshot::channel, time::sleep};
use tokio_stream::wrappers::UnboundedReceiverStream;
use vector_lib::{
    buffers::{BufferConfig, BufferType, MemoryBufferSize, WhenFull},
    config::{AcknowledgementsConfig, ComponentKey, Input},
    configurable::configurable_component,
    event::{Event, EventContainer, LogEvent},
    extra_context::ExtraContext,
    finalization::{BatchNotifier, BatchStatus},
    sink::{StreamSink, VectorSink},
};

use crate::{
    config::{Config, SinkConfig, SinkContext, ValidatedSink, unit_test::UnitTestSourceConfig},
    enrichment_tables::{
        EnrichmentTables,
        memory::{MemoryConfig, MemorySourceConfig, ReloadBehavior},
    },
    sinks::{Healthcheck, prometheus::exporter::PrometheusExporterConfig},
    sources::{
        internal_metrics::InternalMetricsConfig, prometheus::PrometheusRemoteWriteConfig,
        splunk_hec::SplunkConfig,
    },
    test_util::{
        self,
        addr::next_addr,
        mock::{basic_sink, basic_source, oneshot_sink},
        start_topology, wait_for_tcp,
    },
    topology::ReloadError::*,
};

fn internal_metrics_source() -> InternalMetricsConfig {
    InternalMetricsConfig {
        // TODO: A scrape interval left at the default of 1.0 seconds or less triggers some kind of
        // race condition in the `topology_disk_buffer_conflict` test below, but it is unclear
        // why. All these tests should work regardless of the scrape interval. This warrants further
        // investigation.
        scrape_interval_secs: Duration::from_secs_f64(1.1),
        ..Default::default()
    }
}

fn prom_remote_write_source(addr: SocketAddr) -> PrometheusRemoteWriteConfig {
    PrometheusRemoteWriteConfig::from_address(addr)
}

fn prom_exporter_sink(addr: SocketAddr, flush_period_secs: u64) -> PrometheusExporterConfig {
    PrometheusExporterConfig {
        address: addr,
        flush_period_secs: Duration::from_secs(flush_period_secs),
        ..Default::default()
    }
}

fn splunk_source_config(addr: SocketAddr) -> SplunkConfig {
    let mut config = SplunkConfig::default();
    config.address = addr;
    config
}

#[tokio::test]
async fn topology_reuse_old_port() {
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in1", prom_remote_write_source(address));
    old_config.add_sink("out", &["in1"], basic_sink(1).1);

    let mut new_config = Config::builder();
    new_config.add_source("in2", prom_remote_write_source(address));
    new_config.add_sink("out", &["in2"], basic_sink(1).1);

    let (mut topology, _) = start_topology(old_config.build().unwrap(), false).await;
    topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn topology_rebuild_old() {
    test_util::trace_init();

    let (_guard_0, address_0) = next_addr();
    let (_guard_1, address_1) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in", splunk_source_config(address_0));
    old_config.add_sink("out", &["in"], basic_sink(1).1);

    let mut new_config = Config::builder();
    new_config.add_source("in", splunk_source_config(address_1));
    new_config.add_sink("out", &["in"], basic_sink(1).1);

    // Will cause the new_config to fail on build
    let _bind = TcpListener::bind(address_1).unwrap();

    let (mut topology, _) = start_topology(old_config.build().unwrap(), false).await;
    let result = topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await;

    // Should fail with TopologyBuildFailed error due to port conflict
    assert!(matches!(result, Err(TopologyBuildFailed)));
}

#[tokio::test]
async fn topology_reload_returns_applied_diff() {
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in", prom_remote_write_source(address));
    old_config.add_sink("out", &["in"], basic_sink(1).1);

    let mut new_config = old_config.clone();
    new_config.add_sink("out2", &["in"], basic_sink(1).1);

    let (mut topology, _) = start_topology(old_config.build().unwrap(), false).await;
    topology.extend_reload_set(HashSet::from([ComponentKey::from("out")]));
    let diff = topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    assert!(diff.sources.to_change.is_empty());
    assert_eq!(
        diff.sinks.to_change,
        HashSet::from([ComponentKey::from("out")])
    );
    assert_eq!(
        diff.sinks.to_add,
        HashSet::from([ComponentKey::from("out2")])
    );
}

#[tokio::test]
async fn topology_old() {
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in", prom_remote_write_source(address));
    old_config.add_sink("out", &["in"], basic_sink(1).1);

    let (mut topology, _) = start_topology(old_config.clone().build().unwrap(), false).await;
    topology
        .reload_config_and_respawn(old_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn topology_reuse_old_port_sink() {
    // TODO: Write a test source that emits only metrics, and a test sink that can bind a TCP listener, so we can
    // replace `internal_metrics` and `prometheus_exporter` here. We additionally need to ensure the metrics subsystem
    // is enabled to use `internal_metrics`, otherwise it throws an error when trying to build the component.
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in", internal_metrics_source());
    old_config.add_sink("out", &["in"], prom_exporter_sink(address, 1));

    let mut new_config = Config::builder();
    new_config.add_source("in", internal_metrics_source());
    new_config.add_sink("out", &["in"], prom_exporter_sink(address, 2));

    reload_sink_test(
        old_config.build().unwrap(),
        new_config.build().unwrap(),
        address,
        address,
    )
    .await;
}

#[tokio::test]
async fn topology_reuse_old_port_cross_dependency() {
    // TODO: Write a test source that emits only metrics, and a test sink that can bind a TCP listener, so we can
    // replace `internal_metrics` and `prometheus_exporter` here. We additionally need to ensure the metrics subsystem
    // is enabled to use `internal_metrics`, otherwise it throws an error when trying to build the component.
    test_util::trace_init();

    // Reload with source that uses address of changed sink.
    let (_guard_0, address_0) = next_addr();
    let (_guard_1, address_1) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in", internal_metrics_source());
    old_config.add_sink("out", &["in"], prom_exporter_sink(address_0, 1));

    let mut new_config = Config::builder();
    new_config.add_source("in", prom_remote_write_source(address_0));
    new_config.add_sink("out", &["in"], prom_exporter_sink(address_1, 1));

    reload_sink_test(
        old_config.build().unwrap(),
        new_config.build().unwrap(),
        address_0,
        address_1,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topology_disk_buffer_conflict() {
    // TODO: Write a test source that emits only metrics, and a test sink that can bind a TCP listener, so we can
    // replace `internal_metrics` and `prometheus_exporter` here. We additionally need to ensure the metrics subsystem
    // is enabled to use `internal_metrics`, otherwise it throws an error when trying to build the component.
    test_util::trace_init();

    let (_guard_0, address_0) = next_addr();
    let (_guard_1, address_1) = next_addr();

    let data_dir = tempfile::tempdir().unwrap();

    let mut old_config = Config::builder();
    old_config.global.data_dir = Some(data_dir.path().to_path_buf());
    old_config.add_source("in", internal_metrics_source());
    old_config.add_sink("out", &["in"], prom_exporter_sink(address_0, 1));

    let sink_key = ComponentKey::from("out");
    old_config.sinks[&sink_key].buffer = BufferConfig::Single(BufferType::DiskV2 {
        max_size: NonZeroU64::new(268_435_488).unwrap(),
        when_full: WhenFull::Block,
    });

    let mut new_config = old_config.clone();
    new_config.sinks[&sink_key].inner = prom_exporter_sink(address_1, 1).into();
    new_config.sinks[&sink_key].buffer = BufferConfig::Single(BufferType::DiskV2 {
        max_size: NonZeroU64::new(268_435_488).unwrap(),
        when_full: WhenFull::Block,
    });

    reload_sink_test(
        old_config.build().unwrap(),
        new_config.build().unwrap(),
        address_0,
        address_1,
    )
    .await;
}

#[tokio::test]
async fn topology_reload_with_new_components() {
    // TODO: Write a test source that emits only metrics, and a test sink that can bind a TCP listener, so we can
    // replace `internal_metrics` and `prometheus_exporter` here. We additionally need to ensure the metrics subsystem
    // is enabled to use `internal_metrics`, otherwise it throws an error when trying to build the component.
    test_util::trace_init();

    // This specifically exercises that we can add new components -- no changed or removed
    // components -- via the reload mechanism and without any issues.
    let (_guard_0, address_0) = next_addr();
    let (_guard_1, address_1) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in1", internal_metrics_source());
    old_config.add_sink("out1", &["in1"], prom_exporter_sink(address_0, 1));

    let mut new_config = Config::builder();
    new_config.add_source("in1", internal_metrics_source());
    new_config.add_sink("out1", &["in1"], prom_exporter_sink(address_0, 1));
    new_config.add_source("in2", internal_metrics_source());
    new_config.add_sink("out2", &["in2"], prom_exporter_sink(address_1, 1));

    reload_sink_test(
        old_config.build().unwrap(),
        new_config.build().unwrap(),
        address_0,
        address_1,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topology_readd_input() {
    // TODO: Write a test source that emits only metrics, and a test sink that can bind a TCP listener, so we can
    // replace `internal_metrics` and `prometheus_exporter` here. We additionally need to ensure the metrics subsystem
    // is enabled to use `internal_metrics`, otherwise it throws an error when trying to build the component.
    test_util::trace_init();

    let (_guard, address_0) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in1", internal_metrics_source());
    old_config.add_source("in2", internal_metrics_source());
    old_config.add_sink("out", &["in1", "in2"], prom_exporter_sink(address_0, 1));
    let (mut topology, crash) = start_topology(old_config.build().unwrap(), false).await;

    // remove in2
    let mut new_config = Config::builder();
    new_config.add_source("in1", internal_metrics_source());
    new_config.add_source("in2", internal_metrics_source());
    new_config.add_sink("out", &["in1"], prom_exporter_sink(address_0, 1));
    topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    // re-add in2
    let mut new_config = Config::builder();
    new_config.add_source("in1", internal_metrics_source());
    new_config.add_source("in2", internal_metrics_source());
    new_config.add_sink("out", &["in1", "in2"], prom_exporter_sink(address_0, 1));
    topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    sleep(Duration::from_secs(1)).await;
    topology.stop().await;

    // sink should not crash
    assert_eq!(
        UnboundedReceiverStream::new(crash)
            .collect::<Vec<_>>()
            .await,
        [] as [crate::signal::ShutdownError; 0]
    );
}

#[tokio::test]
async fn topology_reload_component() {
    test_util::trace_init();
    let (_guard, address_0) = next_addr();

    let mut old_config = Config::builder();
    old_config.add_source("in1", internal_metrics_source());
    old_config.add_source("in2", internal_metrics_source());
    old_config.add_sink("out", &["in1", "in2"], prom_exporter_sink(address_0, 1));
    let (mut topology, crash) = start_topology(old_config.clone().build().unwrap(), false).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    topology.extend_reload_set(HashSet::from_iter(vec![ComponentKey::from("out")]));

    topology
        .reload_config_and_respawn(old_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    // TODO: Implement notification to avoid the sleep()
    // Give the old topology configuration a chance to shutdown cleanly, etc.
    sleep(Duration::from_secs(2)).await;

    tokio::select! {
        () = wait_for_tcp(address_0) => {},
        _ = crash_stream.next() => panic!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topology_disk_buffer_config_change_does_not_stall() {
    // Changing a disk buffer's configuration on a running sink (e.g. via in-situ
    // config edit) must not stall the reload. Previously, the detach trigger was
    // only cancelled for sinks whose buffers were being reused, so sinks with
    // changed disk buffer configs would never have their input stream terminated,
    // causing the reload to hang indefinitely.
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let data_dir = tempfile::tempdir().unwrap();

    let mut old_config = Config::builder();
    old_config.global.data_dir = Some(data_dir.path().to_path_buf());
    old_config.add_source("in", internal_metrics_source());
    old_config.add_sink("out", &["in"], prom_exporter_sink(address, 1));

    let sink_key = ComponentKey::from("out");
    old_config.sinks[&sink_key].buffer = BufferConfig::Single(BufferType::DiskV2 {
        max_size: NonZeroU64::new(268_435_488).unwrap(),
        when_full: WhenFull::Block,
    });

    // Change only the disk buffer's max_size.
    let mut new_config = old_config.clone();
    new_config.sinks[&sink_key].buffer = BufferConfig::Single(BufferType::DiskV2 {
        max_size: NonZeroU64::new(536_870_912).unwrap(),
        when_full: WhenFull::Block,
    });

    let (mut topology, crash) = start_topology(old_config.build().unwrap(), true).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    tokio::select! {
        () = wait_for_tcp(address) => {},
        _ = crash_stream.next() => panic!("topology crashed before reload"),
    }

    // Simulate an in-situ config edit: the config watcher would put the changed
    // sink into components_to_reload, which excludes it from reuse_buffers.
    topology.extend_reload_set(HashSet::from_iter(vec![sink_key]));

    let reload_result = tokio::time::timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default()),
    )
    .await;

    assert!(
        reload_result.is_ok(),
        "Reload stalled: changing a disk buffer config should not cause the reload to hang"
    );
    reload_result.unwrap().unwrap();

    // Verify the new sink is running.
    tokio::select! {
        () = wait_for_tcp(address) => {},
        _ = crash_stream.next() => panic!("topology crashed after reload"),
    }
    topology.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topology_disk_buffer_config_change_chained_does_not_stall() {
    // Same as above but with a chained memory → disk overflow buffer to verify
    // that the writer-drop notification is collected from overflow stages too.
    test_util::trace_init();

    let (_guard, address) = next_addr();

    let data_dir = tempfile::tempdir().unwrap();

    let memory_stage = BufferType::Memory {
        size: MemoryBufferSize::MaxEvents(NonZeroUsize::new(100).unwrap()),
        when_full: WhenFull::Overflow,
    };

    let mut old_config = Config::builder();
    old_config.global.data_dir = Some(data_dir.path().to_path_buf());
    old_config.add_source("in", internal_metrics_source());
    old_config.add_sink("out", &["in"], prom_exporter_sink(address, 1));

    let sink_key = ComponentKey::from("out");
    old_config.sinks[&sink_key].buffer = BufferConfig::Chained(vec![
        memory_stage,
        BufferType::DiskV2 {
            max_size: NonZeroU64::new(268_435_488).unwrap(),
            when_full: WhenFull::Block,
        },
    ]);

    // Change only the disk overflow stage's max_size.
    let mut new_config = old_config.clone();
    new_config.sinks[&sink_key].buffer = BufferConfig::Chained(vec![
        memory_stage,
        BufferType::DiskV2 {
            max_size: NonZeroU64::new(536_870_912).unwrap(),
            when_full: WhenFull::Block,
        },
    ]);

    let (mut topology, crash) = start_topology(old_config.build().unwrap(), true).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    tokio::select! {
        () = wait_for_tcp(address) => {},
        _ = crash_stream.next() => panic!("topology crashed before reload"),
    }

    topology.extend_reload_set(HashSet::from_iter(vec![sink_key]));

    let reload_result = tokio::time::timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default()),
    )
    .await;

    assert!(
        reload_result.is_ok(),
        "Reload stalled: changing a chained disk buffer config should not cause the reload to hang"
    );
    reload_result.unwrap().unwrap();

    // Verify the new sink is running.
    tokio::select! {
        () = wait_for_tcp(address) => {},
        _ = crash_stream.next() => panic!("topology crashed after reload"),
    }
    topology.stop().await;
}

#[tokio::test]
async fn topology_reload_preserves_enrichment_table_state() {
    // Changing an enrichment table that has state and supports state preservation should preserve
    // the state after reload, even if it was changed (if the state is still valid after the chaange).
    test_util::trace_init();

    let source_event = Event::Log(LogEvent::from("test"));
    let (old_tx, old_rx) = channel();

    let mut old_config = Config::builder();
    let mut old_memory_config = MemoryConfig::default();
    old_memory_config.source_config = Some(MemorySourceConfig {
        export_interval: Some(NonZeroU64::new(1).unwrap()),
        source_key: "memory_test_source".to_string(),
        export_batch_size: None,
        remove_after_export: false,
        export_expired_items: false,
    });
    old_memory_config.ttl = 100;
    old_config.add_enrichment_table(
        "memory_test",
        &["in"],
        EnrichmentTables::Memory(old_memory_config),
    );
    old_config.add_source(
        "in",
        UnitTestSourceConfig {
            events: vec![source_event.clone()],
        },
    );
    old_config.add_sink("out", &["memory_test_source"], oneshot_sink(old_tx));

    let (new_tx, new_rx) = channel();
    let mut new_config = Config::builder();
    let mut new_memory_config = MemoryConfig::default();
    new_memory_config.reload_behavior = ReloadBehavior::PreserveState;
    new_memory_config.source_config = Some(MemorySourceConfig {
        export_interval: Some(NonZeroU64::new(1).unwrap()),
        source_key: "memory_test_source".to_string(),
        export_batch_size: None,
        remove_after_export: false,
        export_expired_items: false,
    });
    new_memory_config.ttl = 101;
    new_config.add_enrichment_table(
        "memory_test",
        // No input to ensure old state is read and not new
        &[],
        EnrichmentTables::Memory(new_memory_config),
    );
    new_config.add_source("in_2", UnitTestSourceConfig { events: vec![] });
    new_config.add_sink("out_2", &["memory_test_source"], oneshot_sink(new_tx));

    let (mut topology, crash) = start_topology(old_config.build().unwrap(), false).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    // Make sure the topology is fully running: other components, etc.
    sleep(Duration::from_secs(2)).await;

    tokio::select! {
        events = old_rx => {
            let events = events.expect("must get event to output");
            let events = events.into_events().collect::<Vec<_>>();
            assert_eq!(events.len(), 2);
            let message = events.into_iter().filter_map(|e| e.into_log().value().clone().into_object()).find(|e| e.get("key").is_some_and(|k| k.to_str_lossy().is_some_and(|k| k == "message")))
                .and_then(|entry| {
                    entry
                        .get("value")
                        .cloned()
                        .map(|m| m.to_string_lossy().into_owned())
                });
            assert_eq!(message.unwrap(), "test");
        }
        _ = crash_stream.next() => panic!(),
    }

    // Now reload the topology with the new configuration, and ensure the table still has the same state
    topology
        .reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    // Give the old topology configuration a chance to shutdown cleanly, etc.
    sleep(Duration::from_secs(2)).await;
    tokio::select! {
        events = new_rx => {
            let events = events.expect("must get event to output");
            let events = events.into_events().collect::<Vec<_>>();
            assert_eq!(events.len(), 2);
            let message = events.into_iter().filter_map(|e| e.into_log().value().clone().into_object()).find(|e| e.get("key").is_some_and(|k| k.to_str_lossy().is_some_and(|k| k == "message")))
                .and_then(|entry| {
                    entry
                        .get("value")
                        .cloned()
                        .map(|m| m.to_string_lossy().into_owned())
                });
            assert_eq!(message.unwrap(), "test");
        },
        () = tokio::time::sleep(Duration::from_secs(10)) => {
            panic!("Never received the events")
        }
        _ = crash_stream.next() => panic!(),
    }
}

#[tokio::test]
async fn topology_reload_reuses_removed_enrichment_table_source_key() {
    test_util::trace_init();

    let table_source_key = "memory_test_source";
    let (old_tx, old_rx) = channel();

    let mut old_config = Config::builder();
    old_config.add_source(
        "in",
        UnitTestSourceConfig {
            events: vec![Event::Log(LogEvent::from("old"))],
        },
    );

    let mut old_memory_config = MemoryConfig::default();
    old_memory_config.source_config = Some(MemorySourceConfig {
        export_interval: Some(NonZeroU64::new(1).unwrap()),
        source_key: table_source_key.to_string(),
        export_batch_size: None,
        remove_after_export: false,
        export_expired_items: false,
    });
    old_config.add_enrichment_table(
        "memory_test",
        &["in"],
        EnrichmentTables::Memory(old_memory_config),
    );
    old_config.add_sink("old_out", &[table_source_key], oneshot_sink(old_tx));

    let (new_tx, new_rx) = channel();
    let mut new_config = Config::builder();
    new_config.add_enrichment_table(
        "memory_test",
        &[],
        EnrichmentTables::Memory(MemoryConfig::default()),
    );
    new_config.add_source(
        table_source_key,
        UnitTestSourceConfig {
            events: vec![Event::Log(LogEvent::from("new"))],
        },
    );
    new_config.add_sink("new_out", &[table_source_key], oneshot_sink(new_tx));

    let (mut topology, crash) = start_topology(old_config.build().unwrap(), false).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    tokio::select! {
        events = old_rx => {
            let events = events
                .expect("old table source must send output before reload")
                .into_events()
                .collect::<Vec<_>>();
            assert_ne!(events, [] as [vector_lib::event::Event; 0]);
        },
        () = tokio::time::sleep(Duration::from_secs(5)) => {
            panic!("old table source never produced output")
        }
        error = crash_stream.next() => panic!("topology crashed before reload: {error:?}"),
    }

    let reload_result = tokio::time::timeout(
        Duration::from_secs(5),
        topology.reload_config_and_respawn(new_config.build().unwrap(), ExtraContext::default()),
    )
    .await;
    assert!(
        reload_result.is_ok(),
        "reload stalled while reusing removed enrichment table source key"
    );
    reload_result.unwrap().unwrap();

    tokio::select! {
        events = new_rx => {
            let events = events
                .expect("new source must send output after reload")
                .into_events()
                .collect::<Vec<_>>();
            assert_eq!(events.len(), 1);
        },
        () = tokio::time::sleep(Duration::from_secs(5)) => {
            panic!("new source never produced output after reload")
        }
        error = crash_stream.next() => panic!("topology crashed after reload: {error:?}"),
    }
}

async fn reload_sink_test(
    old_config: Config,
    new_config: Config,
    old_address: SocketAddr,
    new_address: SocketAddr,
) {
    // Start a topology from the "old" configuration, which should result in a component listening on `old_address`.
    let (mut topology, crash) = start_topology(old_config, false).await;
    let mut crash_stream = UnboundedReceiverStream::new(crash);

    wait_for_tcp(old_address).await;

    // Make sure the topology is fully running: other components, etc.
    sleep(Duration::from_secs(1)).await;

    // Now reload the topology with the "new" configuration, and make sure that a component is now listening on `new_address`.
    topology
        .reload_config_and_respawn(new_config, ExtraContext::default())
        .await
        .unwrap();

    // Give the old topology configuration a chance to shutdown cleanly, etc.
    sleep(Duration::from_secs(2)).await;

    tokio::select! {
        () = wait_for_tcp(new_address) => {},
        _ = crash_stream.next() => panic!(),
    }
}

/// Test sink that fails build on reload.
#[configurable_component(sink("test_fail_on_reload", "Test sink that fails build on reload."))]
#[derive(Clone, Debug, Default)]
struct FailOnReloadSinkConfig {
    #[serde(skip)]
    fail_build: Arc<AtomicBool>,
}

impl_generate_config_from_default!(FailOnReloadSinkConfig);

#[async_trait]
#[typetag::serde(name = "test_fail_on_reload")]
impl SinkConfig for FailOnReloadSinkConfig {
    fn input(&self) -> Input {
        Input::all()
    }

    fn acknowledgements(&self) -> &AcknowledgementsConfig {
        &AcknowledgementsConfig::DEFAULT
    }
}

#[async_trait]
impl ValidatedSink for FailOnReloadSinkConfig {
    type Validated = ();

    fn validate(&self) -> crate::Result<Self::Validated> {
        Ok(())
    }

    async fn build(
        &self,
        _validated: &Self::Validated,
        _cx: SinkContext,
    ) -> crate::Result<(VectorSink, Healthcheck)> {
        if self.fail_build.load(Ordering::SeqCst) {
            return Err("simulated sink build failure".into());
        }

        Ok((
            VectorSink::from_event_streamsink(DrainSink),
            Box::pin(async { Ok(()) }),
        ))
    }
}

struct DrainSink;

#[async_trait]
impl StreamSink<Event> for DrainSink {
    async fn run(self: Box<Self>, mut input: BoxStream<'_, Event>) -> Result<(), ()> {
        while input.next().await.is_some() {}
        Ok(())
    }
}

#[tokio::test]
async fn topology_stop_after_failed_reload_restore_does_not_livelock() {
    test_util::trace_init();

    let (mut in_tx, source) = basic_source();
    let fail_build = Arc::new(AtomicBool::new(false));

    let mut old_config = Config::builder();
    old_config.add_source("in", source);
    old_config.add_sink(
        "out",
        &["in"],
        FailOnReloadSinkConfig {
            fail_build: Arc::clone(&fail_build),
        },
    );

    let new_config = old_config.clone().build().unwrap();
    let (mut topology, crash) = start_topology(old_config.build().unwrap(), false).await;
    // Keep a `watch` receiver alive across `stop()`, matching `GrpcServer` when `api.enabled = true`.
    let watch = topology.watch();

    fail_build.store(true, Ordering::SeqCst);
    topology.extend_reload_set(HashSet::from([ComponentKey::from("out")]));

    let result = topology
        .reload_config_and_respawn(new_config, ExtraContext::default())
        .await;
    assert!(matches!(result, Err(FailedToRestore)));

    let (batch, batch_rx) = BatchNotifier::new_with_receiver();
    let event = LogEvent::from("after failed reload").with_batch_notifier(&batch);
    drop(batch);
    in_tx.send_event(event).await.unwrap();

    let stopped = tokio::time::timeout(Duration::from_secs(5), topology.stop())
        .await
        .expect("topology.stop() must not hang when reload restore fails");
    drop(watch);
    assert!(stopped);
    assert_eq!(batch_rx.await, BatchStatus::Errored);
    assert_eq!(
        UnboundedReceiverStream::new(crash)
            .collect::<Vec<_>>()
            .await,
        Vec::new(),
    );
}
