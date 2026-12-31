//! End-to-end checks for `arrival_timestamp_millis` propagation.
//!
//! A recording transform placed directly after the source captures the timestamp each event
//! carries right after the source output pump. The test then checks that the events reaching
//! the sink, after a fan-out, a merge and a disk buffer, carry exactly the recorded values.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use futures::{Stream, StreamExt};
use tokio::time::{Duration, timeout};
use vector_lib::{
    buffers::{BufferConfig, BufferType, WhenFull},
    source_sender::{SourceSender, SourceSenderItem},
};
use vrl::event_path;

use crate::{
    config::{Config, ConfigBuilder, SinkOuter},
    event::{Event, EventContainer, LogEvent, Value},
    test_util::{
        mock::{basic_sink, basic_source, recording_transform, transforms::Recorded},
        start_topology, trace_init,
    },
    transforms::{reduce::config::ReduceConfig, remap::RemapConfig},
};

const SOURCE_ID: &str = "in";
const RECORD_ID: &str = "record";
const FAN_OUT_ID: &str = "fan_out";
const MERGE_ID: &str = "merge";
const SINK_ID: &str = "out";

/// Number of events the remap transform emits for every input event.
const FAN_OUT: usize = 2;

const PRESET_TS: i64 = 1_000;

/// A group of input events that the reduce transform merges into one event per fan-out part.
struct Group {
    name: &'static str,
    /// Arrival timestamp set on each input event before it is sent to the source, if any.
    timestamps: &'static [Option<i64>],
}

const GROUPS: &[Group] = &[
    // A single event without a timestamp: stamped by the source output pump.
    Group {
        name: "unstamped",
        timestamps: &[None],
    },
    // A single event with a timestamp: the pump must leave it untouched.
    Group {
        name: "preset",
        timestamps: &[Some(PRESET_TS)],
    },
    // Several stamped events merged out of order: the earliest timestamp wins.
    Group {
        name: "merged_preset",
        timestamps: &[Some(3_000), Some(1_500), Some(2_000)],
    },
    // A mix of unstamped and stamped events: the earliest preset timestamp wins over the
    // pump-assigned current time.
    Group {
        name: "merged_mixed",
        timestamps: &[None, Some(2_500), None],
    },
    // Several unstamped events: the earliest pump-assigned timestamp wins.
    Group {
        name: "merged_unstamped",
        timestamps: &[None, None, None],
    },
];

fn message(group: &str, idx: usize) -> String {
    format!("{group}-{idx}")
}

/// Builds `source -> record -> fan_out -> merge -> sink`, with a disk buffer in front of the sink.
fn build_config(
    data_dir: &Path,
    recorded: &Recorded,
) -> (
    SourceSender,
    impl Stream<Item = SourceSenderItem>,
    ConfigBuilder,
) {
    let (source_tx, source_config) = basic_source();
    let (sink_rx, sink_config) = basic_sink(10);

    // Every input event is split into one event per part, keeping its message.
    let fan_out = serde_yaml::from_str::<RemapConfig>(
        r#"source: '. = [merge(., {"part": 1}), merge(., {"part": 2})]'"#,
    )
    .unwrap();

    // Events are merged per group and part, ending the group on the event marked `end`.
    let merge = serde_yaml::from_str::<ReduceConfig>(
        "
        group_by:
          - group
          - part
        merge_strategies:
          message: array
        ends_when:
          type: vrl
          source: exists(.end)
        ",
    )
    .unwrap();

    let mut config = Config::builder();
    config.set_data_dir(data_dir);
    config.add_source(SOURCE_ID, source_config);
    config.add_transform(
        RECORD_ID,
        &[SOURCE_ID],
        recording_transform(Arc::clone(recorded)),
    );
    config.add_transform(FAN_OUT_ID, &[RECORD_ID], fan_out);
    config.add_transform(MERGE_ID, &[FAN_OUT_ID], merge);
    let mut sink_outer = SinkOuter::new(vec![MERGE_ID.to_owned()], sink_config);
    sink_outer.buffer = BufferConfig::Single(BufferType::DiskV2 {
        max_size: std::num::NonZeroU64::new(268_435_488).unwrap(),
        when_full: WhenFull::Block,
    });
    config.add_sink_outer(SINK_ID, sink_outer);

    (source_tx, sink_rx, config)
}

/// Sends every group's events, marking the last event of each group with `end`.
async fn send_inputs(source_tx: &mut SourceSender) {
    for group in GROUPS {
        for (idx, timestamp) in group.timestamps.iter().enumerate() {
            let mut log = LogEvent::from(message(group.name, idx));
            log.insert(event_path!("group"), group.name);
            if idx + 1 == group.timestamps.len() {
                log.insert(event_path!("end"), true);
            }
            if let Some(timestamp) = timestamp {
                log.metadata_mut().set_arrival_timestamp_millis(*timestamp);
            }
            source_tx.send_event(Event::Log(log)).await.unwrap();
        }
    }
}

#[tokio::test]
async fn arrival_timestamp_propagates_through_topology() {
    trace_init();

    let tmpdir = tempfile::tempdir().expect("no tmpdir");
    let recorded = Recorded::default();

    let (mut source_tx, sink_rx, config) = build_config(tmpdir.path(), &recorded);

    let (topology, _) = start_topology(config.build().unwrap(), false).await;

    send_inputs(&mut source_tx).await;

    let expected_outputs = GROUPS.len() * FAN_OUT;
    let outputs = timeout(
        Duration::from_secs(10),
        sink_rx
            .flat_map(|item| futures::stream::iter(item.events.into_events()))
            .take(expected_outputs)
            .collect::<Vec<_>>(),
    )
    .await
    .expect("timed out waiting for sink output");

    topology.stop().await;

    let recorded = recorded.lock().unwrap().clone();
    let input_count = GROUPS.iter().map(|g| g.timestamps.len()).sum::<usize>();
    assert_eq!(recorded.len(), input_count, "each input recorded once");

    // Right after the source: unstamped events were stamped by the pump, and preset ones kept
    // their original value.
    for group in GROUPS {
        for (idx, timestamp) in group.timestamps.iter().enumerate() {
            let message = message(group.name, idx);
            let observed = recorded[&message];
            match timestamp {
                Some(preset) => assert_eq!(observed, Some(*preset), "{message} preset kept"),
                None => assert!(observed.is_some(), "{message} stamped by source pump"),
            }
        }
    }

    // At the sink: every merged event carries the earliest timestamp recorded for the events it
    // was built from, after passing through the fan-out, merge and disk buffer.
    let mut parts_per_group = BTreeMap::<String, usize>::new();
    for event in outputs {
        let log = event.into_log();
        let group = log["group"].to_string_lossy().into_owned();
        let Value::Array(messages) = &log["message"] else {
            panic!("expected merged message array, got {:?}", log["message"]);
        };
        let messages = messages
            .iter()
            .map(|m| m.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let expected_group = GROUPS.iter().find(|g| g.name == group).unwrap();
        assert_eq!(
            messages.len(),
            expected_group.timestamps.len(),
            "{group} merged every input"
        );

        let earliest = messages
            .iter()
            .map(|m| recorded[m].expect("recorded timestamp"))
            .min();
        assert_eq!(
            log.metadata().get_arrival_timestamp_millis(),
            earliest,
            "{group} carries earliest recorded timestamp"
        );

        *parts_per_group.entry(group).or_default() += 1;
    }

    for group in GROUPS {
        assert_eq!(
            parts_per_group.get(group.name).copied(),
            Some(FAN_OUT),
            "{} emitted one event per fan-out part",
            group.name
        );
    }
}
