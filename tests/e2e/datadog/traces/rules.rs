//! The expected relay output: RFC target rules plus today's known gaps from them. A PR that
//! fixes a gap only deletes its entry from `RULES`; nothing else in the test changes.

use datadog_proto::trace::{
    AgentPayload, Span,
    idx::{format_sampling_mechanism, parse_sampling_mechanism},
};

const SAMPLING_MECHANISM_TAG: &str = "_dd.p.dm";

pub(super) const DATADOG_MAPPING_RFC: &str = "https://github.com/vectordotdev/vector/blob/master/rfcs/2026-04-29-25329-trace-data-model/datadog-mapping.md";

#[derive(Clone, Copy)]
pub(super) enum RuleKind {
    /// Required by the Datadog mapping RFC.
    Target,
    /// Where today's relay differs from the target, owned by the component that must fix it.
    #[allow(
        dead_code,
        reason = "unused while no gaps are listed; kept for new target rules the relay doesn't meet yet and justified regressions"
    )]
    Gap { owner: &'static str },
}

pub(super) struct Rule {
    pub(super) id: &'static str,
    pub(super) kind: RuleKind,
    /// Section anchor in the Datadog mapping RFC.
    pub(super) rfc: &'static str,
    /// Maps an expected singleton record; the first argument is the record before any rule.
    pub(super) apply: fn(&AgentPayload, &mut AgentPayload),
    /// Hand-written check, independent of `apply`, of the fields this rule writes after
    /// `RULES` up to and including it run on `fixtures::full_record`. It lives in the entry
    /// so deleting a rule deletes its check.
    pub(super) check: fn(&AgentPayload),
}

