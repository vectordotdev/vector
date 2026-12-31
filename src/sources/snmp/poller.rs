//! Polling of a single SNMP agent.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, io, iter,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use itertools::Itertools as _;
use snafu::Snafu;
use snmp2::{
    Oid, TransportSession,
    snmp::{ERRSTATUS_NOERROR, ERRSTATUS_NOSUCHNAME, ERRSTATUS_TOOBIG},
};
use tokio::{net::lookup_host, time::timeout};
use vector_lib::sensitive_string::SensitiveString;

use super::{
    config::{Conversion, MetricTypeOverride, SnmpVersion},
    convert::{Datum, NumericOid},
    transport::CountingSocket,
};
use crate::event::metric::{Metric, MetricKind, MetricTags, MetricValue};

/// Maximum number of OIDs requested in a single GET.
///
/// Many agents reject or truncate large requests, so scalar fields are fetched in chunks.
const MAX_OIDS_PER_GET: usize = 32;

/// Name of the gauge that shows whether an agent responded.
pub(super) const UP_METRIC: &str = "up";

/// Connection and protocol settings shared by all agents of a source.
#[derive(Clone)]
pub(super) struct SessionSettings {
    pub version: SnmpVersion,
    pub community: SensitiveString,
    pub security: Option<snmp2::v3::Security>,
    pub timeout: Duration,
    pub retries: u32,
    pub max_repetitions: u32,
}

impl fmt::Debug for SessionSettings {
    /// Leaves out the credentials. `snmp2::v3::Security` would print its passwords.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSettings")
            .field("version", &self.version)
            .field("timeout", &self.timeout)
            .field("retries", &self.retries)
            .field("max_repetitions", &self.max_repetitions)
            .finish_non_exhaustive()
    }
}

