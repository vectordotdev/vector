use core::fmt;
use std::{num::NonZeroUsize, time::Duration};

use criterion::{
    BatchSize, BenchmarkGroup, BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group,
    measurement::WallTime,
};
use indexmap::IndexMap;
use vector::transforms::reduce::{config::ReduceConfig, transform::Reduce};
use vector_lib::{lookup::lookup_v2::ConfigTargetPath, transform::Transform};

use crate::common::{FixedLogStream, consume};

#[derive(Debug)]
struct Param {
    slug: &'static str,
    input: FixedLogStream,
    reduce_config: ReduceConfig,
}

impl fmt::Display for Param {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.slug)
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::default_trait_access,
    reason = "Keep inferred defaults where concrete type names need a separate import or API cleanup."
)]
fn reduce(c: &mut Criterion) {
    let mut group: BenchmarkGroup<WallTime> =
        c.benchmark_group("vector::transforms::reduce::Reduce");
    group.sampling_mode(SamplingMode::Auto);

    let fixed_stream = FixedLogStream::new(
        NonZeroUsize::new(128).unwrap(),
        NonZeroUsize::new(2).unwrap(),
    );
    {
        let param = &Param {
            slug: "proof_of_concept",
            input: fixed_stream,
            reduce_config: ReduceConfig {
                expire_after_ms: Duration::from_secs(30),
                end_every_period_ms: None,
                flush_period_ms: Duration::from_secs(1),
                group_by: vec![ConfigTargetPath::from("message")],
                merge_strategies: IndexMap::default(),
                ends_when: None,
                starts_when: None,
                max_events: None,
                // This benchmark builds a single-task `Reduce` directly.
                concurrency: NonZeroUsize::MIN,
            },
        };
        group.throughput(Throughput::Elements(param.input.len() as u64));
        group.bench_with_input(BenchmarkId::new("transform", param), &param, |b, param| {
            b.to_async(tokio::runtime::Runtime::new().unwrap())
                .iter_batched(
                    || {
                        let reduce = Transform::event_task(
                            Reduce::new(
                                &param.reduce_config,
                                &Default::default(),
                                &Default::default(),
                            )
                            .unwrap(),
                        )
                        .into_task();
                        (Box::new(reduce), Box::pin(param.input.clone()))
                    },
                    |(reduce, input)| async {
                        let output = reduce.transform_events(input);
                        consume(output);
                    },
                    BatchSize::SmallInput,
                );
        });
    }
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(5))
        .measurement_time(Duration::from_mins(2))
        // degree of noise to ignore in measurements, here 1%
        .noise_threshold(0.01)
        // likelihood of noise registering as difference, here 5%
        .significance_level(0.05)
        // likelihood of capturing the true runtime, here 95%
        .confidence_level(0.95)
        // total number of bootstrap resamples, higher is less noisy but slower
        .nresamples(100_000)
        // total samples to collect within the set measurement time
        .sample_size(150);
    targets = reduce
);