/// Expected output is the input with every rule applied in order: the RFC target, then
/// today's gaps from it. Apply ONLY to input. A PR that fixes a gap deletes it, and the run
/// fails while a fixed gap remains. Adding a gap or changing a target rule needs
/// justification against the RFC.
pub(super) const RULES: &[Rule] = &[
    // Container diagnostics are out of scope for the RFC, so this is never a gap to fix.
    Rule {
        id: "container-debug-excluded",
        kind: RuleKind::Target,
        rfc: "#out-of-scope",
        apply: |_, record| record.tracer_payloads[0].container_debug = None,
        check: |record| assert_eq!(record.tracer_payloads[0].container_debug, None),
    },
    // `_dd.p.dm` is chunk-scoped and sink-owned: a parseable mechanism from chunk tags
    // (else span meta) is emitted as `"-<n>"` on chunk tags and every span's `meta`;
    // unparseable values are dropped. Singleton rules rely on the Datadog Agent normalizer
    // promoting a span's `_dd.p.dm` onto `chunk.tags`.
    Rule {
        id: "sampling-mechanism-propagated",
        kind: RuleKind::Target,
        rfc: "#sampling-mechanism",
        apply: |_, record| {
            let chunk = &mut record.tracer_payloads[0].chunks[0];
            let span = &mut chunk.spans[0];
            let mechanism = chunk
                .tags
                .get(SAMPLING_MECHANISM_TAG)
                .and_then(|value| parse_sampling_mechanism(value))
                .or_else(|| {
                    span.meta
                        .get(SAMPLING_MECHANISM_TAG)
                        .and_then(|value| parse_sampling_mechanism(value))
                });
            span.metrics.remove(SAMPLING_MECHANISM_TAG);
            span.meta_struct.remove(SAMPLING_MECHANISM_TAG);
            if let Some(mechanism) = mechanism {
                let formatted = format_sampling_mechanism(mechanism);
                chunk
                    .tags
                    .insert(SAMPLING_MECHANISM_TAG.to_owned(), formatted.clone());
                span.meta
                    .insert(SAMPLING_MECHANISM_TAG.to_owned(), formatted);
            } else {
                chunk.tags.remove(SAMPLING_MECHANISM_TAG);
                span.meta.remove(SAMPLING_MECHANISM_TAG);
            }
        },
        check: |record| {
            let chunk = &record.tracer_payloads[0].chunks[0];
            assert_eq!(chunk.tags.get("_dd.p.dm").map(String::as_str), Some("-4"));
            assert_eq!(
                first_span(record).meta.get("_dd.p.dm").map(String::as_str),
                Some("-4")
            );
        },
    },
    // A key in both `meta` and `metrics` keeps only the `metrics` value.
    Rule {
        id: "meta-metrics-collision",
        kind: RuleKind::Target,
        rfc: "#datadog-attribute-partitions-convention-versus-invariant",
        apply: |_, record| {
            let Span { meta, metrics, .. } = &mut record.tracer_payloads[0].chunks[0].spans[0];
            meta.retain(|key, _| !metrics.contains_key(key));
        },
        check: |record| {
            let span = first_span(record);
            assert!(!span.meta.contains_key("http.status_code"));
            assert_eq!(span.metrics.get("http.status_code"), Some(&200.0));
        },
    },
    // The legacy relay passes `_dd.p.dm` through unchanged instead of lifting it to chunk
    // state and emitting it on every span. Runs before the tag-collapsing gap, if
    // any, so restored chunk tags mirror onto tracer tags the same way the legacy relay does.
    Rule {
        id: "sampling-mechanism-not-propagated",
        kind: RuleKind::Gap {
            owner: "source and sink",
        },
        rfc: "#sampling-mechanism",
        apply: |original, record| {
            fn restore_key<V: Clone>(
                target: &mut std::collections::BTreeMap<String, V>,
                original: &std::collections::BTreeMap<String, V>,
                key: &str,
            ) {
                match original.get(key) {
                    Some(value) => {
                        target.insert(key.to_owned(), value.clone());
                    }
                    None => {
                        target.remove(key);
                    }
                }
            }
            let original_chunk = &original.tracer_payloads[0].chunks[0];
            let chunk = &mut record.tracer_payloads[0].chunks[0];
            restore_key(
                &mut chunk.tags,
                &original_chunk.tags,
                SAMPLING_MECHANISM_TAG,
            );
            let original_span = &original_chunk.spans[0];
            let span = &mut chunk.spans[0];
            restore_key(&mut span.meta, &original_span.meta, SAMPLING_MECHANISM_TAG);
            restore_key(
                &mut span.metrics,
                &original_span.metrics,
                SAMPLING_MECHANISM_TAG,
            );
            restore_key(
                &mut span.meta_struct,
                &original_span.meta_struct,
                SAMPLING_MECHANISM_TAG,
            );
        },
        check: |record| {
            let chunk = &record.tracer_payloads[0].chunks[0];
            assert_eq!(chunk.tags.get("_dd.p.dm").map(String::as_str), Some("-4"));
            assert!(!first_span(record).meta.contains_key("_dd.p.dm"));
        },
    },
    // The source discards tracer env, and the sink writes the Agent env instead.
    Rule {
        id: "tracer-env-replaced",
        kind: RuleKind::Gap { owner: "source" },
        rfc: "#ingress-and-egress-mapping",
        apply: |_, record| record.tracer_payloads[0].env.clone_from(&record.env),
        check: |record| assert_eq!(record.tracer_payloads[0].env, "agent-env"),
    },
    // The source drops tracer hostname, and the sink reads `hostname` rather than `host`.
    Rule {
        id: "tracer-hostname-cleared",
        kind: RuleKind::Gap {
            owner: "source and sink",
        },
        rfc: "#ingress-and-egress-mapping",
        apply: |_, record| record.tracer_payloads[0].hostname.clear(),
        check: |record| assert_eq!(record.tracer_payloads[0].hostname, ""),
    },
    // Tags collapse Agent > tracer > chunk onto tracer and chunk; Agent tags are lost.
    Rule {
        id: "tags-collapsed",
        kind: RuleKind::Gap { owner: "source" },
        rfc: "#datadog-event-scoped-state",
        apply: |_, record| {
            let tracer = &mut record.tracer_payloads[0];
            let chunk = &mut tracer.chunks[0];
            chunk.tags.extend(std::mem::take(&mut tracer.tags));
            chunk.tags.extend(std::mem::take(&mut record.tags));
            tracer.tags.clone_from(&chunk.tags);
        },
        check: |record| {
            let collapsed = std::collections::BTreeMap::from([
                ("_dd.p.dm".to_owned(), "-4".to_owned()),
                ("agent".to_owned(), "a".to_owned()),
                ("tracer".to_owned(), "t".to_owned()),
                ("chunk".to_owned(), "c".to_owned()),
                ("shared".to_owned(), "agent-wins".to_owned()),
                ("tracer-chunk".to_owned(), "tracer-wins".to_owned()),
            ]);
            let tracer = &record.tracer_payloads[0];
            assert!(record.tags.is_empty());
            assert_eq!(tracer.tags, collapsed);
            assert_eq!(tracer.chunks[0].tags, collapsed);
        },
    },
    // The source stores TPS as Float, but the sink partitioner reads Integer.
    Rule {
        id: "tps-zeroed",
        kind: RuleKind::Gap { owner: "sink" },
        rfc: "#envelope-reconstruction-and-chunk-re-coalescence",
        apply: |_, record| {
            record.target_tps = 0.0;
            record.error_tps = 0.0;
        },
        check: |record| assert_eq!((record.target_tps, record.error_tps), (0.0, 0.0)),
    },
    Rule {
        id: "rare-sampler-dropped",
        kind: RuleKind::Gap { owner: "sink" },
        rfc: "#envelope-reconstruction-and-chunk-re-coalescence",
        apply: |_, record| record.rare_sampler_enabled = false,
        check: |record| assert!(!record.rare_sampler_enabled),
    },
    // The legacy relay keeps both values of a key in `meta` and `metrics`.
    Rule {
        id: "collision-meta-kept",
        kind: RuleKind::Gap {
            owner: "source and sink",
        },
        rfc: "#datadog-attribute-partitions-convention-versus-invariant",
        apply: |original, record| {
            let original_span = &original.tracer_payloads[0].chunks[0].spans[0];
            let span = &mut record.tracer_payloads[0].chunks[0].spans[0];
            for (key, value) in &original_span.meta {
                if span.metrics.contains_key(key) {
                    span.meta.insert(key.clone(), value.clone());
                }
            }
        },
        check: |record| {
            assert_eq!(
                first_span(record)
                    .meta
                    .get("http.status_code")
                    .map(String::as_str),
                Some("200")
            );
        },
    },
];

