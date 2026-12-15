//! Validates native tracer traffic relayed by the `datadog_agent` source and the
//! `datadog_traces` sink. See `tests/e2e/datadog-traces/README.md`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{Debug, Write as _},
    fs,
    path::Path,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use datadog_proto::trace::{AgentPayload, Span, TraceChunk, TracerPayload};
use prost::Message;
use serde::Serialize;
use similar_asserts::SimpleDiff;
use vector_common::decompression::CappedDecoder;

use super::*;

mod rules;

use rules::{BackedBy, RFC_BASE, RULES, Rule, Status, rfc_target};

const OUTPUT: &str = "/output/datadog-traces";
const TRACES_ENDPOINT: &str = "/api/v0.2/traces";
/// Differences shown in the error, so CI logs are debuggable without the evidence volume.
const LOGGED_DIFFERENCES: usize = 3;
const LOGGED_DIFFERENCE_BYTES: usize = 4_000;
const REQUIRED_TRACERS: &[&str] = &["nodejs", "python", "rust"];
/// Checkouts sent by `workload/python/client.py`.
const CHECKOUTS: usize = 6;
const CHECKOUT_RESOURCE: &str = "GET /checkout/<int:order>";
const REQUIRED_SERVICES: &[&str] = &[
    "frontend",
    "frontend-cache",
    "pricing",
    "inventory",
    "inventory-db",
];

fn decode_payloads(response: &FakeIntakeResponseRaw) -> Result<Vec<AgentPayload>, String> {
    response
        .payloads
        .iter()
        .map(|payload| {
            let body = BASE64_STANDARD
                .decode(&payload.data)
                .map_err(|error| format!("invalid base64 payload: {error}"))?;
            let body = match payload.encoding.as_str() {
                "" | "identity" => body,
                "gzip" => CappedDecoder::gzip(body.as_slice())
                    .decompress()
                    .map_err(|error| format!("invalid gzip payload: {error}"))?,
                "zstd" => CappedDecoder::zstd(body.as_slice())
                    .and_then(CappedDecoder::decompress)
                    .map_err(|error| format!("invalid zstd payload: {error}"))?,
                encoding => return Err(format!("unsupported payload encoding: {encoding}")),
            };
            AgentPayload::decode(body.as_slice())
                .map_err(|error| format!("invalid AgentPayload: {error}"))
        })
        .collect()
}

const TRACE_ID_HIGH_TAG: &str = "_dd.p.tid";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TidTag {
    Absent,
    Valid(u64),
    Invalid,
}

fn parse_tid_tag(span: &Span) -> TidTag {
    let Some(value) = span.meta.get(TRACE_ID_HIGH_TAG) else {
        return TidTag::Absent;
    };
    if value.is_empty() {
        return TidTag::Valid(0);
    }
    if value.len() > 16 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return TidTag::Invalid;
    }
    u64::from_str_radix(value, 16).map_or(TidTag::Invalid, TidTag::Valid)
}

fn combine_trace_id(high: u64, low: u64) -> u128 {
    (u128::from(high) << 64) | u128::from(low)
}

/// A singleton `AgentPayload` -> `TracerPayload` -> `TraceChunk` -> Span, so every decoded
/// field is compared but grouping is not.
fn record(
    agent: &AgentPayload,
    tracer: &TracerPayload,
    chunk: &TraceChunk,
    span: Span,
) -> AgentPayload {
    let mut record = agent.clone();
    let mut tracer = tracer.clone();
    let mut chunk = chunk.clone();
    chunk.spans = vec![span];
    tracer.chunks = vec![chunk];
    record.tracer_payloads = vec![tracer];
    record
}

const TID_PATH: &str = "span.meta._dd.p.tid";

