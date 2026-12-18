use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Utc};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use vector::{
    config::{DataType, TransformContext, TransformOutput},
    event::{
        Event, LogEvent, Metric, Value,
        metric::{Bucket, MetricKind, MetricTags, MetricValue},
    },
    transforms::{
        ErasedSyncTransform, StatefulTransform, TransformOutputsBuf,
        remap::{AstRunner, MetricEditMode, Remap, RemapConfig},
    },
};
use vrl::{event_path, prelude::*};

criterion_group!(
    name = benches;
    // encapsulates CI noise we saw in
    // https://github.com/vectordotdev/vector/issues/5394
    config = Criterion::default().noise_threshold(0.02);
    targets = benchmark_remap, benchmark_remap_huge, benchmark_remap_metrics
);
criterion_main!(benches);

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::default_trait_access,
    reason = "Keep inferred defaults where concrete type names need a separate import or API cleanup."
)]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the existing control flow intact during the lint rollout."
)]
fn benchmark_remap(c: &mut Criterion) {
    let mut group = c.benchmark_group("remap");

    let add_fields_runner = |tform: &Remap<AstRunner>, state: &mut AstRunner, event: Event| {
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
            1,
        );
        tform.transform(state, event, &mut outputs);
        let result = outputs.take_primary();
        let output_1 = result.first().unwrap().as_log();

        debug_assert_eq!(
            output_1.get(event_path!("foo")).unwrap().to_string_lossy(),
            "bar"
        );
        debug_assert_eq!(
            output_1.get(event_path!("bar")).unwrap().to_string_lossy(),
            "baz"
        );
        debug_assert_eq!(
            output_1.get(event_path!("copy")).unwrap().to_string_lossy(),
            "buz"
        );

        result
    };

    group.bench_function("add_fields/remap", |b| {
        let tform = Remap::new_ast(
            &RemapConfig {
                source: Some(
                    indoc! {r#".foo = "bar"
                            .bar = "baz"
                            .copy = string!(.copy_from)
                        "#}
                    .to_string(),
                ),
                file: None,
                timezone: None,
                drop_on_error: true,
                drop_on_abort: true,
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap()
        .0;
        let mut state = tform.new_state();

        let event = {
            let mut event = Event::Log(LogEvent::from("augment me"));
            event
                .as_mut_log()
                .insert(event_path!("copy_from"), "buz".to_owned());
            event
        };

        b.iter_batched(
            || event.clone(),
            |event| add_fields_runner(&tform, &mut state, event),
            BatchSize::SmallInput,
        );
    });

    let json_parser_runner = |tform: &Remap<AstRunner>, state: &mut AstRunner, event: Event| {
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
            1,
        );
        tform.transform(state, event, &mut outputs);
        let result = outputs.take_primary();
        let output_1 = result.first().unwrap().as_log();

        debug_assert_eq!(
            output_1.get(event_path!("foo")).unwrap().to_string_lossy(),
            r#"{"key": "value"}"#
        );
        debug_assert_eq!(
            output_1.get(event_path!("bar")).unwrap().to_string_lossy(),
            r#"{"key":"value"}"#
        );

        result
    };

    group.bench_function("parse_json/remap", |b| {
        let tform = Remap::new_ast(
            &RemapConfig {
                source: Some(".bar = parse_json!(string!(.foo))".to_owned()),
                file: None,
                timezone: None,
                drop_on_error: true,
                drop_on_abort: true,
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap()
        .0;
        let mut state = tform.new_state();

        let event = {
            let mut event = Event::Log(LogEvent::from("parse me"));
            event
                .as_mut_log()
                .insert(vrl::event_path!("foo"), r#"{"key": "value"}"#.to_owned());
            event
        };

        b.iter_batched(
            || event.clone(),
            |event| json_parser_runner(&tform, &mut state, event),
            BatchSize::SmallInput,
        );
    });

    let coerce_runner = |tform: &Remap<AstRunner>,
                         state: &mut AstRunner,
                         event: Event,
                         timestamp: DateTime<Utc>| {
        let mut outputs = TransformOutputsBuf::new_with_capacity(
            vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
            1,
        );
        tform.transform(state, event, &mut outputs);
        let result = outputs.take_primary();
        let output_1 = result.first().unwrap().as_log();

        debug_assert_eq!(
            output_1.get(event_path!("number")).unwrap(),
            &Value::Integer(1234)
        );
        debug_assert_eq!(
            output_1.get(event_path!("bool")).unwrap(),
            &Value::Boolean(true)
        );
        debug_assert_eq!(
            output_1.get(event_path!("timestamp")).unwrap(),
            &Value::Timestamp(timestamp),
        );

        result
    };

    group.bench_function("coerce/remap", |b| {
        let tform =
            Remap::new_ast(&RemapConfig {
                source: Some(indoc! {r#"
                    .number = to_int!(.number)
                    .bool = to_bool!(.bool)
                    .timestamp = parse_timestamp!(string!(.timestamp), format: "%d/%m/%Y:%H:%M:%S %z")
                "#}
                .to_owned()),
                file: None,
                timezone: None,
                drop_on_error: true,
                drop_on_abort: true,
                    ..Default::default()
            }, &Default::default())
            .unwrap()
            .0;
        let mut state = tform.new_state();

        let mut event = Event::Log(LogEvent::from("coerce me"));
        for &(key, value) in &[
            ("number", "1234"),
            ("bool", "yes"),
            ("timestamp", "19/06/2019:17:20:49 -0400"),
        ] {
            event.as_mut_log().insert(event_path!(key), value.to_owned());
        }

        let timestamp =
            DateTime::parse_from_str("19/06/2019:17:20:49 -0400", "%d/%m/%Y:%H:%M:%S %z")
                .unwrap()
                .with_timezone(&Utc);

        b.iter_batched(
            || event.clone(),
            |event| coerce_runner(&tform, &mut state, event, timestamp),
            BatchSize::SmallInput,
        );
    });
}

// Keep the executed path short while retaining a large compiled expression tree.
// This exposes setup costs that can otherwise be hidden by expensive event work.
fn benchmark_remap_huge(c: &mut Criterion) {
    // Repeat the cold assignments to reach roughly 321 KB without adding new fields.
    let branches = (0..256)
        .cycle()
        .take(256 * 61)
        .map(|index| format!(".field_{index} = \"value\""))
        .collect::<Vec<_>>()
        .join("\n");
    let source = format!("if .branch == true {{\n{branches}\n}}\n.processed = true");
    let (definition, _) = Remap::new_ast(
        &RemapConfig {
            source: Some(source),
            ..Default::default()
        },
        &TransformContext::default(),
    )
    .unwrap();
    let shared: Arc<dyn ErasedSyncTransform> = Arc::new(definition);
    let mut group = c.benchmark_group("remap/huge");
    for size in [1, 32, 256] {
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::from_parameter(size), &size, |b, &size| {
            b.iter_batched(
                || {
                    let events = (0..size)
                        .map(|_| LogEvent::from("test"))
                        .collect::<Vec<_>>();
                    let output = TransformOutputsBuf::new_with_capacity(
                        vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
                        size,
                    );
                    (vec![vector::event::EventArray::Logs(events)], output)
                },
                |(arrays, mut output)| {
                    shared.transform_batch(arrays, &mut output);
                    std::hint::black_box(output);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

// The cost of metric edits in each mode: one tag on a metric with many tags, and all the tags of
// that metric. Then the count of histograms with more and more buckets, which only `atomic` edits
// can change.
#[allow(
    clippy::too_many_lines,
    reason = "Keep each case next to the check that its edit applies."
)]
fn benchmark_remap_metrics(c: &mut Criterion) {
    const BOTH_MODES: &[(&str, MetricEditMode)] = &[
        ("legacy", MetricEditMode::Legacy),
        ("atomic", MetricEditMode::Atomic),
    ];
    const ATOMIC: &[(&str, MetricEditMode)] = &[("atomic", MetricEditMode::Atomic)];
    let tags = (0..100)
        .map(|index| (format!("tag_{index}"), "value".to_owned()))
        .collect::<MetricTags>();
    let tagged = Metric::new(
        "requests",
        MetricKind::Incremental,
        MetricValue::Counter { value: 1.0 },
    )
    .with_tags(Some(tags));
    let mut with_env = tagged.clone();
    with_env.replace_tag("env".to_owned(), "prod".to_owned());
    let mut merged = with_env.clone();
    merged.replace_tag("region".to_owned(), "us".to_owned());
    let mut cases = vec![
        (
            "set_tag".to_owned(),
            r#".tags.env = "prod""#,
            BOTH_MODES,
            tagged.clone(),
            with_env,
        ),
        (
            "merge_tags".to_owned(),
            r#".tags = merge(object(.tags) ?? {}, {"env": "prod", "region": "us"})"#,
            BOTH_MODES,
            tagged,
            merged,
        ),
    ];
    for size in [10_u32, 30, 100, 1000] {
        let buckets: Vec<_> = (0..size)
            .map(|index| Bucket {
                upper_limit: f64::from(index),
                count: 1,
            })
            .collect();
        let histogram = |count| {
            Metric::new(
                "latency",
                MetricKind::Absolute,
                MetricValue::AggregatedHistogram {
                    buckets: buckets.clone(),
                    count,
                    sum: Some(500.0),
                },
            )
        };
        cases.push((
            format!("set_histogram_count/{size}"),
            ".aggregated_histogram.count = 2000",
            ATOMIC,
            histogram(u64::from(size)),
            histogram(2000),
        ));
    }

    let mut group = c.benchmark_group("remap/metrics");
    for (name, source, modes, metric, expected) in cases {
        for (config, drop_on_error, mode_name, metric_edit_mode) in
            modes.iter().flat_map(|&(mode_name, metric_edit_mode)| {
                [("default", false), ("drop_on_error", true)].map(|(config, drop_on_error)| {
                    (config, drop_on_error, mode_name, metric_edit_mode)
                })
            })
        {
            let (tform, _) = Remap::new_ast(
                &RemapConfig {
                    source: Some(source.to_owned()),
                    metric_edit_mode,
                    drop_on_error,
                    drop_on_abort: drop_on_error,
                    ..Default::default()
                },
                &TransformContext::default(),
            )
            .unwrap();
            let mut state = tform.new_state();
            let run = |state: &mut AstRunner, event: Event| {
                let mut outputs = TransformOutputsBuf::new_with_capacity(
                    vec![TransformOutput::new(DataType::all_bits(), HashMap::new())],
                    1,
                );
                tform.transform(state, event, &mut outputs);
                outputs.take_primary()
            };

            // The edit must apply, or the benchmark measures an ignored write.
            let output: Vec<_> = run(&mut state, Event::Metric(metric.clone()))
                .into_events()
                .collect();
            assert_eq!(output.len(), 1, "{name}");
            let edited = output[0].as_metric();
            assert_eq!(edited.series(), expected.series(), "{name}");
            assert_eq!(edited.value(), expected.value(), "{name}");

            let event = Event::Metric(metric.clone());
            group.bench_function(format!("{name}/{mode_name}/{config}"), |b| {
                b.iter_batched(
                    || event.clone(),
                    |event| run(&mut state, event),
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}
