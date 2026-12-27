use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use lru::LruCache;
use tokio::time::Instant;
use vector_lib::event::{
    EventFinalizers,
    typed_trace::{AttrValue, Resource, Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};

use super::{
    ServiceGraphConfig,
    metrics::{Labels, Metrics},
};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Id(TraceId, SpanId);

/// One slot per pending endpoint. A linked consumer can wait on several producers.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Slot {
    Request(Id),
    Producer(Id),
    Consumer { producer: Id, consumer: Id },
}

/// Keep only the fields used to build metrics, never a whole trace.
#[derive(Clone)]
struct Endpoint {
    service: String,
    kind: SpanKind,
    duration: Duration,
    failed: bool,
    dimensions: Vec<(Arc<str>, String)>,
    virtual_peer: Option<Cow<'static, str>>,
    finalizers: EventFinalizers,
}

impl Endpoint {
    const fn outbound(&self) -> bool {
        matches!(self.kind, SpanKind::Client | SpanKind::Producer)
    }
}

struct Pending {
    received: Instant,
    endpoint: Endpoint,
    // Matched producers remain available for fan-out until their own deadline.
    matched: bool,
}

pub(super) struct Graph {
    pub(super) config: ServiceGraphConfig,
    pub(super) metrics: Metrics,
    // All slots have the same TTL. Only peek (never promote) on lookup so
    // arrival order is also expiration order, even for duplicate spans.
    pending: LruCache<Slot, Pending>,
    consumers: HashMap<Id, HashSet<Id>>,
    ttl: Duration,
    dimension_names: Vec<(Arc<str>, Arc<str>)>,
}

impl Graph {
    pub(super) fn new(config: ServiceGraphConfig) -> Self {
        let dimension_names = config
            .dimensions
            .iter()
            .map(|key| {
                (
                    format!("client_{key}").into(),
                    format!("server_{key}").into(),
                )
            })
            .collect();
        Self {
            ttl: Duration::from_millis(config.store.ttl_ms),
            config,
            metrics: Metrics::default(),
            // Enforce max_items explicitly so a full store rejects new spans
            // instead of silently evicting existing ones. Allocate on demand.
            pending: LruCache::unbounded(),
            consumers: HashMap::new(),
            dimension_names,
        }
    }