/// Flattens a singleton record into `path -> value`, leaving out default scalars, so a path
/// is present only where a record carries a value. Destructuring keeps it exhaustive: a new
/// proto field doesn't compile until it's listed here.
#[expect(clippy::too_many_lines, reason = "one line per proto field")]
fn flatten(record: &AgentPayload) -> BTreeMap<String, String> {
    fn scalar<T: Debug + Default + PartialEq>(
        out: &mut BTreeMap<String, String>,
        path: &str,
        value: &T,
    ) {
        if *value != T::default() {
            out.insert(path.into(), format!("{value:?}"));
        }
    }
    fn entries<V: Debug>(
        out: &mut BTreeMap<String, String>,
        path: &str,
        map: &BTreeMap<String, V>,
    ) {
        for (key, value) in map {
            out.insert(format!("{path}.{key}"), format!("{value:?}"));
        }
    }

    let AgentPayload {
        host_name,
        env,
        tracer_payloads,
        tags,
        agent_version,
        target_tps,
        error_tps,
        rare_sampler_enabled,
        idx_tracer_payloads,
    } = record;
    let [
        TracerPayload {
            container_id,
            language_name,
            language_version,
            tracer_version,
            runtime_id,
            chunks,
            tags: tracer_tags,
            env: tracer_env,
            hostname,
            app_version,
            container_debug,
        },
    ] = tracer_payloads.as_slice()
    else {
        panic!("not a singleton record")
    };
    let [
        TraceChunk {
            priority,
            origin,
            spans,
            tags: chunk_tags,
            dropped_trace,
        },
    ] = chunks.as_slice()
    else {
        panic!("not a singleton record")
    };
    let [
        Span {
            service,
            name,
            resource,
            trace_id,
            span_id,
            parent_id,
            start,
            duration,
            error,
            meta,
            metrics,
            r#type,
            meta_struct,
            span_links,
            span_events,
        },
    ] = spans.as_slice()
    else {
        panic!("not a singleton record")
    };

    let mut out = BTreeMap::new();
    scalar(&mut out, "payload.host_name", host_name);
    scalar(&mut out, "payload.env", env);
    entries(&mut out, "payload.tags", tags);
    scalar(&mut out, "payload.agent_version", agent_version);
    scalar(&mut out, "payload.target_tps", target_tps);
    scalar(&mut out, "payload.error_tps", error_tps);
    scalar(
        &mut out,
        "payload.rare_sampler_enabled",
        rare_sampler_enabled,
    );
    scalar(&mut out, "payload.idx_tracer_payloads", idx_tracer_payloads);
    scalar(&mut out, "tracer.container_id", container_id);
    scalar(&mut out, "tracer.language_name", language_name);
    scalar(&mut out, "tracer.language_version", language_version);
    scalar(&mut out, "tracer.tracer_version", tracer_version);
    scalar(&mut out, "tracer.runtime_id", runtime_id);
    entries(&mut out, "tracer.tags", tracer_tags);
    scalar(&mut out, "tracer.env", tracer_env);
    scalar(&mut out, "tracer.hostname", hostname);
    scalar(&mut out, "tracer.app_version", app_version);
    scalar(&mut out, "tracer.container_debug", container_debug);
    scalar(&mut out, "chunk.priority", priority);
    scalar(&mut out, "chunk.origin", origin);
    entries(&mut out, "chunk.tags", chunk_tags);
    scalar(&mut out, "chunk.dropped_trace", dropped_trace);
    scalar(&mut out, "span.service", service);
    scalar(&mut out, "span.name", name);
    scalar(&mut out, "span.resource", resource);
    scalar(&mut out, "span.trace_id", trace_id);
    scalar(&mut out, "span.span_id", span_id);
    scalar(&mut out, "span.parent_id", parent_id);
    scalar(&mut out, "span.start", start);
    scalar(&mut out, "span.duration", duration);
    scalar(&mut out, "span.error", error);
    entries(&mut out, "span.meta", meta);
    entries(&mut out, "span.metrics", metrics);
    scalar(&mut out, "span.type", r#type);
    entries(&mut out, "span.meta_struct", meta_struct);
    scalar(&mut out, "span.span_links", span_links);
    scalar(&mut out, "span.span_events", span_events);
    out
}

/// An RFC model record, plus what the model knows about it to narrow difference paths.
struct Expected {
    record: AgentPayload,
    /// `_dd.p.tid` copied from a tagged sibling in the chunk.
    inherited_tid: bool,
    /// Input `meta` values of keys also in `metrics`.
    collisions: BTreeMap<String, String>,
    /// Paths the input or expected record carries a value on.
    touched: BTreeSet<String>,
}

/// Narrows a differing path to the `[...]` form a rule in `rules.toml` owns.
fn qualify(path: &str, expected: &Expected, actual: &BTreeMap<String, String>) -> String {
    if path == TID_PATH && expected.inherited_tid && !actual.contains_key(path) {
        return format!("{path}[not inherited]");
    }
    if let Some(key) = path.strip_prefix("span.meta.")
        && let Some(input) = expected.collisions.get(key)
        && actual.get(path) == Some(&format!("{input:?}"))
    {
        return format!("span.meta[kept with span.metrics].{key}");
    }
    path.to_string()
}

/// Full 64-bit `Span.traceID` and `Span.spanID`. The high bits are `_dd.p.tid`, which is
/// compared as a field so a missing tag is attributed rather than unmatched.
type SpanKey = (u64, u64);

/// RFC model records, resolving chunk-scoped 128-bit trace IDs and canonicalizing
/// `_dd.p.tid` per RFC 25329 before `rfc_target`.
fn expected_records(payloads: &[AgentPayload]) -> BTreeMap<SpanKey, Vec<Expected>> {
    let mut records: BTreeMap<SpanKey, Vec<Expected>> = BTreeMap::new();
    for agent in payloads {
        for tracer in &agent.tracer_payloads {
            for chunk in &tracer.chunks {
                let mut tagged_by_low: BTreeMap<u64, BTreeSet<u128>> = BTreeMap::new();
                for span in &chunk.spans {
                    if let TidTag::Valid(high) = parse_tid_tag(span) {
                        tagged_by_low
                            .entry(span.trace_id)
                            .or_default()
                            .insert(combine_trace_id(high, span.trace_id));
                    }
                }
                for span in &chunk.spans {
                    let tag = parse_tid_tag(span);
                    let combined = match tag {
                        TidTag::Invalid => continue,
                        TidTag::Valid(high) => combine_trace_id(high, span.trace_id),
                        TidTag::Absent => match tagged_by_low.get(&span.trace_id) {
                            Some(ids) if ids.len() == 1 => *ids.first().expect("len == 1"),
                            Some(_) => continue,
                            None => u128::from(span.trace_id),
                        },
                    };
                    if combined == 0 {
                        continue;
                    }
                    let high = (combined >> 64) as u64;
                    let mut normalized = span.clone();
                    if high != 0 {
                        normalized
                            .meta
                            .insert(TRACE_ID_HIGH_TAG.into(), format!("{high:016x}"));
                    } else {
                        normalized.meta.remove(TRACE_ID_HIGH_TAG);
                    }
                    let input = record(agent, tracer, chunk, span.clone());
                    let expected = rfc_target(record(agent, tracer, chunk, normalized));
                    let inherited_tid = tag == TidTag::Absent && high != 0;
                    let collisions: BTreeMap<_, _> = span
                        .meta
                        .iter()
                        .filter(|(key, _)| span.metrics.contains_key(*key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    let mut touched: BTreeSet<_> = flatten(&input)
                        .into_keys()
                        .chain(flatten(&expected).into_keys())
                        .collect();
                    if inherited_tid {
                        touched.insert(format!("{TID_PATH}[not inherited]"));
                    }
                    for key in collisions.keys() {
                        touched.insert(format!("span.meta[kept with span.metrics].{key}"));
                    }
                    records
                        .entry((span.trace_id, span.span_id))
                        .or_default()
                        .push(Expected {
                            record: expected,
                            inherited_tid,
                            collisions,
                            touched,
                        });
                }
            }
        }
    }
    records
}

/// Actual records, as sent, keyed like `expected_records`.
fn output_records(payloads: &[AgentPayload]) -> BTreeMap<SpanKey, Vec<AgentPayload>> {
    let mut records: BTreeMap<SpanKey, Vec<AgentPayload>> = BTreeMap::new();
    for agent in payloads {
        for tracer in &agent.tracer_payloads {
            for chunk in &tracer.chunks {
                for span in &chunk.spans {
                    records
                        .entry((span.trace_id, span.span_id))
                        .or_default()
                        .push(record(agent, tracer, chunk, span.clone()));
                }
            }
        }
    }
    records
}

/// An expected record and the actual record paired with it, or either one alone.
struct Difference {
    key: SpanKey,
    expected: Option<AgentPayload>,
    actual: Option<AgentPayload>,
    /// Differing paths, qualified for rule ownership; `span` when there's no counterpart.
    paths: Vec<String>,
}

impl Difference {
    fn fails(&self) -> bool {
        self.paths.iter().any(|path| path_fails(path))
    }

    fn describe(&self) -> String {
        let mut text = format!("trace_id={:016x} span_id={:016x}\n", self.key.0, self.key.1);
        for path in &self.paths {
            let owners: Vec<_> = RULES
                .iter()
                .filter(|rule| rule.owns(path))
                .map(|rule| rule.id.as_str())
                .collect();
            let verdict = if path_fails(path) {
                "FAIL"
            } else {
                "not implemented"
            };
            let owners = if owners.is_empty() {
                "no rule".to_string()
            } else {
                owners.join(", ")
            };
            writeln!(text, "  {verdict}: {path} ({owners})").expect("writing to a String");
        }
        // Contextual diff keeps changed fields visible in CI logs; strip terminal styling.
        text + &strip_ansi_escapes::strip_str(
            SimpleDiff::from_str(
                &format!("{:#?}", self.expected),
                &format!("{:#?}", self.actual),
                "expected",
                "actual",
            )
            .to_string(),
        )
    }
}

/// A difference fails unless every rule owning it is not implemented yet.
fn path_fails(path: &str) -> bool {
    let mut owners = RULES.iter().filter(|rule| rule.owns(path)).peekable();
    owners.peek().is_none() || owners.any(|rule| rule.status == Status::Implemented)
}

fn differing<'a>(
    expected: &'a BTreeMap<String, String>,
    actual: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = &'a str> {
    expected
        .keys()
        .chain(actual.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| expected.get(*path) != actual.get(*path))
        .map(String::as_str)
}

struct Comparison {
    differences: Vec<Difference>,
    touched: BTreeSet<String>,
}

/// Compares expected and actual records as a multiset per span identity, ignoring grouping
/// and order. Exact matches pair first, then each remaining expected record pairs with the
/// closest actual record.
fn compare_records(input: &[AgentPayload], output: &[AgentPayload]) -> Comparison {
    let mut actual_by_key = output_records(output);
    let mut comparison = Comparison {
        differences: Vec::new(),
        touched: BTreeSet::new(),
    };
    let unpaired = |key, expected: Option<AgentPayload>, actual: Option<AgentPayload>| Difference {
        key,
        expected,
        actual,
        paths: vec!["span".into()],
    };
    for (key, mut expected) in expected_records(input) {
        // Spans tagged in the input match first, so an inherited tag can't take their match.
        expected.sort_by_key(|expected| expected.inherited_tid);
        let mut actual: Vec<_> = actual_by_key
            .remove(&key)
            .unwrap_or_default()
            .into_iter()
            .map(|record| {
                let flat = flatten(&record);
                (record, flat)
            })
            .collect();
        let mut unmatched = Vec::new();
        for expected in expected {
            comparison.touched.extend(expected.touched.iter().cloned());
            let flat = flatten(&expected.record);
            match actual.iter().position(|(_, actual)| *actual == flat) {
                Some(index) => drop(actual.remove(index)),
                None => unmatched.push((expected, flat)),
            }
        }
        // ponytail: greedy closest pairing; use an optimal assignment if repeated span
        // identities ever pair wrongly.
        for (expected, flat) in unmatched {
            let closest =
                (0..actual.len()).min_by_key(|index| differing(&flat, &actual[*index].1).count());
            let Some(index) = closest else {
                comparison
                    .differences
                    .push(unpaired(key, Some(expected.record), None));
                continue;
            };
            let (record, actual_flat) = actual.remove(index);
            let paths = differing(&flat, &actual_flat)
                .map(|path| qualify(path, &expected, &actual_flat))
                .collect();
            comparison.differences.push(Difference {
                key,
                expected: Some(expected.record),
                actual: Some(record),
                paths,
            });
        }
        for (record, _) in actual {
            comparison
                .differences
                .push(unpaired(key, None, Some(record)));
        }
    }
    for (key, records) in actual_by_key {
        for record in records {
            comparison
                .differences
                .push(unpaired(key, None, Some(record)));
        }
    }
    comparison
}

/// Failing differences, described.
fn compare(input: &[AgentPayload], output: &[AgentPayload]) -> Vec<String> {
    compare_records(input, output)
        .differences
        .iter()
        .filter(|difference| difference.fails())
        .map(Difference::describe)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleResult {
    /// Implemented, and no record differs on its fields.
    Holds,
    /// Implemented, but a record differs on its fields.
    Broken,
    /// Not implemented, and the output still differs on its fields.
    NotImplemented,
    /// Not implemented, but no record differs on its fields anymore.
    NowHolds,
    /// No record carries a value on its fields, so this run can't check it.
    NotExercised,
}

fn rule_results(comparison: &Comparison) -> Vec<(&'static Rule, RuleResult)> {
    RULES
        .iter()
        .map(|rule| {
            let differs = comparison
                .differences
                .iter()
                .flat_map(|difference| &difference.paths)
                .any(|path| rule.owns(path));
            let exercised = differs || comparison.touched.iter().any(|path| rule.owns(path));
            let result = match (exercised, rule.status, differs) {
                (false, ..) => RuleResult::NotExercised,
                (true, Status::Implemented, false) => RuleResult::Holds,
                (true, Status::Implemented, true) => RuleResult::Broken,
                (true, Status::NotImplemented, true) => RuleResult::NotImplemented,
                (true, Status::NotImplemented, false) => RuleResult::NowHolds,
            };
            (rule, result)
        })
        .collect()
}

fn rules_table(results: &[(&Rule, RuleResult)]) -> String {
    let mut table = String::from(
        "| Rule | Status | Result | Backed by | Owner |\n| --- | --- | --- | --- | --- |\n",
    );
    for (rule, result) in results {
        // ponytail: shown, not enforced, until the rfc-only rules get their confirmation.
        let backed_by = match (rule.backed_by, &rule.confirmed) {
            (BackedBy::RfcOnly, None) => "RfcOnly (unconfirmed)".to_string(),
            (backed_by, _) => format!("{backed_by:?}"),
        };
        writeln!(
            table,
            "| [`{}`]({RFC_BASE}{}) {} | {:?} | {result:?} | {backed_by} | {} |",
            rule.id,
            rule.rfc,
            rule.description,
            rule.status,
            rule.owner.as_deref().unwrap_or("-"),
        )
        .expect("writing to a String cannot fail");
    }
    table
}

#[derive(Default, Serialize)]
struct Coverage {
    tracers: BTreeMap<String, usize>,
    services: BTreeMap<String, usize>,
    priorities: BTreeMap<i32, usize>,
    spans: usize,
    traces: usize,
    /// Checkout traces, and those with spans from every required tracer.
    checkouts: usize,
    complete_checkouts: usize,
    root_spans: usize,
    cross_service_parents: usize,
    traces_across_tracer_payloads: usize,
    multi_service_chunks: usize,
    max_chunks_per_tracer_payload: usize,
    error_spans: usize,
    trace_id_high_tags: usize,
    span_links: usize,
    span_events: usize,
    idx_tracer_payloads: usize,
}

impl Coverage {
    fn new(payloads: &[AgentPayload]) -> Self {
        let mut coverage = Self::default();
        let mut tracer_payloads_by_trace = BTreeMap::<u64, BTreeSet<usize>>::new();
        let mut tracers_by_trace = BTreeMap::<u64, BTreeSet<&str>>::new();
        let mut checkout_traces = BTreeSet::new();
        let mut services_by_span = BTreeMap::new();
        let mut parents = Vec::new();
        coverage.idx_tracer_payloads = payloads
            .iter()
            .map(|payload| payload.idx_tracer_payloads.len())
            .sum();
        let tracers = payloads.iter().flat_map(|payload| &payload.tracer_payloads);
        for (index, tracer) in tracers.enumerate() {
            coverage.max_chunks_per_tracer_payload = coverage
                .max_chunks_per_tracer_payload
                .max(tracer.chunks.len());
            for chunk in &tracer.chunks {
                *coverage.priorities.entry(chunk.priority).or_default() += 1;
                let services: BTreeSet<_> = chunk.spans.iter().map(|span| &span.service).collect();
                coverage.multi_service_chunks += usize::from(services.len() > 1);
                for span in &chunk.spans {
                    *coverage
                        .tracers
                        .entry(tracer.language_name.clone())
                        .or_default() += 1;
                    *coverage.services.entry(span.service.clone()).or_default() += 1;
                    tracer_payloads_by_trace
                        .entry(span.trace_id)
                        .or_default()
                        .insert(index);
                    tracers_by_trace
                        .entry(span.trace_id)
                        .or_default()
                        .insert(&tracer.language_name);
                    services_by_span.insert((span.trace_id, span.span_id), &span.service);
                    if span.parent_id == 0 {
                        coverage.root_spans += 1;
                        if span.resource == CHECKOUT_RESOURCE {
                            checkout_traces.insert(span.trace_id);
                        }
                    } else {
                        parents.push((span.trace_id, span.parent_id, &span.service));
                    }
                    coverage.error_spans +=
                        usize::from(span.error != 0 && span.meta.contains_key("error.message"));
                    coverage.trace_id_high_tags +=
                        usize::from(span.meta.contains_key(TRACE_ID_HIGH_TAG));
                    coverage.span_links += span.span_links.len();
                    coverage.span_events += span.span_events.len();
                }
            }
        }
        coverage.spans = coverage.services.values().sum();
        coverage.traces = tracer_payloads_by_trace.len();
        coverage.checkouts = checkout_traces.len();
        coverage.complete_checkouts = checkout_traces
            .iter()
            .filter(|trace_id| tracers_by_trace[*trace_id].len() == REQUIRED_TRACERS.len())
            .count();
        coverage.traces_across_tracer_payloads = tracer_payloads_by_trace
            .values()
            .filter(|tracer_payloads| tracer_payloads.len() > 1)
            .count();
        coverage.cross_service_parents = parents
            .into_iter()
            .filter(|(trace_id, parent_id, service)| {
                services_by_span
                    .get(&(*trace_id, *parent_id))
                    .is_some_and(|parent_service| parent_service != service)
            })
            .count();
        coverage
    }

    fn missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for tracer in REQUIRED_TRACERS {
            if !self.tracers.contains_key(*tracer) {
                missing.push(format!("Missing tracer: {tracer}"));
            }
        }
        for service in REQUIRED_SERVICES {
            if !self.services.contains_key(*service) {
                missing.push(format!("Missing service: {service}"));
            }
        }
        // A tracer that failed to flush would otherwise only reduce coverage.
        if self.checkouts != CHECKOUTS || self.complete_checkouts != CHECKOUTS {
            missing.push(format!(
                "Expected {CHECKOUTS} checkout traces with spans from every tracer, found {} ({} complete)",
                self.checkouts, self.complete_checkouts
            ));
        }
        // Auto keep and user keep.
        for priority in [1, 2] {
            if !self.priorities.contains_key(&priority) {
                missing.push(format!("Missing sampling priority: {priority}"));
            }
        }
        for (shape, count) in [
            ("root_spans", self.root_spans),
            ("cross_service_parents", self.cross_service_parents),
            (
                "traces_across_tracer_payloads",
                self.traces_across_tracer_payloads,
            ),
            ("multi_service_chunks", self.multi_service_chunks),
            ("error_spans", self.error_spans),
            ("trace_id_high_tags", self.trace_id_high_tags),
            ("span_links", self.span_links),
            ("span_events", self.span_events),
        ] {
            if count == 0 {
                missing.push(format!("Missing trace shape: {shape}"));
            }
        }
        if self.max_chunks_per_tracer_payload < 2 {
            missing.push("Missing trace shape: multiple chunks in a tracer payload".into());
        }
        missing
    }
}

fn write(directory: &Path, name: &str, contents: &str) -> Result<(), String> {
    fs::write(directory.join(name), contents).map_err(|error| format!("{name}: {error}"))
}

fn validate_captures(
    directory: &Path,
    input: &[AgentPayload],
    output: &[AgentPayload],
) -> Result<String, String> {
    write(directory, "input.txt", &format!("{input:#?}"))?;
    write(directory, "output.txt", &format!("{output:#?}"))?;
    let coverage = Coverage::new(input);
    let coverage_json = serde_json::to_string_pretty(&coverage).unwrap();
    write(directory, "coverage.json", &coverage_json)?;
    let comparison = compare_records(input, output);
    let (failing, reported): (Vec<_>, Vec<_>) = comparison
        .differences
        .iter()
        .partition(|difference| difference.fails());
    let failing: Vec<_> = failing.into_iter().map(Difference::describe).collect();
    let all: Vec<_> = failing
        .iter()
        .cloned()
        .chain(reported.iter().map(|difference| difference.describe()))
        .collect();
    write(directory, "differences.txt", &all.join("\n\n"))?;

    let mut failures = Vec::new();
    // The source discards indexed payloads, which then also show up as missing coverage.
    if coverage.idx_tracer_payloads > 0 {
        failures.push(format!(
            "The Agent sent {} indexed tracer payloads; check `disable-convert-traces` and tracer protocols",
            coverage.idx_tracer_payloads
        ));
    }
    failures.extend(coverage.missing());
    if !failing.is_empty() {
        failures.push(format!(
            "{} span records differ on fields owned by an implemented rule or by no rule; see differences.txt",
            failing.len()
        ));
    }
    let results = rule_results(&comparison);
    for (rule, result) in &results {
        if *result == RuleResult::NowHolds {
            failures.push(format!(
                "`{}` now holds on every record: set its status to \"implemented\" in tests/data/trace-model/rules.toml",
                rule.id
            ));
        }
    }
    let rules = rules_table(&results);
    let result = if failures.is_empty() {
        format!(
            "PASS: every span record matches the RFC model, with unchanged multiplicity, apart from {} records that differ only on not-implemented rules.",
            reported.len()
        )
    } else {
        failures.join("\n")
    };
    let summary = format!(
        "# Datadog Agent trace validation\n\n```json\n{coverage_json}\n```\n\n{rules}\n{result}\n"
    );
    write(directory, "summary.md", &summary)?;
    if failures.is_empty() {
        return Ok(summary);
    }
    failures.push(rules);
    for difference in failing.iter().take(LOGGED_DIFFERENCES) {
        failures.push(truncate(difference, LOGGED_DIFFERENCE_BYTES));
    }
    Err(failures.join("\n\n"))
}

fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let end = text.floor_char_boundary(max_bytes);
    let kept = text.get(..end).unwrap_or_default();
    format!("{kept}\n... ({} more bytes)", text.len() - end)
}

async fn captured_payloads(base: &str) -> Vec<AgentPayload> {
    let response = get_fakeintake_payloads::<FakeIntakeResponseRaw>(base, TRACES_ENDPOINT).await;
    decode_payloads(&response).unwrap_or_else(|error| panic!("{base}: {error}"))
}

#[tokio::test]
#[expect(
    clippy::print_stdout,
    reason = "vdev runs nextest with --no-capture, so the rules table reaches the CI log."
)]
async fn trace_relay() {
    vector::test_util::trace_init();
    let input = captured_payloads(&fake_intake_agent_address()).await;
    let output = captured_payloads(&fake_intake_vector_address()).await;
    match validate_captures(Path::new(OUTPUT), &input, &output) {
        Ok(summary) => println!("{summary}"),
        Err(error) => panic!("{error}"),
    }
}

