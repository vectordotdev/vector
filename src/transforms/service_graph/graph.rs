use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use lru::LruCache;
use tokio::{sync::Semaphore, time::Instant};
use vector_lib::event::{
    EventFinalizer, EventFinalizers,
    typed_trace::{AttrValue, Resource, Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};

use super::{
    ServiceGraphConfig, delivery,
    metrics::{Labels, Metrics},
};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Id(TraceId, SpanId);

/// One slot per pending endpoint. A linked consumer can wait on several producers.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Slot {
    Request(Id),
    Producer(Id),
    Consumer(Id),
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
    state: Waiting,
    // Unlike a per-pair receipt, this covers all outputs of one input.
    delivery: Option<delivery::Receipt>,
}

impl Pending {
    fn follow(&mut self, retry: &EventFinalizers, waiters: &Arc<Semaphore>) {
        if retry.is_empty() {
            return;
        }
        let receipt = self.delivery.get_or_insert_with(|| {
            let endpoint = match &mut self.state {
                Waiting::Request(endpoint) => endpoint,
                Waiting::Producer { endpoint, .. } | Waiting::Consumer { endpoint, .. } => {
                    Arc::make_mut(endpoint)
                }
            };
            delivery::track(&mut endpoint.finalizers)
        });
        delivery::follow(receipt.clone(), retry, waiters);
    }
}

enum Waiting {
    Request(Endpoint),
    // Producers remain available for fan-out until their own deadline.
    Producer {
        endpoint: Arc<Endpoint>,
        matched: bool,
    },
    // Store the endpoint only once, even when waiting on many producers.
    Consumer {
        endpoint: Arc<Endpoint>,
        remaining: HashSet<Id>,
        fallback: Option<Id>,
        overflow: bool,
        matched: bool,
    },
}

/// Only retain references while a single fan-out is being drained.
pub(super) struct Pair(Arc<Endpoint>, Arc<Endpoint>, Option<EventFinalizer>);

struct Completion {
    producer_arrival: Instant,
    via_parent: bool,
    receipt: Option<delivery::Receipt>,
}

// The consumer's first slot includes a fixed-size fallback parent ID. Every
// further link consumes a slot. A parent remains eligible even at capacity.
fn extra_slots(candidates: usize, fallback: Option<Id>) -> usize {
    candidates.saturating_sub(1 + usize::from(fallback.is_some()))
}

