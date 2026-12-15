//! The RFC rules from `tests/data/trace-model/rules.toml` and the RFC model that computes
//! the expected relay output.

use std::sync::LazyLock;

use datadog_proto::trace::{
    AgentPayload, Span,
    idx::{format_sampling_mechanism, parse_sampling_mechanism},
};
use serde::Deserialize;

const SAMPLING_MECHANISM_TAG: &str = "_dd.p.dm";

pub(super) const RFC_BASE: &str =
    "https://github.com/vectordotdev/vector/blob/master/rfcs/2026-04-29-25329-trace-data-model/";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Status {
    Implemented,
    NotImplemented,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum BackedBy {
    Identity,
    Reference,
    RfcOnly,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub(super) id: String,
    pub(super) rfc: String,
    #[serde(rename = "rule")]
    pub(super) description: String,
    pub(super) backed_by: BackedBy,
    #[serde(default)]
    pub(super) confirmed: Option<String>,
    pub(super) fields: Vec<String>,
    pub(super) status: Status,
    #[serde(default)]
    pub(super) owner: Option<String>,
}

impl Rule {
    /// `a.b` owns `a.b` and `a.b.*`, but not `a.b[...]`, which is a narrower rule's path.
    pub(super) fn owns(&self, path: &str) -> bool {
        self.fields.iter().any(|field| {
            path.strip_prefix(field.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    rule: Vec<Rule>,
}

pub(super) static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let rules: RulesFile =
        toml::from_str(include_str!("../../../data/trace-model/rules.toml")).expect("rules.toml");
    rules.rule
});

/// The RFC model: the relay output RFC 25329 requires for a singleton record, before
/// `_dd.p.tid` normalization, which needs the whole chunk. Written from the RFC only, never
/// from today's output.
pub(super) fn rfc_target(mut record: AgentPayload) -> AgentPayload {
    let tracer = &mut record.tracer_payloads[0];
    tracer.container_debug = None;
    let chunk = &mut tracer.chunks[0];
    let Span {
        meta,
        metrics,
        meta_struct,
        ..
    } = &mut chunk.spans[0];

    // `_dd.p.dm` is chunk-scoped and sink-owned. Singleton records rely on the Agent
    // normalizer promoting a span's `_dd.p.dm` onto `chunk.tags`.
    let mechanism = [
        chunk.tags.get(SAMPLING_MECHANISM_TAG),
        meta.get(SAMPLING_MECHANISM_TAG),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| parse_sampling_mechanism(value));
    metrics.remove(SAMPLING_MECHANISM_TAG);
    meta_struct.remove(SAMPLING_MECHANISM_TAG);
    meta.remove(SAMPLING_MECHANISM_TAG);
    chunk.tags.remove(SAMPLING_MECHANISM_TAG);

    meta.retain(|key, _| !metrics.contains_key(key));
    if let Some(mechanism) = mechanism {
        let formatted = format_sampling_mechanism(mechanism);
        chunk
            .tags
            .insert(SAMPLING_MECHANISM_TAG.into(), formatted.clone());
        meta.insert(SAMPLING_MECHANISM_TAG.into(), formatted);
    }
    record
}

/// Hand-written records, independent of the RFC model, so the unit tests aren't circular.
#[cfg(test)]
pub(super) mod fixtures {
    use std::collections::BTreeMap;

    use datadog_proto::trace::{AgentPayload, ContainerDebug, Span, TraceChunk, TracerPayload};

    /// Non-default values exercise rules the native workload may not produce.
    pub fn full_record() -> AgentPayload {
        let mut span = Span {
            service: "service".into(),
            trace_id: 1,
            span_id: 2,
            ..Default::default()
        };
        span.meta = BTreeMap::from([
            ("http.status_code".into(), "200".into()),
            ("only.meta".into(), "kept".into()),
        ]);
        span.metrics = BTreeMap::from([("http.status_code".into(), 200.0)]);
        AgentPayload {
            host_name: "agent-host".into(),
            env: "agent-env".into(),
            tags: BTreeMap::from([
                ("agent".into(), "a".into()),
                ("shared".into(), "agent-wins".into()),
            ]),
            agent_version: "7.84.6".into(),
            target_tps: 123.5,
            error_tps: 45.5,
            rare_sampler_enabled: true,
            tracer_payloads: vec![TracerPayload {
                container_id: "container".into(),
                language_name: "python".into(),
                language_version: "3.13".into(),
                tracer_version: "4.16.0".into(),
                runtime_id: "runtime".into(),
                env: "tracer-env".into(),
                hostname: "tracer-host".into(),
                app_version: "1.0".into(),
                tags: BTreeMap::from([
                    ("tracer".into(), "t".into()),
                    ("shared".into(), "tracer-loses".into()),
                    ("tracer-chunk".into(), "tracer-wins".into()),
                ]),
                container_debug: Some(ContainerDebug {
                    error: "diagnostic".into(),
                    ..Default::default()
                }),
                chunks: vec![TraceChunk {
                    priority: 2,
                    origin: "synthetics".into(),
                    dropped_trace: true,
                    tags: BTreeMap::from([
                        ("_dd.p.dm".into(), "-4".into()),
                        ("chunk".into(), "c".into()),
                        ("shared".into(), "chunk-loses".into()),
                        ("tracer-chunk".into(), "chunk-loses".into()),
                    ]),
                    spans: vec![span],
                }],
            }],
            idx_tracer_payloads: vec![],
        }
    }

    /// RFC target output.
    pub fn target_record() -> AgentPayload {
        let mut output = full_record();
        output.tracer_payloads[0].container_debug = None;
        let span = &mut output.tracer_payloads[0].chunks[0].spans[0];
        span.meta.remove("http.status_code");
        span.meta.insert("_dd.p.dm".into(), "-4".into());
        output
    }

    fn span(span_id: u64, tid: Option<&str>) -> Span {
        let mut span = Span {
            service: "frontend".into(),
            trace_id: 1,
            span_id,
            ..Default::default()
        };
        if let Some(tid) = tid {
            span.meta.insert("_dd.p.tid".into(), tid.into());
        }
        span
    }

    fn chunk_of(spans: Vec<Span>) -> AgentPayload {
        AgentPayload {
            tracer_payloads: vec![TracerPayload {
                language_name: "python".into(),
                chunks: vec![TraceChunk {
                    priority: 1,
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    const TID: &str = "6b06287200000000";

    /// A tagged root and an untagged child, so both `_dd.p.tid` rules apply.
    pub fn tid_siblings() -> AgentPayload {
        chunk_of(vec![span(10, Some(TID)), span(11, None)])
    }

    /// RFC target output for `tid_siblings`: the child inherits the tag.
    pub fn tid_target() -> AgentPayload {
        chunk_of(vec![span(10, Some(TID)), span(11, Some(TID))])
    }

    /// Inputs covering every rule, and their RFC target output with only `rule`'s fields
    /// wrong. Independent of each rule's `status`, so changing a status needs no test change.
    pub fn broken(rule: &str) -> ([AgentPayload; 2], [AgentPayload; 2]) {
        let input = [full_record(), tid_siblings()];
        let [mut output, mut tids] = [target_record(), tid_target()];
        let from = &input[0].tracer_payloads[0];
        let tracer = &mut output.tracer_payloads[0];
        let span = &mut tracer.chunks[0].spans[0];
        match rule {
            "DD-CONTAINER-DEBUG-01" => tracer.container_debug.clone_from(&from.container_debug),
            "DD-TID-01" => {
                tids.tracer_payloads[0].chunks[0].spans[0].meta.clear();
            }
            "DD-TID-02" => {
                tids.tracer_payloads[0].chunks[0].spans[1].meta.clear();
            }
            "DD-SAMPLING-MECHANISM-01" => {
                span.meta.remove("_dd.p.dm");
            }
            "DD-COLLISION-01" => {
                span.meta.insert("http.status_code".into(), "200".into());
            }
            "DD-ENV-01" => tracer.env = "agent-env".into(),
            "DD-HOSTNAME-01" => tracer.hostname.clear(),
            "DD-TAGS-01" => output.tags.clear(),
            "DD-TPS-01" => {
                output.target_tps = 0.0;
                output.error_tps = 0.0;
            }
            "DD-RARE-SAMPLER-01" => output.rare_sampler_enabled = false,
            other => panic!("no broken output for {other}"),
        }
        (input, [output, tids])
    }
}
