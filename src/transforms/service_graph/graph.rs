use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use lru::LruCache;
use tokio::{sync::Semaphore, time::Instant};
use vector_lib::event::{
    EventFinalizers,
    typed_trace::{AttrValue, Resource, Span, SpanId, SpanKind, SpanStatus, TraceEvent, TraceId},
};
use vector_lib::finalization::BatchId;

use super::{
    ServiceGraphConfig, delivery,
    metrics::{Labels, Metrics},
};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Id(TraceId, SpanId);

/// One slot per pending endpoint. A linked consumer can wait on several producers.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Slot {
    Client(Id),
    Server(Id),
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

/// Keep the most recent server inline. Only siblings need a queue.
struct Servers {
    latest: SpanId,
    earlier: VecDeque<SpanId>,
}

impl Servers {
    const fn new(latest: SpanId) -> Self {
        Self {
            latest,
            earlier: VecDeque::new(),
        }
    }

    fn push(&mut self, span: SpanId) {
        self.earlier.push_back(self.latest);
        self.latest = span;
    }

    fn pop_earlier(&mut self) -> Option<SpanId> {
        let expired = self.earlier.pop_front()?;
        // A long-lived parent can outlast several bursts of siblings.
        // Reclaim their storage geometrically to avoid copying on every expiry.
        if self.earlier.len() <= self.earlier.capacity() / 4 {
            self.earlier.shrink_to_fit();
        }
        Some(expired)
    }
}

struct Pending {
    last_input: u64,
    received: Instant,
    state: Waiting,
    // Unlike a per-pair receipt, this covers all outputs of one input.
    delivery: Option<delivery::Receipt>,
}

impl Pending {
    // A batch containing both endpoints follows those pairs. The producer's
    // lifetime result also includes unrelated consumers and earlier failures.
    // If the producer came first remove its wait, otherwise prevent it.
    fn follow_pairs(
        &mut self,
        input: u64,
        replay: &mut delivery::Replay,
        batches: &mut delivery::ProducerBatches,
        batch: Option<&BatchId>,
    ) {
        self.last_input = input;
        if let Some(receipt) = &self.delivery {
            replay.remove(receipt);
            if let Some(batch) = batch {
                batches.paired(receipt, batch);
            }
        }
    }

    fn follow(&mut self, input: u64, retry: &EventFinalizers, replay: &mut delivery::Replay) {
        if retry.is_empty() || self.last_input == input {
            return;
        }
        self.last_input = input;
        let receipt = self.delivery.get_or_insert_with(|| {
            let endpoint = match &mut self.state {
                Waiting::Request { endpoint, .. } => endpoint,
                Waiting::Producer { endpoint, .. } | Waiting::Consumer { endpoint, .. } => {
                    Arc::make_mut(endpoint)
                }
            };
            delivery::track(&mut endpoint.finalizers)
        });
        replay.wait_for(receipt);
    }
}

enum Waiting {
    Request {
        endpoint: Endpoint,
        parent: Option<Id>,
    },
    // Producers remain available for fan-out until their own deadline.
    Producer {
        endpoint: Arc<Endpoint>,
        matched: bool,
    },
    // Store the endpoint only once, even when waiting on many producers.
    Consumer {
        endpoint: Arc<Endpoint>,
        // The first slot also holds a fallback parent without allocating
        // a set for the common parent-only consumer.
        remaining: HashSet<Id>,
        fallback: Option<Id>,
        overflow: bool,
        matched: bool,
    },
}

/// Only retain references while a single fan-out is being drained.
pub(super) struct Pair {
    client: Arc<Endpoint>,
    server: Arc<Endpoint>,
    key: (Id, Id),
    producer_arrival: Instant,
    via_parent: bool,
}

struct Completion {
    last_input: u64,
    producer_arrival: Instant,
    via_parent: bool,
    receipt: delivery::Receipt,
}

impl Completion {
    fn coalesce(&mut self, received: Instant, input: u64, replay: &mut delivery::Replay) -> bool {
        if self.producer_arrival != received {
            return false;
        }
        if self.last_input == input {
            return true;
        }
        if !replay.coalesce(&self.receipt) {
            // The new attempt will replace this receipt in record_pair.
            return false;
        }
        self.last_input = input;
        true
    }
}