#[cfg(test)]
mod tests {
    use datadog_proto::trace::{Span, SpanEvent, SpanLink, TraceChunk, TracerPayload};

    use super::rules::fixtures::*;
    use super::*;

    fn span(service: &str, trace_id: u64, span_id: u64, parent_id: u64) -> Span {
        Span {
            service: service.into(),
            trace_id,
            span_id,
            parent_id,
            ..Default::default()
        }
    }

    fn tracer(language: &str, chunks: Vec<Vec<Span>>) -> TracerPayload {
        TracerPayload {
            language_name: language.into(),
            chunks: chunks
                .into_iter()
                .enumerate()
                .map(|(index, spans)| TraceChunk {
                    // Alternate auto keep and user keep.
                    priority: if index % 2 == 0 { 1 } else { 2 },
                    spans,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Checkout traces covering every required tracer, service and shape.
    fn covered() -> Vec<AgentPayload> {
        let (mut python, mut nodejs, mut rust) = (Vec::new(), Vec::new(), Vec::new());
        for trace_id in 1..=u64::try_from(CHECKOUTS).unwrap() {
            let mut root = span("frontend", trace_id, 1, 0);
            root.resource = CHECKOUT_RESOURCE.into();
            root.meta
                .insert(TRACE_ID_HIGH_TAG.into(), "6a1b2c3d00000000".into());
            root.span_links.push(SpanLink::default());
            let mut failed = span("frontend-cache", trace_id, 2, 1);
            failed.error = 1;
            failed.meta.insert("error.message".into(), "failed".into());
            failed.span_events.push(SpanEvent::default());
            // Tagged too, so nothing here depends on the status of the inheritance rule.
            failed
                .meta
                .insert(TRACE_ID_HIGH_TAG.into(), "6a1b2c3d00000000".into());
            python.push(vec![root, failed]);
            python.push(vec![span("frontend", trace_id, 6, 1)]);
            nodejs.push(vec![span("pricing", trace_id, 3, 1)]);
            rust.push(vec![
                span("inventory", trace_id, 4, 1),
                span("inventory-db", trace_id, 5, 4),
            ]);
        }
        vec![AgentPayload {
            tracer_payloads: vec![
                tracer("python", python),
                tracer("nodejs", nodejs),
                tracer("rust", rust),
            ],
            ..Default::default()
        }]
    }

    #[test]
    fn coverage_counts_required_shapes() {
        let coverage = Coverage::new(&covered());
        assert!(coverage.missing().is_empty(), "{:?}", coverage.missing());
        assert_eq!(coverage.spans, 6 * CHECKOUTS);
        assert_eq!(coverage.traces, CHECKOUTS);
        assert_eq!(coverage.complete_checkouts, CHECKOUTS);
        assert_eq!(coverage.traces_across_tracer_payloads, CHECKOUTS);
        assert_eq!(coverage.multi_service_chunks, 2 * CHECKOUTS);
        assert_eq!(coverage.cross_service_parents, 4 * CHECKOUTS);
        assert_eq!(coverage.error_spans, CHECKOUTS);

        let mut single_tracer = covered();
        single_tracer[0].tracer_payloads.truncate(1);
        let missing = Coverage::new(&single_tracer).missing();
        for expected in [
            "Missing tracer: rust",
            "Missing service: pricing",
            "Missing trace shape: traces_across_tracer_payloads",
        ] {
            assert!(missing.iter().any(|m| m == expected), "{missing:?}");
        }
    }

    #[test]
    fn coverage_requires_every_checkout_to_be_complete() {
        // One unflushed Node span leaves a checkout without pricing.
        let mut incomplete = covered();
        incomplete[0].tracer_payloads[1].chunks.pop();
        let missing = Coverage::new(&incomplete).missing();
        assert_eq!(
            missing,
            [format!(
                "Expected {CHECKOUTS} checkout traces with spans from every tracer, found {CHECKOUTS} ({} complete)",
                CHECKOUTS - 1
            )]
        );
    }

    #[test]
    fn rules_file_is_well_formed() {
        let ids: BTreeSet<_> = RULES.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids.len(), RULES.len(), "duplicate rule ids");
        for rule in RULES.iter() {
            assert!(!rule.fields.is_empty(), "{} owns no fields", rule.id);
            assert!(
                !rule.description.is_empty(),
                "{} has no description",
                rule.id
            );
        }
    }

    #[test]
    fn rfc_model_matches_hand_written_target() {
        assert_eq!(rfc_target(full_record()), target_record());
    }

    fn results(
        input: &[AgentPayload],
        output: &[AgentPayload],
    ) -> BTreeMap<&'static str, RuleResult> {
        rule_results(&compare_records(input, output))
            .into_iter()
            .map(|(rule, result)| (rule.id.as_str(), result))
            .collect()
    }

    fn implemented(id: &str) -> bool {
        RULES
            .iter()
            .any(|rule| rule.id == id && rule.status == Status::Implemented)
    }

    /// What a rule reports when the output follows the RFC on its fields.
    fn holding(rule: &Rule) -> RuleResult {
        match rule.status {
            Status::Implemented => RuleResult::Holds,
            Status::NotImplemented => RuleResult::NowHolds,
        }
    }

    /// What a rule reports when only its own fields are wrong.
    fn broken_result(rule: &Rule) -> RuleResult {
        match rule.status {
            Status::Implemented => RuleResult::Broken,
            Status::NotImplemented => RuleResult::NotImplemented,
        }
    }

    // The rule tests below hold whatever each rule's status is, so a PR that implements a
    // rule only changes its status in rules.toml.

    #[test]
    fn rfc_target_output_asks_to_mark_not_implemented_rules_implemented() {
        let input = [full_record(), tid_siblings()];
        let output = [target_record(), tid_target()];
        assert_eq!(compare(&input, &output), Vec::<String>::new());
        let results = results(&input, &output);
        for rule in RULES.iter() {
            assert_eq!(results[rule.id.as_str()], holding(rule), "{}", rule.id);
        }

        let pending: Vec<_> = RULES
            .iter()
            .filter(|rule| rule.status == Status::NotImplemented)
            .collect();
        let directory = tempfile::tempdir().unwrap();
        match validate_captures(directory.path(), &input, &output) {
            Ok(_) => assert!(pending.is_empty()),
            Err(error) => {
                for rule in pending {
                    let message =
                        format!("`{}` now holds on every record: set its status", rule.id);
                    assert_eq!(error.matches(&message).count(), 1, "{error}");
                }
            }
        }
    }

    #[test]
    fn breaking_a_rule_flags_only_that_rule() {
        for broken_rule in RULES.iter() {
            let id = broken_rule.id.as_str();
            let (input, output) = broken(id);
            let results = results(&input, &output);
            for rule in RULES.iter() {
                let expected = if rule.id == id {
                    broken_result(rule)
                } else {
                    holding(rule)
                };
                assert_eq!(
                    results[rule.id.as_str()],
                    expected,
                    "{} with {id} broken",
                    rule.id
                );
            }

            // Only a broken implemented rule fails the comparison.
            let differences = compare(&input, &output);
            match broken_rule.status {
                Status::Implemented => {
                    assert_eq!(differences.len(), 1, "{id}");
                    assert!(differences[0].contains("FAIL: "), "{}", differences[0]);
                    assert!(differences[0].contains(id), "{}", differences[0]);
                }
                Status::NotImplemented => {
                    assert_eq!(differences, Vec::<String>::new(), "{id}");
                }
            }
        }
    }

    #[test]
    fn rule_results_report_unexercised_rules() {
        // Default envelopes and explicitly tagged spans carry no value on any other rule's
        // fields.
        let input = covered();
        let results = results(&input, &input);
        for rule in RULES.iter() {
            let expected = match rule.id.as_str() {
                "DD-TID-01" => holding(rule),
                _ => RuleResult::NotExercised,
            };
            assert_eq!(results[rule.id.as_str()], expected, "{}", rule.id);
        }
    }

    #[test]
    fn comparison_detects_changes_on_fields_no_rule_owns() {
        // Mutate OUTPUT to values the RFC model doesn't produce.
        macro_rules! fails {
            ($($field:ident $([$index:literal])?).+ => $value:expr) => {{
                let mut output = target_record();
                output.$($field $([$index])?).+ = $value;
                let differences = compare(&[full_record()], &[output]);
                assert_eq!(differences.len(), 1, "{}", stringify!($($field).+));
                assert!(differences[0].contains("(no rule)"), "{}", differences[0]);
            }};
        }
        fails!(host_name => "wrong".into());
        fails!(env => "wrong".into());
        fails!(agent_version => "wrong".into());
        fails!(tracer_payloads[0].container_id => "wrong".into());
        fails!(tracer_payloads[0].language_name => "wrong".into());
        fails!(tracer_payloads[0].language_version => "wrong".into());
        fails!(tracer_payloads[0].tracer_version => "wrong".into());
        fails!(tracer_payloads[0].runtime_id => "wrong".into());
        fails!(tracer_payloads[0].app_version => "wrong".into());
        fails!(tracer_payloads[0].chunks[0].priority => 0);
        fails!(tracer_payloads[0].chunks[0].origin => "wrong".into());
        fails!(tracer_payloads[0].chunks[0].dropped_trace => false);
        fails!(tracer_payloads[0].chunks[0].spans[0].service => "wrong".into());

        // A wrong colliding `meta` value isn't "kept", so it's not the collision rule's.
        let mut output = target_record();
        output.tracer_payloads[0].chunks[0].spans[0]
            .meta
            .insert("http.status_code".into(), "500".into());
        assert_eq!(compare(&[full_record()], &[output]).len(), 1);
    }

    #[test]
    fn rules_own_their_fields_whatever_the_value() {
        // ponytail: the cost of not modelling today's behavior. A wrong value on a field
        // whose rule isn't implemented yet is reported, not failed, until the rule is.
        macro_rules! owned {
            ($rule:literal: $($field:ident $([$index:literal])?).+ => $value:expr) => {{
                let rule = RULES.iter().find(|rule| rule.id == $rule).expect($rule);
                let mut output = target_record();
                output.$($field $([$index])?).+ = $value;
                assert_eq!(
                    compare(&[full_record()], &[output]).is_empty(),
                    rule.status == Status::NotImplemented,
                    "{}",
                    stringify!($($field).+)
                );
            }};
        }
        owned!("DD-TAGS-01": tags => BTreeMap::from([("unexpected".into(), "tag".into())]));
        owned!("DD-TPS-01": target_tps => 7.0);
        owned!("DD-TPS-01": error_tps => 7.0);
        owned!("DD-RARE-SAMPLER-01": rare_sampler_enabled => false);
        owned!("DD-ENV-01": tracer_payloads[0].env => "wrong".into());
        owned!("DD-HOSTNAME-01": tracer_payloads[0].hostname => "wrong".into());
        owned!("DD-TAGS-01": tracer_payloads[0].tags => BTreeMap::new());
        owned!("DD-TAGS-01": tracer_payloads[0].chunks[0].tags =>
            BTreeMap::from([("_dd.p.dm".into(), "-4".into())]));
    }

    fn single_chunk_payload(spans: Vec<Span>) -> Vec<AgentPayload> {
        vec![AgentPayload {
            tracer_payloads: vec![tracer("python", vec![spans])],
            ..Default::default()
        }]
    }

    #[test]
    fn comparison_ignores_grouping_but_preserves_spans_and_multiplicity() {
        let input = covered();
        let output = input.clone();
        let mut regrouped = AgentPayload::default();
        for tracer in &output[0].tracer_payloads {
            for chunk in &tracer.chunks {
                regrouped.tracer_payloads.push(TracerPayload {
                    chunks: vec![chunk.clone()],
                    ..tracer.clone()
                });
            }
        }
        regrouped.tracer_payloads.reverse();
        for tracer in &mut regrouped.tracer_payloads {
            for chunk in &mut tracer.chunks {
                chunk.spans.reverse();
            }
        }
        // Split Agent envelopes as well as tracer payloads/chunks, reversing order.
        let regrouped: Vec<_> = regrouped
            .tracer_payloads
            .into_iter()
            .map(|tracer| AgentPayload {
                tracer_payloads: vec![tracer],
                ..Default::default()
            })
            .collect();
        assert_eq!(compare(&input, &regrouped), Vec::<String>::new());

        let mut duplicated = output.clone();
        duplicated.push(output[0].clone());
        assert_ne!(compare(&input, &duplicated), Vec::<String>::new());
        assert_ne!(compare(&input, &[]), Vec::<String>::new());

        let mut changed = output;
        changed[0].tracer_payloads[0].chunks[0].spans[0]
            .span_links
            .clear();
        assert_eq!(compare(&input, &changed).len(), 1);
    }

    #[test]
    fn comparison_keeps_context_for_repeated_span_identities() {
        let mut second = full_record();
        second.agent_version = "another-agent".into();
        let input = [full_record(), second];
        let first = target_record();
        let mut second = target_record();
        second.agent_version = "another-agent".into();
        let output = [second, first.clone()];
        assert_eq!(compare(&input, &output), Vec::<String>::new());
        // Same identity and multiplicity, but the two contexts must not collapse.
        assert_eq!(compare(&input, &[first.clone(), first.clone()]).len(), 1);
        // Only one of the two contexts arrives.
        assert_eq!(compare(&input, &[first]).len(), 1);
    }

    #[test]
    fn truncation_keeps_utf8_boundaries() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("éé", 3), "é\n... (2 more bytes)");
    }

