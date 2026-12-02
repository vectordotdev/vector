use std::path::Path;

use futures::StreamExt;
use vector_lib::{config::DropTrackingOptions, extra_context::ExtraContext};

use crate::{
    config::Config,
    event::{Event, LogEvent},
    internal_telemetry::drops,
    test_util::{
        mock::{basic_sink, basic_sink_failing_healthcheck, basic_source},
        start_topology, trace_init,
    },
    topology::ReloadError::{GlobalOptionsChanged, TopologyBuildFailed},
};

use super::into_message_stream;

/// Emits `count` unintentional drops for `component_id` while a component span is active, which is
/// what the global drop hook relies on to attribute the drop to a component.
fn emit_drop(component_id: &str, count: usize) {
    use tracing_subscriber::layer::SubscriberExt;
    use vector_common::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};

    let subscriber = tracing_subscriber::registry()
        .with(crate::internal_telemetry::drops::ComponentContextLayer);
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("sink", component_id = %component_id);
        let _guard = span.enter();
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count,
            reason: "test drop",
        });
    });
}

#[tokio::test]
async fn topology_reloads_drop_tracking_options() {
    let _guard = drops::TEST_LOCK.lock().await;
    trace_init();

    drops::init(true, 60, 900);

    let (mut in1, source1) = basic_source();
    let (out1, sink1) = basic_sink(10);

    let mut config = Config::builder();
    config.add_source("in1", source1);
    config.add_sink("out1", &["in1"], sink1);
    let (mut topology, _) = start_topology(config.build().unwrap(), false).await;

    assert_eq!(
        topology.config.global.telemetry.drop_tracking,
        DropTrackingOptions::default()
    );

    // Send an event before any reload. The unchanged source/sink pair must keep running across the
    // drop-tracking reloads, otherwise this event (and the final one) never reach the original
    // sink receiver.
    in1.send_event(Event::Log(LogEvent::from("before")))
        .await
        .unwrap();

    // 1. Change resolution/retention only. Reload succeeds and reconfigures the tracker.
    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.telemetry.drop_tracking = DropTrackingOptions {
        enabled: true,
        resolution_secs: 30,
        retention_secs: 300,
    };
    topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    assert_eq!(
        topology.config.global.telemetry.drop_tracking,
        DropTrackingOptions {
            enabled: true,
            resolution_secs: 30,
            retention_secs: 300,
        }
    );

    let snapshot = drops::snapshot(None);
    assert_eq!(snapshot.resolution_secs, 30);
    assert_eq!(snapshot.retention_secs, 300);
    assert_eq!(snapshot.components, Vec::new());

    emit_drop("reload_sink", 4);
    let snapshot = drops::snapshot(Some("reload_sink"));
    assert_eq!(snapshot.components.len(), 1);
    assert_eq!(snapshot.components[0].buckets[0].duration_secs, 30);
    assert_eq!(snapshot.components[0].buckets[0].unintentional, 4);

    // 2. Disable drop tracking. Reload succeeds, the tracker is cleared, and new drops are not
    // recorded.
    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.telemetry.drop_tracking = DropTrackingOptions {
        enabled: false,
        resolution_secs: 30,
        retention_secs: 300,
    };
    topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    assert!(!topology.config.global.telemetry.drop_tracking.enabled);
    assert_eq!(drops::snapshot(None).components, Vec::new());

    emit_drop("reload_sink", 5);
    assert_eq!(drops::snapshot(None).components, Vec::new());

    // 3. Re-enable drop tracking with a new resolution/retention.
    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.telemetry.drop_tracking = DropTrackingOptions {
        enabled: true,
        resolution_secs: 15,
        retention_secs: 120,
    };
    topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await
        .unwrap();

    let snapshot = drops::snapshot(None);
    assert_eq!(snapshot.resolution_secs, 15);
    assert_eq!(snapshot.retention_secs, 120);

    emit_drop("reload_sink", 7);
    let snapshot = drops::snapshot(Some("reload_sink"));
    assert_eq!(snapshot.components.len(), 1);
    assert_eq!(snapshot.components[0].buckets[0].duration_secs, 15);
    assert_eq!(snapshot.components[0].buckets[0].unintentional, 7);

    // The original source/sink pair was never restarted by these reloads.
    let h_out1 = tokio::spawn(out1.flat_map(into_message_stream).collect::<Vec<_>>());
    in1.send_event(Event::Log(LogEvent::from("after")))
        .await
        .unwrap();
    drop(in1);
    topology.stop().await;

    assert_eq!(h_out1.await.unwrap(), vec!["before", "after"]);
}