/// The validated set of values to collect from each agent.
#[derive(Clone, Debug)]
pub(super) struct PollPlan {
    pub namespace: Option<String>,
    pub endpoint_tag: Option<String>,
    pub static_tags: BTreeMap<String, String>,
    pub fields: Vec<PlannedField>,
    pub tables: Vec<PlannedTable>,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedField {
    pub name: String,
    pub oid: NumericOid,
    pub is_tag: bool,
    pub conversion: Option<Conversion>,
    pub scale: Option<f64>,
    pub metric_type: Option<MetricTypeOverride>,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedTable {
    pub name: String,
    pub index_tag: Option<String>,
    pub inherit_tags: Vec<String>,
    pub columns: Vec<PlannedField>,
}

#[derive(Debug, Snafu)]
pub(super) enum PollError {
    #[snafu(display("Request timed out after {timeout:?}."))]
    Timeout { timeout: Duration },

    #[snafu(display("Failed to open session: {source}"))]
    Connect { source: std::io::Error },

    #[snafu(display("SNMP error: {source}"))]
    Protocol { source: snmp2::Error },

    #[snafu(display("Agent returned error status {status} for variable binding {index}."))]
    ErrorStatus { status: u32, index: u32 },

    #[snafu(display("Agent returned OIDs out of order while walking {root}."))]
    WalkNotIncreasing { root: String },
}

impl PollError {
    /// Whether the request got no response at all.
    const fn is_no_response(&self) -> bool {
        matches!(
            self,
            Self::Timeout { .. }
                | Self::Connect { .. }
                // The socket failed, for example because nothing listens on the agent's port.
                | Self::Protocol {
                    source: snmp2::Error::Send | snmp2::Error::Receive
                }
        )
    }

    /// Whether the agent's engine boots or time changed. The session has already been updated to
    /// match, so the request only needs to be sent again.
    const fn is_engine_resync(&self) -> bool {
        matches!(
            self,
            Self::Protocol {
                source: snmp2::Error::AuthUpdated
            }
        )
    }
}

/// A non-fatal problem with a single value.
#[derive(Debug)]
pub(super) struct ValueError {
    pub field: String,
    pub reason: String,
}

/// The result of polling one agent.
#[derive(Debug, Default)]
pub(super) struct PollOutcome {
    pub metrics: Vec<Metric>,
    /// Total size of the datagrams received, including those that were not valid responses.
    pub bytes: usize,
    /// Whether at least one request got a response.
    pub reachable: bool,
    /// Whether the poll was cut short because the agent did not respond at all.
    unresponsive: bool,
    pub request_errors: Vec<PollError>,
    pub value_errors: Vec<ValueError>,
}

impl PollOutcome {
    /// Records a request that failed after all of its retries.
    ///
    /// If nothing has been received from the agent yet, further requests would only wait for the
    /// same timeouts. An agent that did answer earlier may just be slow in one part of its MIB.
    fn record_failure(&mut self, error: PollError) {
        self.unresponsive |= !self.reachable && error.is_no_response();
        self.request_errors.push(error);
    }
}

/// The values of the scalar fields, keyed by OID.
#[derive(Default)]
struct Scalars {
    values: HashMap<NumericOid, Datum>,
    /// OIDs whose request failed, so it is unknown whether the agent has a value for them.
    failed: HashSet<NumericOid>,
}

enum Request<'a> {
    Get(&'a [NumericOid]),
    GetNext(&'a NumericOid),
    GetBulk(&'a NumericOid),
}

struct Response {
    error_status: u32,
    error_index: u32,
    varbinds: Vec<(NumericOid, Datum)>,
}

/// A polled SNMP agent and its session.
pub(super) struct Agent {
    pub endpoint: String,
    host: String,
    port: u16,
    settings: SessionSettings,
    session: Option<TransportSession<CountingSocket>>,
    /// Bytes received during the current poll, over all of its sessions.
    received_bytes: Arc<AtomicUsize>,
    next_request_id: i32,
    /// The address used by the latest session.
    address: Option<SocketAddr>,
    /// Whether to move to another of the host's addresses, at the latest when the next poll starts.
    try_next_address: bool,
    /// Whether the agent has responded during the current poll. From then on the poll stays on the
    /// same address, because the host's addresses may belong to different agents.
    responded: bool,
}

impl Agent {
    pub(super) fn new(
        endpoint: String,
        host: String,
        port: u16,
        settings: SessionSettings,
    ) -> Self {
        Self {
            endpoint,
            host,
            port,
            settings,
            session: None,
            received_bytes: Arc::default(),
            next_request_id: 1,
            address: None,
            try_next_address: false,
            responded: false,
        }
    }

    /// Polls every field and table in the plan, and reports whether the agent is up.
    ///
    /// Failures of individual requests are collected in the outcome instead of aborting the poll,
    /// unless the agent does not respond at all.
    pub(super) async fn poll(&mut self, plan: &PollPlan) -> PollOutcome {
        self.responded = false;
        if self.try_next_address {
            self.session = None;
        }
        let mut outcome = PollOutcome::default();
        let endpoint = self.endpoint.clone();
        let builder = MetricBuilder {
            plan,
            timestamp: Utc::now(),
            endpoint: &endpoint,
        };

        let scalars = self.fetch_scalars(plan, &mut outcome).await;
        let ResolvedScalars {
            tags: scalar_tags,
            values: scalar_values,
            unknown_tags,
        } = resolve_scalars(plan, &scalars, &mut outcome);

        // Every scalar metric carries every scalar tag.
        if unknown_tags.is_empty() {
            let tags = builder.base_tags(scalar_tags.iter_single());
            outcome.metrics.extend(
                scalar_values
                    .into_iter()
                    .map(|(name, value)| builder.metric(name, value, tags.clone())),
            );
        }

        for table in &plan.tables {
            if outcome.unresponsive {
                break;
            }
            if table
                .inherit_tags
                .iter()
                .any(|tag| unknown_tags.contains(tag.as_str()))
            {
                continue;
            }
            self.poll_table(table, &builder, &scalar_tags, &mut outcome)
                .await;
        }

        outcome.metrics.push(builder.up(outcome.reachable));
        outcome.bytes = self.received_bytes.swap(0, Ordering::Relaxed);
        outcome
    }

    /// Fetches all scalar fields with GET requests.
    async fn fetch_scalars(&mut self, plan: &PollPlan, outcome: &mut PollOutcome) -> Scalars {
        let mut scalars = Scalars::default();
        let oids: Vec<NumericOid> = plan.fields.iter().map(|field| field.oid.clone()).collect();
        let mut batches: Vec<&[NumericOid]> = oids.chunks(MAX_OIDS_PER_GET).rev().collect();
        while let Some(batch) = batches.pop() {
            match self.get(batch.to_vec(), outcome).await {
                Ok(values) => scalars.values.extend(values),
                // The response does not fit in one message, so ask for less at a time.
                Err(PollError::ErrorStatus {
                    status: ERRSTATUS_TOOBIG,
                    ..
                }) if batch.len() > 1 => {
                    let (first, second) = batch.split_at(batch.len() / 2);
                    batches.extend([second, first]);
                }
                Err(error) => {
                    outcome.record_failure(error);
                    scalars.failed.extend(batch.iter().cloned());
                }
            }
            if outcome.unresponsive {
                break;
            }
        }
        scalars
    }

    /// Fetches the values of `oids`, leaving out those that do not exist.
    async fn get(
        &mut self,
        mut oids: Vec<NumericOid>,
        outcome: &mut PollOutcome,
    ) -> Result<Vec<(NumericOid, Datum)>, PollError> {
        while !oids.is_empty() {
            let mut response = self.request(Request::Get(&oids)).await?;
            outcome.reachable = true;
            let error_index = response.error_index as usize;
            match response.error_status {
                ERRSTATUS_NOERROR => {
                    response.varbinds.retain(|(oid, _)| oids.contains(oid));
                    return Ok(response.varbinds);
                }
                // SNMPv1 agents fail the whole request when one OID does not exist, and point at it
                // with the error index. Drop that OID and ask again for the others.
                ERRSTATUS_NOSUCHNAME if (1..=oids.len()).contains(&error_index) => {
                    oids.remove(error_index - 1);
                }
                status => {
                    return Err(PollError::ErrorStatus {
                        status,
                        index: response.error_index,
                    });
                }
            }
        }
        Ok(Vec::new())
    }

    /// Walks every column of a table and emits one metric per row and value column.
    ///
    /// The table is skipped if any column fails, so that rows never miss their tag columns.
    async fn poll_table(
        &mut self,
        table: &PlannedTable,
        builder: &MetricBuilder<'_>,
        scalar_tags: &MetricTags,
        outcome: &mut PollOutcome,
    ) {
        let mut rows: BTreeMap<Vec<u64>, Vec<(&PlannedField, Datum)>> = BTreeMap::new();
        for column in &table.columns {
            match self.walk(&column.oid, outcome).await {
                Ok(cells) => {
                    for (index, datum) in cells {
                        rows.entry(index).or_default().push((column, datum));
                    }
                }
                Err(error) => {
                    outcome.record_failure(error);
                    return;
                }
            }
        }

        let inherited = table
            .inherit_tags
            .iter()
            .filter_map(|name| Some((name.as_str(), scalar_tags.get(name)?)));
        let base = builder.base_tags(inherited);

        for (index, cells) in rows {
            let mut tags = base.clone();
            if let Some(index_tag) = &table.index_tag {
                tags.replace(index_tag.clone(), index.iter().join("."));
            }
            let mut values = Vec::new();
            let mut has_unknown_tag = false;
            for (column, datum) in cells {
                match resolve(column, datum) {
                    Ok(Resolved::Tag(value)) => {
                        tags.replace(column.name.clone(), value);
                    }
                    Ok(Resolved::Value(value)) => values.push((column, value)),
                    Ok(Resolved::Absent) => {}
                    Err(reason) => {
                        has_unknown_tag |= column.is_tag;
                        outcome.value_errors.push(ValueError {
                            field: format!("{}.{}", table.name, column.name),
                            reason,
                        });
                    }
                }
            }
            if has_unknown_tag {
                continue;
            }
            outcome
                .metrics
                .extend(values.into_iter().map(|(column, value)| {
                    builder.metric(
                        format!("{}_{}", table.name, column.name),
                        value,
                        tags.clone(),
                    )
                }));
        }
    }

    /// Walks the subtree under `root`, returning the index below `root` and value of every varbind
    /// inside it.
    ///
    /// Every response is recorded in `outcome` as it arrives, so a walk that fails part-way still
    /// shows that the agent answered.
    async fn walk(
        &mut self,
        root: &NumericOid,
        outcome: &mut PollOutcome,
    ) -> Result<Vec<(Vec<u64>, Datum)>, PollError> {
        let mut cells = Vec::new();
        let mut cursor = root.clone();
        let use_bulk = self.settings.version != SnmpVersion::V1;

        loop {
            let request = if use_bulk {
                Request::GetBulk(&cursor)
            } else {
                Request::GetNext(&cursor)
            };
            let response = self.request(request).await?;
            outcome.reachable = true;
            if response.error_status == ERRSTATUS_NOSUCHNAME && !use_bulk {
                // SNMPv1 end of MIB.
                return Ok(cells);
            }
            if response.error_status != ERRSTATUS_NOERROR {
                return Err(PollError::ErrorStatus {
                    status: response.error_status,
                    index: response.error_index,
                });
            }
            if response.varbinds.is_empty() {
                return Ok(cells);
            }

            for (oid, datum) in response.varbinds {
                let index = match oid.index_under(root) {
                    Some(index) if datum != Datum::EndOfMibView => index.to_vec(),
                    _ => return Ok(cells),
                };
                if oid.arcs() <= cursor.arcs() {
                    return Err(PollError::WalkNotIncreasing {
                        root: root.encoded().to_id_string(),
                    });
                }
                cells.push((index, datum));
                cursor = oid;
            }
        }
    }

    /// Sends a request, retrying failures on a fresh session.
    async fn request(&mut self, request: Request<'_>) -> Result<Response, PollError> {
        let mut retries_left = self.settings.retries;
        let mut resynced = false;
        loop {
            let error = match self.attempt(&request).await {
                Ok(response) => {
                    self.responded = true;
                    return Ok(response);
                }
                Err(error) => error,
            };
            // Resynchronizing is a normal part of SNMPv3, so it does not use up a retry. It is
            // allowed once per session, so an agent that keeps asking for it cannot loop forever.
            if error.is_engine_resync() && !resynced {
                resynced = true;
                continue;
            }
            // Drop the session so a late response to this request cannot be mistaken for the
            // response to the next one.
            self.session = None;
            resynced = false;
            // An address may only handle some requests, such as those with small responses, so also
            // change it after a request that failed every time. Not if retries are disabled: the
            // next poll could then not come back if the other address does not work.
            if !self.responded || (retries_left == 0 && self.settings.retries > 0) {
                self.try_next_address = true;
            }
            if retries_left == 0 {
                return Err(error);
            }
            retries_left -= 1;
        }
    }

    async fn attempt(&mut self, request: &Request<'_>) -> Result<Response, PollError> {
        let limit = self.settings.timeout;
        timeout(limit, async {
            let max_repetitions = self.settings.max_repetitions;
            let session = self.session().await?;
            let pdu = match request {
                Request::Get(oids) => {
                    let oids: Vec<&Oid<'_>> = oids.iter().map(NumericOid::encoded).collect();
                    session.get_many(&oids).await
                }
                Request::GetNext(oid) => session.getnext(oid.encoded()).await,
                Request::GetBulk(oid) => {
                    session.getbulk(&[oid.encoded()], 0, max_repetitions).await
                }
            }
            .map_err(|source| PollError::Protocol { source })?;

            let mut varbinds = Vec::new();
            for (oid, value) in pdu.varbinds {
                if let Some(oid) = NumericOid::from_encoded(&oid) {
                    varbinds.push((oid, Datum::from_value(&value)));
                }
            }
            Ok(Response {
                error_status: pdu.error_status,
                error_index: pdu.error_index,
                varbinds,
            })
        })
        .await
        .map_err(|_| PollError::Timeout { timeout: limit })?
    }

    async fn session(&mut self) -> Result<&mut TransportSession<CountingSocket>, PollError> {
        if self.session.is_none() {
            let destination = match self.address {
                Some(address) if self.responded => address,
                current => {
                    let addresses: Vec<_> = lookup_host((self.host.as_str(), self.port))
                        .await
                        .map_err(|source| PollError::Connect { source })?
                        .collect();
                    select_address(&addresses, current, self.try_next_address).ok_or_else(|| {
                        PollError::Connect {
                            source: io::Error::new(
                                io::ErrorKind::NotFound,
                                "host has no addresses",
                            ),
                        }
                    })?
                }
            };
            if !self.responded {
                self.try_next_address = false;
            }
            self.address = Some(destination);
            let community = self.settings.community.inner().as_bytes();
            let request_id = self.next_request_id;
            // Start each new session at a different request ID, so a stale datagram addressed to a
            // previous session can never validate.
            self.next_request_id = self.next_request_id.wrapping_add(1 << 20);
            let socket = CountingSocket::connect(destination, Arc::clone(&self.received_bytes))
                .await
                .map_err(|source| PollError::Connect { source })?;
            let mut session = match self.settings.version {
                SnmpVersion::V1 => {
                    TransportSession::from_transport_v1(socket, community, request_id)
                }
                SnmpVersion::V2c => {
                    TransportSession::from_transport_v2c(socket, community, request_id)
                }
                SnmpVersion::V3 => {
                    let security = self
                        .settings
                        .security
                        .clone()
                        .expect("security is validated at build time for v3");
                    TransportSession::from_transport_v3(socket, request_id, security)
                }
            };
            session
                .init()
                .await
                .map_err(|source| PollError::Protocol { source })?;
            self.session = Some(session);
        }
        Ok(self.session.as_mut().expect("session was just created"))
    }
}

/// Picks the address for a new session: `current`, or the one after it if `try_next` is set.
///
/// A host can have addresses that the agent does not listen on, such as an IPv6 address for an
/// IPv4-only agent.
fn select_address(
    addresses: &[SocketAddr],
    current: Option<SocketAddr>,
    try_next: bool,
) -> Option<SocketAddr> {
    let position = addresses
        .iter()
        .position(|address| Some(*address) == current);
    match position {
        Some(position) if try_next => addresses.get(position + 1).or_else(|| addresses.first()),
        Some(position) => addresses.get(position),
        None => addresses.first(),
    }
    .copied()
}

#[derive(Default)]
struct ResolvedScalars<'a> {
    tags: MetricTags,
    values: Vec<(String, MetricValue)>,
    /// Tags whose request or conversion failed. Metrics that should carry one of them are skipped,
    /// because without it they would form new series.
    unknown_tags: HashSet<&'a str>,
}

/// Splits the scalar fields into tags and named metric values.
fn resolve_scalars<'a>(
    plan: &'a PollPlan,
    scalars: &Scalars,
    outcome: &mut PollOutcome,
) -> ResolvedScalars<'a> {
    let mut resolved = ResolvedScalars::default();
    for field in &plan.fields {
        // Several fields may share an OID, such as a raw and a scaled copy of one value.
        let Some(datum) = scalars.values.get(&field.oid).cloned() else {
            if field.is_tag && scalars.failed.contains(&field.oid) {
                resolved.unknown_tags.insert(&field.name);
            }
            continue;
        };
        match resolve(field, datum) {
            Ok(Resolved::Tag(value)) => {
                resolved.tags.replace(field.name.clone(), value);
            }
            Ok(Resolved::Value(value)) => resolved.values.push((field.name.clone(), value)),
            Ok(Resolved::Absent) => {}
            Err(reason) => {
                if field.is_tag {
                    resolved.unknown_tags.insert(&field.name);
                }
                outcome.value_errors.push(ValueError {
                    field: field.name.clone(),
                    reason,
                });
            }
        }
    }
    resolved
}

enum Resolved {
    Tag(String),
    Value(MetricValue),
    Absent,
}

/// Applies a field's conversion, scale and type to a fetched value.
fn resolve(field: &PlannedField, datum: Datum) -> Result<Resolved, String> {
    if matches!(datum, Datum::Missing | Datum::EndOfMibView) {
        return Ok(Resolved::Absent);
    }
    let datum = match field.conversion {
        Some(conversion) => datum.convert(conversion)?,
        None => datum,
    };

    if field.is_tag {
        return Ok(datum
            .into_tag_value()
            .map_or(Resolved::Absent, Resolved::Tag));
    }

    let Some((value, is_counter)) = datum.as_number() else {
        return Err(format!(
            "expected a number but got {}; set `is_tag` or use the `int` or `float` conversion",
            datum.describe()
        ));
    };
    let value = field.scale.map_or(value, |scale| value * scale);
    let is_counter = match field.metric_type {
        Some(MetricTypeOverride::Counter) => true,
        Some(MetricTypeOverride::Gauge) => false,
        None => is_counter,
    };
    Ok(Resolved::Value(if is_counter {
        MetricValue::Counter { value }
    } else {
        MetricValue::Gauge { value }
    }))
}

struct MetricBuilder<'a> {
    plan: &'a PollPlan,
    timestamp: DateTime<Utc>,
    endpoint: &'a str,
}