    #[test]
    fn captures_can_be_validated_repeatedly() {
        let directory = tempfile::tempdir().unwrap();
        let input = covered();
        let output = input.clone();
        assert!(validate_captures(directory.path(), &input, &output).is_ok());
        assert!(validate_captures(directory.path(), &input, &output).is_ok());

        let mut changed = output.clone();
        changed[0].tracer_payloads[0].chunks[0].spans[0].name = "changed".into();
        let error = validate_captures(directory.path(), &input, &changed).unwrap_err();
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert!(error.contains("1 span records differ"), "{error}");
        assert!(error.contains("FAIL: span.name (no rule)"), "{error}");
        assert!(error.contains("name: \"changed\""), "{error}");
        let differences = fs::read_to_string(directory.path().join("differences.txt")).unwrap();
        assert!(!differences.contains('\u{1b}'), "{differences:?}");

        let mut indexed = input;
        indexed[0]
            .idx_tracer_payloads
            .push(datadog_proto::trace::idx::TracerPayload::default());
        let error = validate_captures(directory.path(), &indexed, &output).unwrap_err();
        assert!(error.contains("indexed tracer payloads"), "{error}");
    }

    #[test]
    fn comparison_allows_chunk_sibling_tid_inheritance() {
        let mut root = span("frontend", 1, 10, 0);
        root.meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let child = span("frontend", 1, 11, 10);
        let input = single_chunk_payload(vec![root.clone(), child.clone()]);

        let mut normalized_child = child;
        normalized_child
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let valid_output = single_chunk_payload(vec![root.clone(), normalized_child.clone()]);
        assert_eq!(compare(&input, &valid_output), Vec::<String>::new());

        // Legacy output leaves the untagged child without _dd.p.tid, which fails only once
        // DD-TID-02 is implemented.
        assert_eq!(
            compare(&input, &input).is_empty(),
            !implemented("DD-TID-02")
        );

        // Dropping _dd.p.tid from the explicitly tagged root span must still fail.
        let dropped_root_tid =
            single_chunk_payload(vec![span("frontend", 1, 10, 0), normalized_child]);
        assert_eq!(compare(&input, &dropped_root_tid).len(), 1);

        // Wrong _dd.p.tid on the inherited child span must fail: only a missing one is
        // DD-TID-02's.
        let mut wrong_child = span("frontend", 1, 11, 10);
        wrong_child
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "1111111111111111".into());
        assert_eq!(
            compare(&input, &single_chunk_payload(vec![root, wrong_child])).len(),
            1
        );
    }

    #[test]
    fn comparison_does_not_infer_tid_across_chunks() {
        let mut chunk1_span = span("frontend", 1, 10, 0);
        chunk1_span
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let chunk2_span = span("frontend", 1, 11, 10);
        let input = vec![AgentPayload {
            tracer_payloads: vec![tracer(
                "python",
                vec![vec![chunk1_span.clone()], vec![chunk2_span.clone()]],
            )],
            ..Default::default()
        }];

        assert_eq!(compare(&input, &input), Vec::<String>::new());

        let mut leaked_tid = chunk2_span;
        leaked_tid
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let wrong_output = vec![AgentPayload {
            tracer_payloads: vec![tracer("python", vec![vec![chunk1_span], vec![leaked_tid]])],
            ..Default::default()
        }];
        assert_eq!(compare(&input, &wrong_output).len(), 1);
    }

    #[test]
    fn comparison_handles_64bit_absent_empty_and_explicit_zero_tid() {
        let absent = span("frontend", 1, 10, 0);
        let mut empty = span("frontend", 2, 20, 0);
        empty.meta.insert(TRACE_ID_HIGH_TAG.into(), String::new());
        let mut explicit_zero = span("frontend", 3, 30, 0);
        explicit_zero
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "0000000000000000".into());
        let input =
            single_chunk_payload(vec![absent.clone(), empty.clone(), explicit_zero.clone()]);

        let valid_output = single_chunk_payload(vec![
            absent,
            span("frontend", 2, 20, 0),
            span("frontend", 3, 30, 0),
        ]);
        assert_eq!(compare(&input, &valid_output), Vec::<String>::new());

        // Retaining empty or explicit-zero _dd.p.tid on egress must fail.
        assert_eq!(compare(&input, &input).len(), 2);
    }

    #[test]
    fn comparison_rejects_incorrect_or_noncanonical_high_bits() {
        let mut root = span("frontend", 1, 10, 0);
        root.meta
            .insert(TRACE_ID_HIGH_TAG.into(), "00000000000000ab".into());
        let input = single_chunk_payload(vec![root]);

        for bad_tid in ["00000000000000ac", "00000000000000AB", "ab"] {
            let mut bad = span("frontend", 1, 10, 0);
            bad.meta.insert(TRACE_ID_HIGH_TAG.into(), bad_tid.into());
            assert!(
                !compare(&input, &single_chunk_payload(vec![bad])).is_empty(),
                "expected failure for {bad_tid}"
            );
        }

        // Low 64 bits = 0 with non-zero high bits is a valid 128-bit trace ID.
        let mut zero_low = span("frontend", 0, 10, 0);
        zero_low
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let zero_low_input = single_chunk_payload(vec![zero_low]);
        assert_eq!(
            compare(&zero_low_input, &zero_low_input),
            Vec::<String>::new()
        );
    }

    #[test]
    fn comparison_drops_untagged_siblings_when_chunk_is_ambiguous() {
        let mut high_span = span("frontend", 1, 10, 0);
        high_span
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let mut zero_span = span("frontend", 1, 11, 10);
        zero_span
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), String::new());
        let untagged = span("frontend", 1, 12, 10);
        let input = single_chunk_payload(vec![high_span.clone(), zero_span, untagged.clone()]);

        let valid_output =
            single_chunk_payload(vec![high_span.clone(), span("frontend", 1, 11, 10)]);
        assert_eq!(compare(&input, &valid_output), Vec::<String>::new());

        // Retaining the ambiguous untagged sibling must fail.
        let with_untagged =
            single_chunk_payload(vec![high_span, span("frontend", 1, 11, 10), untagged]);
        assert_eq!(compare(&input, &with_untagged).len(), 1);
    }

    #[test]
    fn comparison_still_catches_unrelated_metadata_and_multiplicity_changes() {
        let mut root = span("frontend", 1, 10, 0);
        root.meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let mut child = span("frontend", 1, 11, 10);
        child.meta.insert("http.method".into(), "GET".into());
        let input = single_chunk_payload(vec![root.clone(), child]);

        let mut changed_meta = span("frontend", 1, 11, 10);
        changed_meta
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        changed_meta
            .meta
            .insert("http.method".into(), "POST".into());
        let output_changed_meta = single_chunk_payload(vec![root.clone(), changed_meta]);
        assert_eq!(compare(&input, &output_changed_meta).len(), 1);

        let mut valid_child = span("frontend", 1, 11, 10);
        valid_child
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        valid_child.meta.insert("http.method".into(), "GET".into());

        // Missing span fails.
        assert_eq!(
            compare(&input, &single_chunk_payload(vec![root.clone()])).len(),
            1
        );
        // Duplicate span fails.
        let duplicated = single_chunk_payload(vec![root, valid_child.clone(), valid_child]);
        assert_eq!(compare(&input, &duplicated).len(), 1);
    }

    #[test]
    fn comparison_matches_fixed_occurrence_before_legacy_flexible() {
        let untagged = span("frontend", 1, 10, 0);
        let mut tagged = span("frontend", 1, 10, 0);
        tagged
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let input = single_chunk_payload(vec![untagged, tagged.clone()]);

        // Legacy output keeps one untagged and one tagged occurrence: the tagged one still
        // matches exactly, and only the untagged one is DD-TID-02's.
        assert_eq!(
            compare(&input, &input).len(),
            usize::from(implemented("DD-TID-02"))
        );

        // Normalized output emits both with _dd.p.tid.
        let normalized_output = single_chunk_payload(vec![tagged.clone(), tagged]);
        assert_eq!(compare(&input, &normalized_output), Vec::<String>::new());
    }

    #[test]
    fn untagged_child_still_gets_the_rfc_model() {
        let mut input = full_record();
        let spans = &mut input.tracer_payloads[0].chunks[0].spans;
        spans[0]
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        spans.push(span("service", 1, 3, 2));
        let mut output = target_record();
        let output_spans = &mut output.tracer_payloads[0].chunks[0].spans;
        output_spans[0]
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        let mut child = span("service", 1, 3, 2);
        child
            .meta
            .insert(TRACE_ID_HIGH_TAG.into(), "6b06287200000000".into());
        child.meta.insert("_dd.p.dm".into(), "-4".into());
        output_spans.push(child);
        assert_eq!(compare(&[input.clone()], &[output]), Vec::<String>::new());

        // A wrong envelope must fail for the untagged child too.
        let mut wrong = input.clone();
        wrong.host_name = "wrong".into();
        let mut differences = compare(&[input], &[wrong]);
        differences.retain(|difference| difference.contains("span_id=0000000000000003"));
        assert_eq!(differences.len(), 1, "{differences:#?}");
        assert!(
            differences[0].contains("FAIL: payload.host_name (no rule)"),
            "{}",
            differences[0]
        );
    }

    fn dm_record(chunk_dm: Option<&str>, span_dm: Option<&str>) -> AgentPayload {
        let mut s = span("service", 1, 2, 0);
        if let Some(value) = span_dm {
            s.meta.insert("_dd.p.dm".into(), value.into());
        }
        let mut chunk = TraceChunk {
            priority: 1,
            spans: vec![s],
            ..Default::default()
        };
        if let Some(value) = chunk_dm {
            chunk.tags.insert("_dd.p.dm".into(), value.into());
        }
        AgentPayload {
            tracer_payloads: vec![TracerPayload {
                language_name: "python".into(),
                chunks: vec![chunk],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn dm_values(record: &AgentPayload) -> (Option<&str>, Option<&str>) {
        let chunk = &record.tracer_payloads[0].chunks[0];
        (
            chunk.tags.get("_dd.p.dm").map(String::as_str),
            chunk.spans[0].meta.get("_dd.p.dm").map(String::as_str),
        )
    }

    #[test]
    fn sampling_mechanism_target_covers_edge_cases() {
        // Chunk tag propagates to an untagged span.
        assert_eq!(
            dm_values(&rfc_target(dm_record(Some("-4"), None))),
            (Some("-4"), Some("-4"))
        );

        // Unsigned form canonicalizes to `-<n>`.
        assert_eq!(
            dm_values(&rfc_target(dm_record(Some("4"), None))),
            (Some("-4"), Some("-4"))
        );

        // Chunk tag wins over differing span meta.
        assert_eq!(
            dm_values(&rfc_target(dm_record(Some("-3"), Some("-4")))),
            (Some("-3"), Some("-3"))
        );

        // Span-only mechanism propagates to chunk tags.
        assert_eq!(
            dm_values(&rfc_target(dm_record(None, Some("-4")))),
            (Some("-4"), Some("-4"))
        );

        // Unparseable values are dropped.
        for bad in ["+4", "bad"] {
            assert_eq!(
                dm_values(&rfc_target(dm_record(Some(bad), Some(bad)))),
                (None, None)
            );
        }

        // Sink-owned `_dd.p.dm` in `metrics` and `meta_struct` is stripped.
        let mut with_other_maps = dm_record(Some("-3"), Some("-4"));
        let span = &mut with_other_maps.tracer_payloads[0].chunks[0].spans[0];
        span.metrics.insert("_dd.p.dm".into(), 4.0);
        span.meta_struct.insert("_dd.p.dm".into(), vec![1, 2, 3]);
        let target = rfc_target(with_other_maps);
        assert_eq!(dm_values(&target), (Some("-3"), Some("-3")));
        let target_span = &target.tracer_payloads[0].chunks[0].spans[0];
        assert!(!target_span.metrics.contains_key("_dd.p.dm"));
        assert!(!target_span.meta_struct.contains_key("_dd.p.dm"));

        // Unparseable `_dd.p.dm` colliding with `metrics` also stays dropped.
        let mut bad_collision = dm_record(None, Some("bad"));
        bad_collision.tracer_payloads[0].chunks[0].spans[0]
            .metrics
            .insert("_dd.p.dm".into(), 4.0);
        assert_eq!(dm_values(&rfc_target(bad_collision)), (None, None));
    }
}