#[tokio::test]
async fn topology_reload_rejects_non_reloadable_global_option_alongside_drop_tracking() {
    let _guard = drops::TEST_LOCK.lock().await;
    trace_init();

    drops::init(true, 60, 900);

    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.data_dir = Some(Path::new("/asdf").to_path_buf());
    let (mut topology, _) = start_topology(config.build().unwrap(), false).await;

    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.data_dir = Some(Path::new("/qwerty").to_path_buf());
    config.global.telemetry.drop_tracking = DropTrackingOptions {
        enabled: true,
        resolution_secs: 10,
        retention_secs: 100,
    };

    let result = topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await;

    match result {
        Err(GlobalOptionsChanged { changed_fields }) => {
            assert_eq!(changed_fields, vec!["data_dir"]);
        }
        other => panic!("expected GlobalOptionsChanged, got {other:?}"),
    }

    assert_eq!(
        topology.config.global.telemetry.drop_tracking,
        DropTrackingOptions::default()
    );

    let snapshot = drops::snapshot(None);
    assert_eq!(snapshot.resolution_secs, 60);
    assert_eq!(snapshot.retention_secs, 900);
}

#[tokio::test]
async fn topology_reload_rejects_telemetry_tags_alongside_drop_tracking() {
    let _guard = drops::TEST_LOCK.lock().await;
    trace_init();

    drops::init(true, 60, 900);

    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    let (mut topology, _) = start_topology(config.build().unwrap(), false).await;

    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.global.telemetry.tags.emit_service = true;
    config.global.telemetry.drop_tracking.resolution_secs = 10;

    let result = topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await;

    match result {
        Err(GlobalOptionsChanged { changed_fields }) => {
            assert_eq!(changed_fields, vec!["telemetry"]);
        }
        other => panic!("expected GlobalOptionsChanged, got {other:?}"),
    }

    assert!(!topology.config.global.telemetry.tags.emit_service);

    let snapshot = drops::snapshot(None);
    assert_eq!(snapshot.resolution_secs, 60);
    assert_eq!(snapshot.retention_secs, 900);
}

#[tokio::test]
async fn topology_reload_rollback_preserves_drop_tracking() {
    let _guard = drops::TEST_LOCK.lock().await;
    trace_init();

    drops::init(true, 60, 900);
    emit_drop("rollback_sink", 2);

    let snapshot = drops::snapshot(Some("rollback_sink"));
    assert_eq!(snapshot.resolution_secs, 60);
    assert_eq!(snapshot.retention_secs, 900);
    assert_eq!(snapshot.components.len(), 1);

    let (_in1, source1) = basic_source();
    let (_out1, sink1) = basic_sink(10);

    let mut config = Config::builder();
    config.add_source("in1", source1);
    config.add_sink("out1", &["in1"], sink1);
    let (mut topology, _) = start_topology(config.build().unwrap(), false).await;

    // Change drop tracking AND add a sink that fails its healthcheck, so the reload is rolled back.
    let mut config = Config::builder();
    let (_in2, source2) = basic_source();
    config.add_source("in1", source2);
    config.add_sink("out2", &["in1"], basic_sink_failing_healthcheck(10).1);
    config.global.telemetry.drop_tracking = DropTrackingOptions {
        enabled: true,
        resolution_secs: 10,
        retention_secs: 100,
    };
    let mut config = config.build().unwrap();
    config.healthchecks.enabled = true;
    config.healthchecks.require_healthy = true;

    let result = topology
        .reload_config_and_respawn(config, ExtraContext::default())
        .await;
    assert!(matches!(result, Err(TopologyBuildFailed)));

    assert_eq!(
        topology.config.global.telemetry.drop_tracking,
        DropTrackingOptions {
            enabled: true,
            resolution_secs: 60,
            retention_secs: 900,
        }
    );

    // Drop tracking was never reconfigured and the previously recorded drop is still present.
    let snapshot = drops::snapshot(Some("rollback_sink"));
    assert_eq!(snapshot.resolution_secs, 60);
    assert_eq!(snapshot.retention_secs, 900);
    assert_eq!(snapshot.components.len(), 1);
    assert_eq!(snapshot.components[0].buckets[0].unintentional, 2);
}

#[tokio::test]
async fn topology_reload_unchanged_drop_tracking_preserves_recorded_drops() {
    let _guard = drops::TEST_LOCK.lock().await;
    trace_init();

    drops::init(true, 60, 900);
    emit_drop("preserved_sink", 3);

    let snapshot = drops::snapshot(Some("preserved_sink"));
    assert_eq!(snapshot.components.len(), 1);

    let (_in1, source1) = basic_source();
    let (_out1, sink1) = basic_sink(10);

    let mut config = Config::builder();
    config.add_source("in1", source1);
    config.add_sink("out1", &["in1"], sink1);
    let (mut topology, _) = start_topology(config.build().unwrap(), false).await;

    // Add a second sink while leaving drop tracking unchanged.
    let mut config = Config::builder();
    config.add_source("in1", basic_source().1);
    config.add_sink("out1", &["in1"], basic_sink(10).1);
    config.add_sink("out2", &["in1"], basic_sink(10).1);

    let result = topology
        .reload_config_and_respawn(config.build().unwrap(), ExtraContext::default())
        .await;
    assert!(result.is_ok());

    let snapshot = drops::snapshot(Some("preserved_sink"));
    assert_eq!(snapshot.resolution_secs, 60);
    assert_eq!(snapshot.retention_secs, 900);
    assert_eq!(snapshot.components.len(), 1);
    assert_eq!(snapshot.components[0].buckets[0].unintentional, 3);
}
