use std::{collections::HashMap, time::Duration};

use tokio::time::Instant;
use vector_lib::event::{
    EventFinalizers, MetricTags,
    typed_trace::{AttrValue, Resource, Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};

use super::{ServiceGraphConfig, dimension_label, metrics::Metrics};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Key {
    trace: TraceId,
    parent: SpanId,
    messaging: bool,
}

/// Keep only the fields used to build metrics, never a whole trace.
#[derive(Clone)]
struct Endpoint {
    id: SpanId,
    service: String,
    kind: SpanKind,
    duration: f64,
    failed: bool,
    dimensions: Vec<(String, String)>,
    virtual_peer: Option<String>,
    finalizers: EventFinalizers,
}

impl Endpoint {
    const fn outbound(&self) -> bool {
        matches!(self.kind, SpanKind::Client | SpanKind::Producer)
    }

    fn tags(&self, peer: &str, connection: &str) -> MetricTags {
        let (client, server) = if self.outbound() {
            (self.service.as_str(), peer)
        } else {
            (peer, self.service.as_str())
        };
        MetricTags::from([
            ("client".into(), client.to_owned()),
            ("server".into(), server.to_owned()),
            ("connection_type".into(), connection.to_owned()),
        ])
    }
}

struct Pending {
    received: Instant,
    first: Endpoint,
    // Multiple consumers may reference one producer before it arrives.
    consumers: Vec<Endpoint>,
    matched: bool,
}

pub(super) struct Graph {
    pub(super) config: ServiceGraphConfig,
    pub(super) metrics: Metrics,
    pending: HashMap<Key, Pending>,
    size: usize,
    ttl: Duration,
    // Earliest possible expiration. Avoid scanning a full store on every miss.
    oldest: Option<Instant>,
}

impl Graph {
    pub(super) fn new(config: ServiceGraphConfig) -> Self {
        Self {
            ttl: Duration::from_millis(config.store.ttl_ms),
            config,
            metrics: Metrics::default(),
            pending: HashMap::new(),
            size: 0,
            oldest: None,
        }
    }

    pub(super) fn record(&mut self, trace: &TraceEvent, now: Instant) {
        let resource = trace.resource();
        let Some(service) = resource.service.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        for span in trace.spans() {
            let outbound = match span.kind {
                SpanKind::Client | SpanKind::Producer => true,
                SpanKind::Server | SpanKind::Consumer => false,
                _ => continue,
            };
            let side = if outbound { "client" } else { "server" };
            let dimensions = self
                .config
                .dimensions
                .iter()
                .filter_map(|key| {
                    let value = attribute(resource, span, key)?;
                    Some((format!("{side}_{}", dimension_label(key)), value))
                })
                .collect();
            let virtual_peer = if self.config.virtual_node_peer_attributes.is_empty() {
                None
            } else {
                match span.kind {
                    SpanKind::Client => Some(
                        self.config
                            .virtual_node_peer_attributes
                            .iter()
                            .find_map(|key| scalar(span.attributes.get(key)?))
                            .unwrap_or_else(|| "unknown".into()),
                    ),
                    SpanKind::Server if span.parent_span_id.is_none() => Some("user".into()),
                    _ => None,
                }
            };
            let endpoint = Endpoint {
                id: span.span_id,
                service: service.to_owned(),
                kind: span.kind,
                duration: span.duration.as_secs_f64(),
                failed: matches!(span.status, SpanStatus::Error(_)),
                dimensions,
                virtual_peer,
                finalizers: trace.metadata().finalizers().clone(),
            };
            if outbound
                && let Some(db) = self
                    .config
                    .database_name_attributes
                    .iter()
                    .find_map(|key| attribute(resource, span, key))
            {
                let duration = endpoint.duration;
                self.complete(endpoint, &db, duration, "database", "");
                continue;
            }
            if span.kind == SpanKind::Consumer && !span.links.is_empty() {
                for link in &span.links {
                    let key = Key {
                        trace: link.trace_id,
                        parent: link.span_id,
                        messaging: true,
                    };
                    self.insert(key, endpoint.clone(), now);
                }
            } else {
                let key = Key {
                    trace: trace.trace_id(),
                    parent: if outbound {
                        span.span_id
                    } else {
                        span.parent_span_id.unwrap_or(span.span_id)
                    },
                    messaging: matches!(span.kind, SpanKind::Consumer | SpanKind::Producer),
                };
                self.insert(key, endpoint, now);
            }
        }
    }

    fn insert(&mut self, key: Key, endpoint: Endpoint, now: Instant) {
        // A full store must release expired entries before rejecting new keys.
        if self.size >= self.config.store.max_items
            && self
                .oldest
                .is_some_and(|start| now.duration_since(start) >= self.ttl)
        {
            self.expire(now);
        }
        // Enforce TTL even when the expiration timer has not fired yet.
        if let Some(mut entry) = self.pending.remove(&key) {
            self.size -= 1 + entry.consumers.len();
            if now.duration_since(entry.received) >= self.ttl {
                self.expired(entry);
            } else if entry.first.outbound() != endpoint.outbound() {
                let (client, server) = if endpoint.outbound() {
                    (endpoint, entry.first)
                } else {
                    (entry.first, endpoint)
                };
                if key.messaging {
                    self.pair(client.clone(), server);
                    for consumer in entry.consumers {
                        self.pair(client.clone(), consumer);
                    }
                    // Retain the producer for fan-out until the original deadline.
                    self.pending.insert(
                        key,
                        Pending {
                            first: client,
                            matched: true,
                            consumers: Vec::new(),
                            received: entry.received,
                        },
                    );
                    self.size += 1;
                } else {
                    self.pair(client, server);
                }
                return;
            } else {
                // A duplicate half must not match itself or reset the timeout.
                self.size += 1 + entry.consumers.len();
                if endpoint.kind == SpanKind::Consumer
                    && endpoint.id != entry.first.id
                    && !entry.consumers.iter().any(|s| s.id == endpoint.id)
                {
                    if self.size < self.config.store.max_items {
                        entry.consumers.push(endpoint);
                        self.size += 1;
                    } else {
                        self.unmatched(endpoint, true);
                    }
                }
                self.pending.insert(key, entry);
                return;
            }
        }
        if self.size >= self.config.store.max_items {
            self.unmatched(endpoint, true);
            return;
        }
        self.oldest.get_or_insert(now);
        self.pending.insert(
            key,
            Pending {
                first: endpoint,
                consumers: Vec::new(),
                received: now,
                matched: false,
            },
        );
        self.size += 1;
    }

    fn pair(&mut self, mut client: Endpoint, server: Endpoint) {
        let connection = if client.kind == SpanKind::Producer {
            "messaging_system"
        } else {
            ""
        };
        client.failed |= server.failed;
        client.dimensions.extend(server.dimensions);
        client.finalizers.merge(server.finalizers);
        self.complete(client, &server.service, server.duration, connection, "");
    }

    fn complete(
        &mut self,
        endpoint: Endpoint,
        peer: &str,
        peer_duration: f64,
        connection: &str,
        virtual_side: &str,
    ) {
        let mut tags = endpoint.tags(peer, connection);
        tags.insert("failed".into(), endpoint.failed.to_string());
        if self.config.virtual_node_extra_label {
            tags.insert("virtual_node".into(), virtual_side.to_owned());
        }
        let (client, server) = if endpoint.outbound() {
            (endpoint.duration, peer_duration)
        } else {
            (peer_duration, endpoint.duration)
        };
        tags.extend(endpoint.dimensions);
        self.metrics
            .observe(&self.config, tags, client, server, endpoint.finalizers);
    }

    fn unmatched(&mut self, endpoint: Endpoint, dropped: bool) {
        let connection = if matches!(endpoint.kind, SpanKind::Consumer | SpanKind::Producer) {
            "messaging_system"
        } else {
            ""
        };
        let tags = endpoint.tags("", connection);
        self.metrics
            .unmatched(&self.config, tags, dropped, endpoint.finalizers);
    }

    fn expired(&mut self, entry: Pending) {
        if entry.matched {
            return;
        }
        let mut endpoint = entry.first;
        if let Some(peer) = endpoint.virtual_peer.take() {
            let side = if endpoint.outbound() {
                "server"
            } else {
                "client"
            };
            self.complete(endpoint, &peer, 0.0, "virtual_node", side);
        } else {
            self.unmatched(endpoint, false);
        }
        for consumer in entry.consumers {
            self.unmatched(consumer, false);
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .pending
            .extract_if(|_, entry| now.duration_since(entry.received) >= self.ttl)
            .collect();
        self.oldest = self.pending.values().map(|entry| entry.received).min();
        for (_, entry) in expired {
            self.size -= 1 + entry.consumers.len();
            self.expired(entry);
        }
    }

    pub(super) fn finish(&mut self) {
        for (_, entry) in std::mem::take(&mut self.pending) {
            self.expired(entry);
        }
        self.size = 0;
        self.oldest = None;
        self.metrics.flush();
    }
}

fn attribute(resource: &Resource, span: &Span, key: &str) -> Option<String> {
    if let Some(value) = span.attributes.get(key) {
        return scalar(value);
    }
    match key {
        "service.name" => resource.service.clone(),
        "host.name" => resource.host.clone(),
        "deployment.environment.name" | "deployment.environment" => resource.environment.clone(),
        _ => scalar(resource.attributes.get(key)?),
    }
}

fn scalar(value: &AttrValue) -> Option<String> {
    match value {
        AttrValue::String(value) if !value.is_empty() => Some(value.clone()),
        AttrValue::Bool(value) => Some(value.to_string()),
        AttrValue::Integer(value) => Some(value.to_string()),
        AttrValue::Float(value) if value.is_finite() => Some(value.to_string()),
        _ => None,
    }
}