pub(super) struct Graph {
    pub(super) config: ServiceGraphConfig,
    pub(super) metrics: Metrics,
    // All slots have the same TTL. Only peek (never promote) on lookup so
    // arrival order is also expiration order, even for duplicate spans.
    pending: LruCache<Slot, Pending>,
    // Index children by parent only for matching. Each server has its own
    // slot, lifetime and acknowledgement, including those without a parent.
    servers: HashMap<Id, Servers>,
    consumers: HashMap<Id, HashSet<Id>>,
    extra_links: usize,
    // Bounded independently so remembering a match never displaces a span.
    completed: LruCache<(Id, Id), Completion>,
    // A consumer may still be waiting on other links after its completed
    // pairs have been evicted. Record only actual matches, using receipt
    // identity so reused span IDs cannot inherit an earlier match.
    partial_matches: LruCache<(delivery::Receipt, delivery::Receipt), ()>,
    waiters: Arc<Semaphore>,
    batches: delivery::ProducerBatches,
    // All spans from one preserved event share the same finalizers.
    // Register at most one waiter per endpoint or pair for that input.
    input: u64,
    replay: delivery::Replay,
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
        // A single preserved input can replay the entire pending store and
        // the completed-pair cache. Bound concurrent waits while allowing
        // one such replay even when the operator configures a larger store.
        let max_waiters = config
            .store
            .max_items
            .saturating_mul(2)
            .clamp(super::metrics::MAX_FINALIZERS, Semaphore::MAX_PERMITS);
        Self {
            ttl: Duration::from_millis(config.store.ttl_ms),
            config,
            metrics: Metrics::default(),
            // Enforce max_items explicitly so a full store rejects new spans
            // instead of silently evicting existing ones. Allocate on demand.
            pending: LruCache::unbounded(),
            servers: HashMap::new(),
            consumers: HashMap::new(),
            extra_links: 0,
            completed: LruCache::unbounded(),
            partial_matches: LruCache::unbounded(),
            input: 0,
            replay: delivery::Replay::default(),
            waiters: Arc::new(Semaphore::new(max_waiters)),
            batches: delivery::ProducerBatches::new(max_waiters),
            dimension_names,
        }
    }

    #[cfg(test)]
    pub(super) fn available_waiters(&self) -> usize {
        self.waiters.available_permits()
    }

    pub(super) const fn begin_input(&mut self) {
        self.input = self.input.wrapping_add(1);
    }

    pub(super) fn finish_input(&mut self, finalizers: &EventFinalizers) {
        self.replay.follow(finalizers, &self.waiters);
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
        let id = Id(trace.trace_id(), span.span_id);
        let slot = match span.kind {
            SpanKind::Client => Slot::Client(id),
            SpanKind::Server => Slot::Server(id),
            SpanKind::Producer => Slot::Producer(id),
            SpanKind::Consumer => Slot::Consumer(id),
            _ => return Vec::new(),
        };
        // A replay can gain a parent or database attributes. Keep the
        // original request and its delivery before considering a new route.
        if matches!(slot, Slot::Client(_) | Slot::Server(_))
            && let Some(pending) = self.pending.peek_mut(&slot)
        {
            pending.follow(self.input, trace.metadata().finalizers(), &mut self.replay);
            return Vec::new();
        }
        let outbound = matches!(slot, Slot::Client(_) | Slot::Producer(_));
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
        let parent = span
            .parent_span_id
            .map(|parent| Id(trace.trace_id(), parent));
        match slot {
            Slot::Producer(id) => self.producer(id, endpoint, now),
            Slot::Consumer(id) => {
                let links = span
                    .links
                    .iter()
                    .map(|link| Id(link.trace_id, link.span_id));
                self.consumer(links, parent, id, endpoint, now)
            }
            Slot::Client(_) | Slot::Server(_) => {
                self.request(slot, parent, endpoint, now);
                Vec::new()
            }
        }
    }

    fn full(&self) -> bool {
        self.pending.len() + self.extra_links >= self.config.store.max_items
    }

    fn request(&mut self, slot: Slot, parent: Option<Id>, mut endpoint: Endpoint, now: Instant) {
        if let Slot::Client(id) = slot {
            if let Some(servers) = self.servers.remove(&id) {
                // Alloy uses the latest server's latency and labels, but a
                // failure on any server makes the whole request a failure.
                let server = self.take_server(id.0, servers.latest);
                for other in servers.earlier {
                    let sibling = self.take_server(id.0, other);
                    endpoint.failed |= sibling.failed;
                    endpoint.finalizers.merge(sibling.finalizers);
                }
                self.pair(endpoint, server);
                return;
            }
        } else if let Some(parent) = parent
            && let Some(pending) = self.pending.pop(&Slot::Client(parent))
        {
            let Waiting::Request {
                endpoint: client, ..
            } = pending.state
            else {
                unreachable!("client slot")
            };
            self.pair(client, endpoint);
            return;
        }

        if self.full() {
            self.unmatched(endpoint, true);
            return;
        }
        let parent = if let (Slot::Server(id), Some(parent)) = (slot, parent) {
            self.servers
                .entry(parent)
                .and_modify(|servers| servers.push(id.1))
                .or_insert_with(|| Servers::new(id.1));
            Some(parent)
        } else {
            None
        };
        self.pending.put(
            slot,
            Pending {
                last_input: self.input,
                received: now,
                state: Waiting::Request { endpoint, parent },
                delivery: None,
            },
        );
    }

    fn take_server(&mut self, trace: TraceId, span: SpanId) -> Endpoint {
        let pending = self
            .pending
            .pop(&Slot::Server(Id(trace, span)))
            .expect("indexed server");
        let Waiting::Request { endpoint, .. } = pending.state else {
            unreachable!("server slot")
        };
        endpoint
    }

    fn unindex(consumers: &mut HashMap<Id, HashSet<Id>>, producer: Id, consumer: Id) {
        let waiting = consumers.get_mut(&producer).expect("indexed producer");
        remove_link(waiting, &consumer);
        if waiting.is_empty() {
            consumers.remove(&producer);
        }
    }

    fn producer(&mut self, id: Id, mut producer: Endpoint, now: Instant) -> Vec<Pair> {
        let slot = Slot::Producer(id);
        if let Some(pending) = self.pending.peek_mut(&slot) {
            if !producer.finalizers.is_empty() && pending.last_input != self.input {
                pending.last_input = self.input;
                let receipt = pending.delivery.as_ref().expect("producer receipt");
                self.batches
                    .follow(receipt, producer.finalizers.batch_id(), &mut self.replay);
            }
            return Vec::new();
        }
        // A later retry may need the outcome of earlier fan-out, even
        // if the producer arrived before acknowledgements were enabled.
        let delivery = delivery::track(&mut producer.finalizers);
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
                pairs.push(Pair {
                    client: Arc::clone(&producer),
                    server: Arc::clone(endpoint),
                    key: (id, consumer),
                    producer_arrival: now,
                    via_parent: *fallback == Some(id),
                });
                *matched = true;
                let previous_extra = remaining.len().saturating_sub(1);
                remove_link(remaining, &id);
                // The parent is a fallback, never an additional producer.
                // Whichever route matches first releases the other route.
                if let Some(parent) = fallback.take() {
                    if parent == id {
                        for link in remaining.drain() {
                            Self::unindex(&mut self.consumers, link, consumer);
                        }
                    } else {
                        Self::unindex(&mut self.consumers, parent, consumer);
                    }
                }
                self.extra_links -= previous_extra - remaining.len().saturating_sub(1);
                if remaining.is_empty() {
                    self.pending.pop(&slot);
                } else if let Some(consumer) = pending.delivery.clone() {
                    self.remember_match(delivery.clone(), consumer);
                }
            }
        }
        if self.full() {
            self.unmatched(Arc::unwrap_or_clone(producer), true);
        } else {
            self.pending.put(
                slot,
                Pending {
                    last_input: self.input,
                    received: now,
                    delivery: Some(delivery),
                    state: Waiting::Producer {
                        endpoint: producer,
                        matched: !pairs.is_empty(),
                    },
                },
            );
        }
        pairs
    }

    // Replaying a consumer must not switch from its producer parent to
    // a link that became available after that original parent match.
    fn parent_won(&self, parent: Id, consumer: Id) -> bool {
        self.completed
            .peek(&(parent, consumer))
            .is_some_and(|done| {
                done.via_parent
                    && self
                        .pending
                        .peek(&Slot::Producer(parent))
                        .is_some_and(|entry| entry.received == done.producer_arrival)
            })
    }

    fn remember_match(&mut self, producer: delivery::Receipt, consumer: delivery::Receipt) {
        self.partial_matches.put((producer, consumer), ());
        if self.partial_matches.len() > self.config.store.max_items {
            self.partial_matches.pop_lru();
        }
    }

    // Only the original consumer's actual matches are covered by its
    // delivery. A retry can add links. For new or evicted matches keep
    // the producer's own delivery wait.
    fn follow_matched_links(
        &mut self,
        consumer: &delivery::Receipt,
        batch: Option<&BatchId>,
        links: impl Iterator<Item = Id>,
    ) {
        for id in links {
            if let Some(producer) = self.pending.peek_mut(&Slot::Producer(id))
                && let Some(receipt) = &producer.delivery
                && self
                    .partial_matches
                    .get(&(receipt.clone(), consumer.clone()))
                    .is_some()
            {
                producer.follow_pairs(self.input, &mut self.replay, &mut self.batches, batch);
            }
        }
    }

    // A later copy can gain a slot while the input is being drained. Only
    // that new pending endpoint needs to inherit the earlier matches. Fully
    // matched copies already share the original input's finalizers.
    fn inherit_matches(
        &mut self,
        consumer: Id,
        delivery: &delivery::Receipt,
        producers: &HashSet<Id>,
        replay: &mut delivery::Replay,
    ) {
        for &producer in producers {
            if let Some(pending) = self.pending.peek(&Slot::Producer(producer))
                && let Some(receipt) = pending.delivery.clone()
            {
                self.remember_match(receipt, delivery.clone());
            }
            if let Some(done) = self.completed.peek(&(producer, consumer))
                && done.last_input == self.input
            {
                replay.wait_for(&done.receipt);
            }
        }
    }

    fn waiting_producer(pending: &mut Pending) -> Arc<Endpoint> {
        let Waiting::Producer { endpoint, matched } = &mut pending.state else {
            unreachable!("producer slot")
        };
        *matched = true;
        Arc::clone(endpoint)
    }

    fn follow_pending_consumer(
        &mut self,
        slot: Slot,
        links: &mut impl Iterator<Item = Id>,
        finalizers: &EventFinalizers,
    ) -> bool {
        let Some(pending) = self.pending.peek_mut(&slot) else {
            return false;
        };
        pending.follow(self.input, finalizers, &mut self.replay);
        if !finalizers.is_empty()
            && matches!(pending.state, Waiting::Consumer { matched: true, .. })
            && let Some(delivery) = pending.delivery.clone()
        {
            self.follow_matched_links(&delivery, finalizers.batch_id().as_ref(), links);
        }
        true
    }

    fn consumer(
        &mut self,
        mut links: impl Iterator<Item = Id>,
        parent: Option<Id>,
        id: Id,
        mut endpoint: Endpoint,
        now: Instant,
    ) -> Vec<Pair> {
        let slot = Slot::Consumer(id);
        if self.follow_pending_consumer(slot, &mut links, &endpoint.finalizers) {
            return Vec::new();
        }
        let acknowledged = !endpoint.finalizers.is_empty();
        // Capture the source batch before adding private delivery observers.
        let batch = endpoint.finalizers.batch_id();
        let parent_won = parent.is_some_and(|p| self.parent_won(p, id));
        let mut pairs = Vec::new();
        let mut replay = delivery::Replay::default();
        let mut seen = HashSet::new();
        let multiple_links = links.size_hint().0 > 1;
        let delivery = multiple_links.then(|| delivery::track(&mut endpoint.finalizers));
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
            if let Some(pending) = self.pending.peek_mut(&Slot::Producer(producer)) {
                // At most one delivery waiter per live producer, even for
                // repeated links inside a single span.
                if multiple_links && !seen.insert(producer) {
                    continue;
                }
                if is_parent {
                    remaining.clear();
                }
                matched = true;
                if acknowledged {
                    pending.follow_pairs(
                        self.input,
                        &mut self.replay,
                        &mut self.batches,
                        batch.as_ref(),
                    );
                }
                let key = (producer, id);
                let duplicate = self
                    .completed
                    .get_mut(&key)
                    .is_some_and(|done| done.coalesce(pending.received, self.input, &mut replay));
                if !duplicate {
                    pairs.push(Pair {
                        client: Self::waiting_producer(pending),
                        server: Arc::clone(&endpoint),
                        key,
                        producer_arrival: pending.received,
                        via_parent: is_parent,
                    });
                }
            } else if is_parent && available > 0 {
                fallback = Some(producer);
            } else if remaining.len() < available {
                remaining.insert(producer);
            } else if !remaining.contains(&producer) {
                overflow = true;
            }
        }
        if !remaining.is_empty() {
            if let Some(delivery) = &delivery {
                self.inherit_matches(id, delivery, &seen, &mut replay);
            }
            replay.follow(&endpoint.finalizers, &self.waiters);
        } else if acknowledged {
            self.replay.merge(replay);
        }
        if !remaining.is_empty() || fallback.is_some() {
            self.extra_links += remaining.len().saturating_sub(1);
            for &producer in remaining.iter().chain(&fallback) {
                self.consumers.entry(producer).or_default().insert(id);
            }
            self.pending.put(
                slot,
                Pending {
                    last_input: self.input,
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

    pub(super) fn record_pair(&mut self, pair: Pair) {
        let receipt = self
            .pair(
                Arc::unwrap_or_clone(pair.client),
                Arc::unwrap_or_clone(pair.server),
            )
            .expect("messaging pairs have delivery receipts");
        self.completed.put(
            pair.key,
            Completion {
                last_input: self.input,
                producer_arrival: pair.producer_arrival,
                via_parent: pair.via_parent,
                receipt,
            },
        );
        if self.completed.len() > self.config.store.max_items {
            self.completed.pop_lru();
        }
    }

    fn pair(&mut self, mut client: Endpoint, server: Endpoint) -> Option<delivery::Receipt> {
        let connection = if client.kind == SpanKind::Producer {
            "messaging_system"
        } else {
            ""
        };
        client.failed |= server.failed;
        client.dimensions.extend(server.dimensions);
        client.finalizers.merge(server.finalizers);
        self.complete(client, server.service, server.duration, connection, "")
    }

    fn complete(
        &mut self,
        endpoint: Endpoint,
        peer: String,
        peer_duration: Duration,
        connection: &'static str,
        virtual_side: &'static str,
    ) -> Option<delivery::Receipt> {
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
        )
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
            Waiting::Request { endpoint, parent } => {
                if let Some(parent) = parent {
                    // All deadlines use the same TTL and lookups never
                    // promote pending entries. Siblings expire in FIFO order.
                    let servers = self.servers.get_mut(&parent).expect("indexed server");
                    let expired = if let Some(span) = servers.pop_earlier() {
                        span
                    } else {
                        self.servers.remove(&parent).expect("indexed server").latest
                    };
                    debug_assert!(Slot::Server(Id(parent.0, expired)) == slot);
                }
                endpoint
            }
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
                self.extra_links -= remaining.len().saturating_sub(1);
                for producer in remaining.into_iter().chain(fallback) {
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

// Both directions of the messaging index can outlive a burst of links.
// Empty sets leave the store immediately, so only shrink surviving sets.
fn remove_link(links: &mut HashSet<Id>, id: &Id) {
    if links.remove(id) && !links.is_empty() && links.len() <= links.capacity() / 4 {
        links.shrink_to_fit();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surviving_link_does_not_retain_the_original_fan_out() {
        let trace = TraceId::new(1).unwrap();
        let link = |id| Id(trace, SpanId::new(id).unwrap());
        let mut links = (1..=1025).map(link).collect::<HashSet<_>>();
        for id in 1..=1024 {
            remove_link(&mut links, &link(id));
        }
        assert_eq!(links.len(), 1);
        assert!(links.contains(&link(1025)));
        assert!(links.capacity() <= 4);
    }

    #[test]
    fn a_surviving_server_does_not_retain_a_burst_of_expired_siblings() {
        let mut servers = Servers::new(SpanId::new(1).unwrap());
        assert_eq!(servers.earlier.capacity(), 0);
        for id in 2..=1025 {
            servers.push(SpanId::new(id).unwrap());
        }

        for id in 1..=1024 {
            assert_eq!(servers.pop_earlier(), SpanId::new(id).ok());
            assert!(servers.earlier.capacity() <= 4 * servers.earlier.len().max(1));
        }
        assert_eq!(servers.latest, SpanId::new(1025).unwrap());
        assert_eq!(servers.earlier.capacity(), 0);
        assert_eq!(servers.pop_earlier(), None);
    }
}