pub(super) struct Graph {
    pub(super) config: ServiceGraphConfig,
    pub(super) metrics: Metrics,
    // All slots have the same TTL. Only peek (never promote) on lookup so
    // arrival order is also expiration order, even for duplicate spans.
    pending: LruCache<Slot, Pending>,
    consumers: HashMap<Id, HashSet<Id>>,
    extra_links: usize,
    // Bounded independently so remembering a match never displaces a span.
    completed: LruCache<(Id, Id), Completion>,
    waiters: Arc<Semaphore>,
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
            extra_links: 0,
            completed: LruCache::unbounded(),
            waiters: Arc::new(Semaphore::new(super::metrics::MAX_FINALIZERS)),
            dimension_names,
        }
    }

    pub(super) fn record_span(
        &mut self,
        trace: &TraceEvent,
        span: &Span,
        now: Instant,
    ) -> Vec<Pair> {
        let resource = trace.resource();
        let Some(service) = resource.service.as_deref().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let outbound = match span.kind {
            SpanKind::Client | SpanKind::Producer => true,
            SpanKind::Server | SpanKind::Consumer => false,
            _ => return Vec::new(),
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
                SpanKind::Server if span.parent_span_id.is_none() => Some(Cow::Borrowed("user")),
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
        if span.kind == SpanKind::Client
            && let Some(db) = self
                .config
                .database_name_attributes
                .iter()
                .find_map(|key| attribute(resource, span, key))
        {
            let duration = endpoint.duration;
            self.complete(endpoint, db, duration, "database", "");
            return Vec::new();
        }
        let id = Id(trace.trace_id(), span.span_id);
        let parent = span
            .parent_span_id
            .map(|parent| Id(trace.trace_id(), parent));
        match span.kind {
            SpanKind::Producer => self.producer(id, endpoint, now),
            SpanKind::Consumer => {
                let links = span
                    .links
                    .iter()
                    .map(|link| Id(link.trace_id, link.span_id));
                self.consumer(links, parent, id, endpoint, now)
            }
            _ => {
                self.request(
                    if outbound { id } else { parent.unwrap_or(id) },
                    endpoint,
                    now,
                );
                Vec::new()
            }
        }
    }

    fn full(&self) -> bool {
        self.pending.len() + self.extra_links >= self.config.store.max_items
    }

    fn request(&mut self, id: Id, endpoint: Endpoint, now: Instant) {
        let slot = Slot::Request(id);
        if let Some(pending) = self.pending.peek_mut(&slot) {
            if matches!(&pending.state, Waiting::Request(other) if other.kind == endpoint.kind) {
                pending.follow(&endpoint.finalizers, &self.waiters);
                return;
            }
            let Waiting::Request(other) = self.pending.pop(&slot).expect("present above").state
            else {
                unreachable!("request slot")
            };
            if endpoint.outbound() {
                self.pair(endpoint, other);
            } else {
                self.pair(other, endpoint);
            }
        } else if self.full() {
            self.unmatched(endpoint, true);
        } else {
            self.pending.put(
                slot,
                Pending {
                    received: now,
                    state: Waiting::Request(endpoint),
                    delivery: None,
                },
            );
        }
    }

    fn remember(
        &mut self,
        key: (Id, Id),
        producer_arrival: Instant,
        via_parent: bool,
        pair: &mut Pair,
    ) {
        let acknowledged = !pair.0.finalizers.is_empty() || !pair.1.finalizers.is_empty();
        let receipt = acknowledged.then(|| {
            let (receipt, finalizer) = delivery::receipt();
            pair.2 = Some(finalizer);
            receipt
        });
        self.completed.put(
            key,
            Completion {
                producer_arrival,
                via_parent,
                receipt,
            },
        );
        if self.completed.len() > self.config.store.max_items {
            self.completed.pop_lru();
        }
    }

    fn unindex(consumers: &mut HashMap<Id, HashSet<Id>>, producer: Id, consumer: Id) {
        let waiting = consumers.get_mut(&producer).expect("indexed producer");
        waiting.remove(&consumer);
        if waiting.is_empty() {
            consumers.remove(&producer);
        }
    }

    fn producer(&mut self, id: Id, mut producer: Endpoint, now: Instant) -> Vec<Pair> {
        let slot = Slot::Producer(id);
        if let Some(pending) = self.pending.peek_mut(&slot) {
            pending.follow(&producer.finalizers, &self.waiters);
            return Vec::new();
        }
        let delivery =
            (!producer.finalizers.is_empty()).then(|| delivery::track(&mut producer.finalizers));
        let producer = Arc::new(producer);
        let mut pairs = Vec::new();
        if let Some(consumers) = self.consumers.remove(&id) {
            pairs.reserve(consumers.len());
            for consumer in consumers {
                let slot = Slot::Consumer(consumer);
                let pending = self.pending.peek_mut(&slot).expect("indexed consumer");
                let Waiting::Consumer {
                    endpoint,
                    remaining,
                    fallback,
                    matched,
                    ..
                } = &mut pending.state
                else {
                    unreachable!("consumer slot")
                };
                let mut pair = Pair(Arc::clone(&producer), Arc::clone(endpoint), None);
                let via_parent = *fallback == Some(id);
                *matched = true;
                let previous_extra = extra_slots(remaining.len(), *fallback);
                remaining.remove(&id);
                // The parent is a fallback, never an additional producer.
                // Whichever route matches first releases the other route.
                if let Some(parent) = fallback.take() {
                    if parent == id {
                        for link in remaining.drain() {
                            Self::unindex(&mut self.consumers, link, consumer);
                        }
                    } else {
                        remaining.remove(&parent);
                        Self::unindex(&mut self.consumers, parent, consumer);
                    }
                }
                self.extra_links -= previous_extra - extra_slots(remaining.len(), *fallback);
                if remaining.is_empty() {
                    self.pending.pop(&slot);
                }
                self.remember((id, consumer), now, via_parent, &mut pair);
                pairs.push(pair);
            }
        }
        if self.full() {
            self.unmatched(Arc::unwrap_or_clone(producer), true);
        } else {
            self.pending.put(
                slot,
                Pending {
                    received: now,
                    delivery,
                    state: Waiting::Producer {
                        endpoint: producer,
                        matched: !pairs.is_empty(),
                    },
                },
            );
        }
        pairs
    }

    fn consumer(
        &mut self,
        links: impl Iterator<Item = Id>,
        parent: Option<Id>,
        id: Id,
        endpoint: Endpoint,
        now: Instant,
    ) -> Vec<Pair> {
        let slot = Slot::Consumer(id);
        if let Some(pending) = self.pending.peek_mut(&slot) {
            pending.follow(&endpoint.finalizers, &self.waiters);
            return Vec::new();
        }
        // Replaying a consumer must not switch from its producer parent to
        // a link that became available after that original parent match.
        let parent_won = parent.is_some_and(|p| {
            self.completed.peek(&(p, id)).is_some_and(|done| {
                done.via_parent
                    && self
                        .pending
                        .peek(&Slot::Producer(p))
                        .is_some_and(|entry| entry.received == done.producer_arrival)
            })
        });
        let mut pairs = Vec::new();
        let mut endpoint = endpoint;
        let delivery =
            (!endpoint.finalizers.is_empty()).then(|| delivery::track(&mut endpoint.finalizers));
        let mut seen = HashSet::new();
        let multiple_links = links.size_hint().0 > 1;
        let endpoint = Arc::new(endpoint);
        let mut remaining = HashSet::new();
        let mut matched = false;
        let mut overflow = false;
        let available = self.config.store.max_items - self.pending.len() - self.extra_links;
        let mut fallback = None;
        // Prefer links that can already be matched. If none match, an
        // unrelated link must not prevent a real producer parent matching.
        for (producer, is_parent) in links
            .take_while(|_| !parent_won)
            .map(|id| (id, false))
            .chain(parent.map(|id| (id, true)))
        {
            if is_parent && (matched || remaining.contains(&producer)) {
                continue;
            }
            if let Some(Pending {
                received,
                state:
                    Waiting::Producer {
                        endpoint: source,
                        matched: used,
                    },
                ..
            }) = self.pending.peek_mut(&Slot::Producer(producer))
            {
                // At most one delivery waiter per live producer, even for
                // repeated links inside a single span.
                if multiple_links && !seen.insert(producer) {
                    continue;
                }
                if is_parent {
                    remaining.clear();
                }
                matched = true;
                let received = *received;
                let key = (producer, id);
                let duplicate = self.completed.get(&key).is_some_and(|done| {
                    done.producer_arrival == received
                        && delivery::coalesce(
                            done.receipt.as_ref(),
                            &endpoint.finalizers,
                            &self.waiters,
                        )
                });
                if !duplicate {
                    *used = true;
                    let mut pair = Pair(Arc::clone(source), Arc::clone(&endpoint), None);
                    self.remember(key, received, is_parent, &mut pair);
                    pairs.push(pair);
                }
            } else if remaining.len() < available || (is_parent && available > 0) {
                if is_parent {
                    fallback = Some(producer);
                }
                remaining.insert(producer);
            } else if !remaining.contains(&producer) {
                overflow = true;
            }
        }
        if !remaining.is_empty() {
            self.extra_links += extra_slots(remaining.len(), fallback);
            for &producer in &remaining {
                self.consumers.entry(producer).or_default().insert(id);
            }
            self.pending.put(
                slot,
                Pending {
                    received: now,
                    delivery,
                    state: Waiting::Consumer {
                        endpoint,
                        remaining,
                        fallback,
                        overflow,
                        matched,
                    },
                },
            );
        } else if !matched {
            self.unmatched(Arc::unwrap_or_clone(endpoint), overflow);
        }
        pairs
    }

    pub(super) fn record_pair(&mut self, Pair(client, server, receipt): Pair) {
        let mut client = Arc::unwrap_or_clone(client);
        if let Some(finalizer) = receipt {
            client.finalizers.add(finalizer);
        }
        self.pair(client, Arc::unwrap_or_clone(server));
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

    /// Process one endpoint so the stream can yield capacity flushes even
    /// during a large expiration scan or shutdown (no deadline).
    pub(super) fn expire_one(&mut self, now: Option<Instant>) -> bool {
        if self
            .pending
            .peek_lru()
            .is_none_or(|(_, p)| now.is_some_and(|now| now.duration_since(p.received) < self.ttl))
        {
            return false;
        }
        let (slot, pending) = self.pending.pop_lru().expect("nonempty store");
        let mut endpoint = match pending.state {
            Waiting::Request(endpoint) => endpoint,
            Waiting::Producer { matched: true, .. } => return true,
            Waiting::Producer { endpoint, .. } => Arc::unwrap_or_clone(endpoint),
            Waiting::Consumer {
                endpoint,
                remaining,
                matched,
                fallback,
                overflow,
            } => {
                let Slot::Consumer(consumer) = slot else {
                    unreachable!("consumer slot")
                };
                self.extra_links -= extra_slots(remaining.len(), fallback);
                for producer in remaining {
                    Self::unindex(&mut self.consumers, producer, consumer);
                }
                if !matched {
                    self.unmatched(Arc::unwrap_or_clone(endpoint), overflow);
                }
                return true;
            }
        };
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
        true
    }
}

fn attribute(resource: &Resource, span: &Span, key: &str) -> Option<String> {
    let resource_value = resource
        .attributes
        .get(key)
        .and_then(scalar)
        .or_else(|| match key {
            "service.name" => resource.service.clone(),
            "host.name" => resource.host.clone(),
            "deployment.environment.name" | "deployment.environment" => {
                resource.environment.clone()
            }
            _ => None,
        });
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