    pub(super) fn record(&mut self, trace: &TraceEvent, now: Instant) {
        self.expire(now);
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
            let dimensions = self
                .config
                .dimensions
                .iter()
                .zip(&self.dimension_names)
                .filter_map(|(key, (client, server))| {
                    let value = attribute(resource, span, key)?;
                    let label = if outbound { client } else { server };
                    Some((Arc::clone(label), value))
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
                            .map_or(Cow::Borrowed("unknown"), Cow::Owned),
                    ),
                    SpanKind::Server if span.parent_span_id.is_none() => {
                        Some(Cow::Borrowed("user"))
                    }
                    _ => None,
                }
            };
            let endpoint = Endpoint {
                service: service.to_owned(),
                kind: span.kind,
                duration: span.duration,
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
                self.complete(endpoint, db, duration, "database", "");
                continue;
            }
            let id = Id(trace.trace_id(), span.span_id);
            let parent = Id(
                trace.trace_id(),
                span.parent_span_id.unwrap_or(span.span_id),
            );
            match span.kind {
                SpanKind::Producer => self.producer(id, endpoint, now),
                SpanKind::Consumer => {
                    // A batch can contain repeated links to the same producer.
                    match span.links.as_slice() {
                        [] => self.consumer(parent, id, endpoint, now),
                        [link] => self.consumer(Id(link.trace_id, link.span_id), id, endpoint, now),
                        links => {
                            let mut seen = HashSet::new();
                            for link in links {
                                let producer = Id(link.trace_id, link.span_id);
                                if seen.insert(producer) {
                                    self.consumer(producer, id, endpoint.clone(), now);
                                }
                            }
                        }
                    }
                }
                _ => self.request(if outbound { id } else { parent }, endpoint, now),
            }
        }
    }

    fn request(&mut self, id: Id, endpoint: Endpoint, now: Instant) {
        let slot = Slot::Request(id);
        if let Some(other) = self.pending.peek(&slot) {
            if other.endpoint.kind == endpoint.kind {
                return;
            }
            let other = self.pending.pop(&slot).expect("present above").endpoint;
            if endpoint.outbound() {
                self.pair(endpoint, other);
            } else {
                self.pair(other, endpoint);
            }
        } else {
            self.store(slot, endpoint, now, false);
        }
    }

    fn producer(&mut self, id: Id, producer: Endpoint, now: Instant) {
        let slot = Slot::Producer(id);
        if self.pending.contains(&slot) {
            return;
        }
        let waiting = self.consumers.remove(&id);
        let matched = waiting.is_some();
        if let Some(consumers) = waiting {
            for consumer in consumers {
                let slot = Slot::Consumer {
                    producer: id,
                    consumer,
                };
                let pending = self.pending.pop(&slot).expect("indexed consumer");
                self.pair(producer.clone(), pending.endpoint);
            }
        }
        self.store(slot, producer, now, matched);
    }

    fn consumer(&mut self, producer: Id, consumer: Id, endpoint: Endpoint, now: Instant) {
        if let Some(pending) = self.pending.peek_mut(&Slot::Producer(producer)) {
            pending.matched = true;
            let client = pending.endpoint.clone();
            self.pair(client, endpoint);
            return;
        }
        let slot = Slot::Consumer { producer, consumer };
        if !self.pending.contains(&slot) && self.store(slot, endpoint, now, false) {
            self.consumers.entry(producer).or_default().insert(consumer);
        }
    }

    fn store(&mut self, slot: Slot, endpoint: Endpoint, received: Instant, matched: bool) -> bool {
        if self.pending.len() >= self.config.store.max_items {
            self.unmatched(endpoint, true);
            return false;
        }
        self.pending.put(
            slot,
            Pending {
                received,
                endpoint,
                matched,
            },
        );
        true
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
        self.complete(client, server.service, server.duration, connection, "");
    }

    fn complete(
        &mut self,
        endpoint: Endpoint,
        peer: String,
        peer_duration: Duration,
        connection: &'static str,
        virtual_side: &'static str,
    ) {
        let (client, server, client_duration, server_duration) = if endpoint.outbound() {
            (endpoint.service, peer, endpoint.duration, peer_duration)
        } else {
            (peer, endpoint.service, peer_duration, endpoint.duration)
        };
        let labels = Labels {
            client,
            server,
            connection,
            failed: Some(endpoint.failed),
            virtual_side: self.config.virtual_node_extra_label.then_some(virtual_side),
            dimensions: endpoint.dimensions,
        };
        self.metrics.observe(
            &self.config,
            labels,
            client_duration,
            server_duration,
            endpoint.finalizers,
        );
    }

    fn unmatched(&mut self, endpoint: Endpoint, dropped: bool) {
        let connection = if matches!(endpoint.kind, SpanKind::Consumer | SpanKind::Producer) {
            "messaging_system"
        } else {
            ""
        };
        let (client, server) = if endpoint.outbound() {
            (endpoint.service, String::new())
        } else {
            (String::new(), endpoint.service)
        };
        let labels = Labels {
            client,
            server,
            connection,
            failed: None,
            virtual_side: None,
            dimensions: Vec::new(),
        };
        self.metrics
            .unmatched(&self.config, labels, dropped, endpoint.finalizers);
    }

    fn expire_oldest(&mut self) {
        let (slot, pending) = self.pending.pop_lru().expect("nonempty store");
        if let Slot::Consumer { producer, consumer } = slot {
            let consumers = self.consumers.get_mut(&producer).expect("indexed producer");
            consumers.remove(&consumer);
            if consumers.is_empty() {
                self.consumers.remove(&producer);
            }
        }
        if pending.matched {
            return;
        }
        let mut endpoint = pending.endpoint;
        if let Some(peer) = endpoint.virtual_peer.take() {
            let side = if endpoint.outbound() {
                "server"
            } else {
                "client"
            };
            self.complete(
                endpoint,
                peer.into_owned(),
                Duration::ZERO,
                "virtual_node",
                side,
            );
        } else {
            self.unmatched(endpoint, false);
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        while self
            .pending
            .peek_lru()
            .is_some_and(|(_, p)| now.duration_since(p.received) >= self.ttl)
        {
            self.expire_oldest();
        }
    }

    pub(super) fn finish(&mut self) {
        while !self.pending.is_empty() {
            self.expire_oldest();
        }
        self.metrics.flush();
    }
}

fn attribute(resource: &Resource, span: &Span, key: &str) -> Option<String> {
    let resource_value = match key {
        "service.name" => resource.service.clone(),
        "host.name" => resource.host.clone(),
        "deployment.environment.name" | "deployment.environment" => resource.environment.clone(),
        _ => resource.attributes.get(key).and_then(scalar),
    };
    resource_value.or_else(|| scalar(span.attributes.get(key)?))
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