fn apply_rules(mut record: AgentPayload, keep: impl Fn(&Rule) -> bool) -> AgentPayload {
    let original = record.clone();
    for rule in RULES.iter().filter(|rule| keep(rule)) {
        (rule.apply)(&original, &mut record);
    }
    record
}

/// Applies `RULES` to a singleton record from `record`, except the rule named `skip`.
pub(super) fn expected_mapping(record: AgentPayload, skip: Option<&str>) -> AgentPayload {
    apply_rules(record, |rule| Some(rule.id) != skip)
}

/// Applies only the target rules, so tests of target behavior don't depend on today's gaps.
#[cfg(test)]
pub(super) fn target_mapping(record: AgentPayload) -> AgentPayload {
    apply_rules(record, |rule| matches!(rule.kind, RuleKind::Target))
}

fn first_span(record: &AgentPayload) -> &Span {
    &record.tracer_payloads[0].chunks[0].spans[0]
}

/// Hand-written records, independent of `RULES`, so the unit tests aren't circular. There is
/// deliberately no copy of today's relay output: it would have to change with every gap.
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

    /// RFC target output, written independently of `RULES`.
    pub fn target_record() -> AgentPayload {
        let mut output = full_record();
        output.tracer_payloads[0].container_debug = None;
        let span = &mut output.tracer_payloads[0].chunks[0].spans[0];
        span.meta.remove("http.status_code");
        span.meta.insert("_dd.p.dm".into(), "-4".into());
        output
    }
}
