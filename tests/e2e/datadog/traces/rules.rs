//! The RFC rules from `tests/data/trace-model/rules.toml` and the RFC model that computes
//! the expected relay output.

use std::sync::LazyLock;

use datadog_proto::trace::{AgentPayload, Span};
use serde::Deserialize;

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
    let Span { meta, metrics, .. } = &mut tracer.chunks[0].spans[0];
    meta.retain(|key, _| !metrics.contains_key(key));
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
        output.tracer_payloads[0].chunks[0].spans[0]
            .meta
            .remove("http.status_code");
        output
    }

    /// Today's relay output. The collision is kept.
    pub fn relayed_record() -> AgentPayload {
        let mut output = full_record();
        output.tags.clear();
        output.target_tps = 0.0;
        output.error_tps = 0.0;
        output.rare_sampler_enabled = false;
        let tracer = &mut output.tracer_payloads[0];
        tracer.env = "agent-env".into();
        tracer.hostname.clear();
        tracer.container_debug = None;
        tracer.tags = BTreeMap::from([
            ("agent".into(), "a".into()),
            ("tracer".into(), "t".into()),
            ("chunk".into(), "c".into()),
            ("shared".into(), "agent-wins".into()),
            ("tracer-chunk".into(), "tracer-wins".into()),
        ]);
        tracer.chunks[0].tags = tracer.tags.clone();
        output
    }

    /// `relayed_record` with one not-implemented rule fixed, as a PR fixing it would relay.
    pub fn fixed(rule: &str) -> AgentPayload {
        let (input, mut output) = (full_record(), relayed_record());
        let (from, to) = (&input.tracer_payloads[0], &mut output.tracer_payloads[0]);
        match rule {
            "DD-COLLISION-01" => {
                to.chunks[0].spans[0].meta.remove("http.status_code");
            }
            "DD-ENV-01" => to.env.clone_from(&from.env),
            "DD-HOSTNAME-01" => to.hostname.clone_from(&from.hostname),
            "DD-TAGS-01" => {
                to.tags.clone_from(&from.tags);
                to.chunks[0].tags.clone_from(&from.chunks[0].tags);
                output.tags.clone_from(&input.tags);
            }
            "DD-TPS-01" => {
                output.target_tps = input.target_tps;
                output.error_tps = input.error_tps;
            }
            "DD-RARE-SAMPLER-01" => output.rare_sampler_enabled = input.rare_sampler_enabled,
            other => panic!("no fix for {other}"),
        }
        output
    }
}