impl MetricBuilder<'_> {
    /// Combines static tags, the endpoint tag and `extra`, in increasing order of precedence.
    fn base_tags<'t>(&self, extra: impl IntoIterator<Item = (&'t str, &'t str)>) -> MetricTags {
        let mut tags = MetricTags::default();
        for (key, value) in &self.plan.static_tags {
            tags.replace(key.clone(), value.clone());
        }
        if let Some(endpoint_tag) = &self.plan.endpoint_tag {
            tags.replace(endpoint_tag.clone(), self.endpoint.to_string());
        }
        for (key, value) in extra {
            tags.replace(key.to_string(), value.to_string());
        }
        tags
    }

    fn metric(&self, name: String, value: MetricValue, tags: MetricTags) -> Metric {
        Metric::new(name, MetricKind::Absolute, value)
            .with_namespace(self.plan.namespace.clone())
            .with_tags(Some(tags))
            .with_timestamp(Some(self.timestamp))
    }

    /// The `up` gauge, reporting whether the agent responded during this poll.
    fn up(&self, reachable: bool) -> Metric {
        self.metric(
            UP_METRIC.to_string(),
            MetricValue::Gauge {
                value: if reachable { 1.0 } else { 0.0 },
            },
            self.base_tags(iter::empty()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(name: &str) -> PlannedField {
        PlannedField {
            name: name.to_string(),
            oid: NumericOid::parse("1.3.6.1").expect("OID should parse"),
            is_tag: false,
            conversion: None,
            scale: None,
            metric_type: None,
        }
    }

    fn value(resolved: Result<Resolved, String>) -> MetricValue {
        match resolved {
            Ok(Resolved::Value(value)) => value,
            _ => panic!("expected a metric value"),
        }
    }

    #[test]
    fn selects_addresses() {
        let [first, second, other] =
            ["[::1]:161", "127.0.0.1:161", "10.0.0.1:161"].map(|a| a.parse().unwrap());
        let addresses = [first, second];

        assert_eq!(select_address(&addresses, None, false), Some(first));
        assert_eq!(select_address(&addresses, Some(first), false), Some(first));
        assert_eq!(select_address(&addresses, Some(first), true), Some(second));
        assert_eq!(select_address(&addresses, Some(second), true), Some(first));
        // The host no longer resolves to the address that was in use.
        assert_eq!(select_address(&addresses, Some(other), false), Some(first));
        assert_eq!(select_address(&[], None, false), None);
    }

    /// Creates an agent whose every request fails, because nothing listens on its port.
    fn silent_agent(retries: u32) -> Agent {
        let settings = SessionSettings {
            version: SnmpVersion::V2c,
            community: "public".to_string().into(),
            security: None,
            timeout: Duration::from_millis(100),
            retries,
            max_repetitions: 10,
        };
        Agent::new(String::new(), "127.0.0.1".to_string(), 1, settings)
    }

    #[tokio::test]
    async fn stays_on_the_address_that_responded() {
        let resolved = SocketAddr::from(([127, 0, 0, 1], 1));
        let responding = SocketAddr::from(([127, 0, 0, 2], 1));
        let mut agent = silent_agent(0);
        let oids = [NumericOid::parse("1.3.6.1").expect("OID should parse")];

        // Once the agent has responded, the poll keeps its address, whatever the host resolves to.
        agent.address = Some(responding);
        agent.responded = true;
        assert!(agent.request(Request::Get(&oids)).await.is_err());
        assert_eq!(agent.address, Some(responding));
        assert!(!agent.try_next_address);

        // Without a response, the next attempt moves on.
        agent.responded = false;
        assert!(agent.request(Request::Get(&oids)).await.is_err());
        assert_eq!(agent.address, Some(resolved));
        assert!(agent.try_next_address);
    }

    #[tokio::test]
    async fn changes_address_for_the_poll_after_a_failed_request() {
        let resolved = SocketAddr::from(([127, 0, 0, 1], 1));
        let responding = SocketAddr::from(([127, 0, 0, 2], 1));
        let mut agent = silent_agent(1);
        let oids = [NumericOid::parse("1.3.6.1").expect("OID should parse")];

        agent.address = Some(responding);
        agent.responded = true;
        assert!(agent.request(Request::Get(&oids)).await.is_err());

        // The rest of the poll stays on the address.
        agent.session().await.expect("session should open");
        assert_eq!(agent.address, Some(responding));

        // The next poll replaces the open session.
        let plan = PollPlan {
            namespace: None,
            endpoint_tag: None,
            static_tags: BTreeMap::new(),
            fields: vec![field("uptime")],
            tables: Vec::new(),
        };
        agent.poll(&plan).await;
        assert_eq!(agent.address, Some(resolved));
    }

    #[test]
    fn resolves_counter_and_gauge() {
        let datum = Datum::Integer {
            value: 10,
            counter: true,
        };
        assert_eq!(
            value(resolve(&field("a"), datum.clone())),
            MetricValue::Counter { value: 10.0 }
        );

        let mut overridden = field("a");
        overridden.metric_type = Some(MetricTypeOverride::Gauge);
        assert_eq!(
            value(resolve(&overridden, datum)),
            MetricValue::Gauge { value: 10.0 }
        );
    }

    #[test]
    fn applies_scale() {
        let mut scaled = field("temperature");
        scaled.scale = Some(0.1);
        let datum = Datum::Integer {
            value: 235,
            counter: false,
        };
        match value(resolve(&scaled, datum)) {
            MetricValue::Gauge { value } => assert!((value - 23.5).abs() < 1e-9),
            other => panic!("unexpected value {other:?}"),
        }
    }

    #[test]
    fn rejects_text_values() {
        let result = resolve(&field("descr"), Datum::Bytes(b"eth0".to_vec()));
        assert!(result.is_err());
    }

    #[test]
    fn resolves_tags_and_missing_values() {
        let mut tag = field("descr");
        tag.is_tag = true;
        assert!(matches!(
            resolve(&tag, Datum::Bytes(b"eth0".to_vec())),
            Ok(Resolved::Tag(value)) if value == "eth0"
        ));
        assert!(matches!(
            resolve(&field("a"), Datum::Missing),
            Ok(Resolved::Absent)
        ));
    }

    #[test]
    fn builds_tags_in_precedence_order() {
        let plan = PollPlan {
            namespace: Some("snmp".to_string()),
            endpoint_tag: Some("endpoint".to_string()),
            static_tags: BTreeMap::from([
                ("site".to_string(), "dc1".to_string()),
                ("endpoint".to_string(), "overridden".to_string()),
            ]),
            fields: vec![],
            tables: vec![],
        };
        let metric = MetricBuilder {
            plan: &plan,
            timestamp: Utc::now(),
            endpoint: "10.0.0.1",
        }
        .up(true);
        assert_eq!(metric.name(), "up");
        assert_eq!(metric.namespace(), Some("snmp"));
        assert_eq!(metric.tag_value("endpoint").as_deref(), Some("10.0.0.1"));
        assert_eq!(metric.tag_value("site").as_deref(), Some("dc1"));
        assert_eq!(metric.value(), &MetricValue::Gauge { value: 1.0 });
    }

    #[test]
    fn session_settings_debug_hides_credentials() {
        let settings = SessionSettings {
            version: SnmpVersion::V3,
            community: "community-secret".to_string().into(),
            security: Some(snmp2::v3::Security::new(b"user", b"auth-secret")),
            timeout: Duration::from_secs(1),
            retries: 0,
            max_repetitions: 10,
        };
        assert_eq!(
            format!("{settings:?}"),
            "SessionSettings { version: V3, timeout: 1s, retries: 0, max_repetitions: 10, .. }"
        );
    }
}
