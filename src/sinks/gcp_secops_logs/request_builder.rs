//! Encodes events as Chronicle API `Log` entries and splits them into requests under the size
//! limit.

use std::{collections::BTreeMap, io::Write as _};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Datelike as _, SecondsFormat, Timelike as _, Utc};
use http::Uri;
use serde::Serialize;
use snafu::Snafu;
use tokio_util::codec::Encoder as _;
use vector_lib::{
    codecs::encoding,
    internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit},
};

use super::{
    config::{MAX_REQUEST_BYTES, SecOpsLogsConfig, import_url},
    service::SecOpsLogsRequest,
};
use crate::sinks::{
    gcp_chronicle_unstructured::partitioner::ChroniclePartitionKey, prelude::*, util::Compressor,
};

const BODY_PREFIX: &[u8] = br#"{"inlineSource":{"logs":["#;
const NANOS_PER_SEC: u32 = 1_000_000_000;

#[derive(Debug, Snafu)]
pub(super) enum SecOpsLogsBuildError {
    #[snafu(display("log_type rendered to an empty string and no fallback_log_type is set"))]
    EmptyLogType,
    #[snafu(display("Invalid import URI: {source}"))]
    InvalidUri { source: http::uri::InvalidUri },
    #[snafu(display("Failed to encode the event: {source}"))]
    Encode { source: encoding::Error },
    #[snafu(display("The event encoded to empty data"))]
    EmptyData,
    #[snafu(display("Failed to serialize the log entry: {source}"))]
    Serialize { source: serde_json::Error },
    #[snafu(display(
        "Event timestamp year {year} is outside the years 1 to 9999 that the Chronicle API accepts"
    ))]
    TimestampOutOfRange { year: i32 },
    #[snafu(display("Log entry of {size} bytes exceeds the 4 MB Chronicle API limit"))]
    TooLarge { size: usize },
    #[snafu(display("Failed to compress the request: {source}"))]
    Compress { source: std::io::Error },
}

#[derive(Clone, Debug, Serialize)]
struct LogLabel {
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogEntry<'a> {
    data: String,
    #[serde(rename = "logEntryTime")]
    event_time: String,
    collection_time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_namespace: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<&'a BTreeMap<String, LogLabel>>,
}

struct EncodedEntry {
    json: Vec<u8>,
    events_byte_size: usize,
    json_size: GroupedCountByteSize,
}

#[derive(Clone, Debug)]
pub(super) struct SecOpsLogsRequestBuilder {
    pub(super) instance_url: String,
    pub(super) max_request_bytes: usize,
    encoder: vector_lib::codecs::Encoder<()>,
    transformer: Transformer,
    compression: Compression,
    labels: Option<BTreeMap<String, LogLabel>>,
    fallback_log_type: Option<String>,
    body_suffix: Vec<u8>,
}

impl SecOpsLogsRequestBuilder {
    pub(super) fn new(config: &SecOpsLogsConfig, instance_url: String) -> crate::Result<Self> {
        let serializer = config.encoding.config().build()?;
        Ok(Self {
            instance_url,
            max_request_bytes: MAX_REQUEST_BYTES,
            encoder: vector_lib::codecs::Encoder::<()>::new(serializer),
            transformer: config.encoding.transformer(),
            compression: Compression::from(config.compression),
            labels: log_labels(config.labels.as_ref()),
            fallback_log_type: config.fallback_log_type.clone(),
            body_suffix: body_suffix(config.forwarder.as_deref())?,
        })
    }

    /// Builds one or more requests from a batch. Events that cannot be sent are rejected here,
    /// so their finalizers never report them as delivered.
    pub(super) fn build_requests(
        &self,
        key: &ChroniclePartitionKey,
        mut events: Vec<Event>,
    ) -> Vec<SecOpsLogsRequest> {
        let uri = match self.import_uri(&key.log_type) {
            Ok(uri) => uri,
            Err(error) => {
                reject(&events.take_finalizers(), events.len(), &error);
                return Vec::new();
            }
        };
        let namespace = key.namespace.as_deref().filter(|ns| !ns.is_empty());
        let now = normalize_leap_second(Utc::now());
        let mut encoder = self.encoder.clone();

        let mut requests = Vec::new();
        let mut pending = PendingRequest::new();
        for mut event in events {
            let finalizers = event.take_finalizers();
            let entry = match self.encode_entry(&mut encoder, event, now, namespace) {
                Ok(entry) => entry,
                Err(error) => {
                    reject(&finalizers, 1, &error);
                    continue;
                }
            };
            if !pending.is_empty() && !self.fits(&pending, &entry) {
                requests.extend(self.finish_request(pending, &uri));
                pending = PendingRequest::new();
            }
            pending.push(entry, finalizers);
        }
        if !pending.is_empty() {
            requests.extend(self.finish_request(pending, &uri));
        }
        requests
    }

    fn import_uri(&self, rendered_log_type: &str) -> Result<Uri, SecOpsLogsBuildError> {
        let log_type = if rendered_log_type.is_empty() {
            self.fallback_log_type
                .as_deref()
                .ok_or(SecOpsLogsBuildError::EmptyLogType)?
        } else {
            rendered_log_type
        };
        import_url(&self.instance_url, log_type)
            .parse()
            .map_err(|source| SecOpsLogsBuildError::InvalidUri { source })
    }

    fn encode_entry(
        &self,
        encoder: &mut vector_lib::codecs::Encoder<()>,
        mut event: Event,
        now: DateTime<Utc>,
        namespace: Option<&str>,
    ) -> Result<EncodedEntry, SecOpsLogsBuildError> {
        let events_byte_size = event.size_of();
        let log_entry_time = normalize_leap_second(event_timestamp(&event).unwrap_or(now));
        check_timestamp_range(log_entry_time)?;
        self.transformer.transform(&mut event);
        let mut json_size = telemetry().create_request_count_byte_size();
        json_size.add_event(&event, event.estimated_json_encoded_size_of());

        let data = encode_event(encoder, event)?;
        let entry = LogEntry {
            data: BASE64_STANDARD.encode(&data),
            event_time: rfc3339(log_entry_time),
            // Must not be before `logEntryTime`, which a fast event clock would otherwise cause.
            collection_time: rfc3339(now.max(log_entry_time)),
            environment_namespace: namespace,
            labels: self.labels.as_ref(),
        };
        let json = serde_json::to_vec(&entry)
            .map_err(|source| SecOpsLogsBuildError::Serialize { source })?;

        let size = self.envelope_len() + json.len();
        if size > self.max_request_bytes {
            return Err(SecOpsLogsBuildError::TooLarge { size });
        }
        Ok(EncodedEntry {
            json,
            events_byte_size,
            json_size,
        })
    }

    const fn envelope_len(&self) -> usize {
        BODY_PREFIX.len() + self.body_suffix.len()
    }

    const fn fits(&self, pending: &PendingRequest, entry: &EncodedEntry) -> bool {
        pending.body.len() + 1 + entry.json.len() + self.body_suffix.len() <= self.max_request_bytes
    }

    fn finish_request(&self, pending: PendingRequest, uri: &Uri) -> Option<SecOpsLogsRequest> {
        let PendingRequest {
            mut body,
            event_count,
            finalizers,
            events_byte_size,
            json_size,
        } = pending;
        body.extend_from_slice(&self.body_suffix);
        let encoded_size = body.len();

        let (body, content_encoding) = match self.compress(body) {
            Ok(compressed) => compressed,
            Err(error) => {
                reject(&finalizers, event_count, &error);
                return None;
            }
        };
        let metadata = RequestMetadata::new(
            event_count,
            events_byte_size,
            encoded_size,
            body.len(),
            json_size,
        );
        Some(SecOpsLogsRequest {
            uri: uri.clone(),
            body,
            content_encoding,
            finalizers,
            metadata,
        })
    }

    /// Returns the body to send and its `Content-Encoding`.
    fn compress(
        &self,
        body: Vec<u8>,
    ) -> Result<(Bytes, Option<&'static str>), SecOpsLogsBuildError> {
        if !self.compression.is_compressed() {
            return Ok((Bytes::from(body), None));
        }
        let mut compressor = Compressor::from(self.compression);
        let compressed = compressor
            .write_all(&body)
            .and_then(|()| compressor.finish())
            .map(BytesMut::freeze)
            .map_err(|source| SecOpsLogsBuildError::Compress { source })?;
        // gzip can grow a body (for example at level 0), and the limit applies on the wire too.
        if compressed.len() > self.max_request_bytes {
            debug!(
                compressed_bytes = compressed.len(),
                uncompressed_bytes = body.len(),
                "Sending the request uncompressed, because compression made it larger than the limit."
            );
            return Ok((Bytes::from(body), None));
        }
        Ok((compressed, self.compression.content_encoding()))
    }
}

struct PendingRequest {
    body: Vec<u8>,
    event_count: usize,
    finalizers: EventFinalizers,
    events_byte_size: usize,
    json_size: GroupedCountByteSize,
}

impl PendingRequest {
    fn new() -> Self {
        Self {
            body: BODY_PREFIX.to_vec(),
            event_count: 0,
            finalizers: EventFinalizers::default(),
            events_byte_size: 0,
            json_size: telemetry().create_request_count_byte_size(),
        }
    }

    const fn is_empty(&self) -> bool {
        self.event_count == 0
    }

    fn push(&mut self, entry: EncodedEntry, finalizers: EventFinalizers) {
        if !self.is_empty() {
            self.body.push(b',');
        }
        self.body.extend_from_slice(&entry.json);
        self.event_count += 1;
        self.finalizers.merge(finalizers);
        self.events_byte_size += entry.events_byte_size;
        self.json_size += entry.json_size;
    }
}

fn log_labels(
    labels: Option<&std::collections::HashMap<String, String>>,
) -> Option<BTreeMap<String, LogLabel>> {
    let labels: BTreeMap<_, _> = labels?
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                LogLabel {
                    value: value.clone(),
                },
            )
        })
        .collect();
    (!labels.is_empty()).then_some(labels)
}

fn body_suffix(forwarder: Option<&str>) -> serde_json::Result<Vec<u8>> {
    let mut suffix = b"]".to_vec();
    if let Some(forwarder) = forwarder {
        suffix.extend_from_slice(br#","forwarder":"#);
        serde_json::to_writer(&mut suffix, forwarder)?;
    }
    suffix.extend_from_slice(b"}}");
    Ok(suffix)
}

fn event_timestamp(event: &Event) -> Option<DateTime<Utc>> {
    event
        .as_log()
        .get_timestamp()
        .and_then(Value::as_timestamp)
        .copied()
}

// Protobuf `Timestamp` uses 60-second minutes, so carry chrono leap seconds
// (`nanosecond >= 1_000_000_000`) into the following second to match protojson.
fn normalize_leap_second(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = timestamp.nanosecond();
    if nanos < NANOS_PER_SEC {
        return timestamp;
    }
    let extra_secs = i64::from(nanos / NANOS_PER_SEC);
    let remainder_nanos = nanos % NANOS_PER_SEC;
    timestamp
        .timestamp()
        .checked_add(extra_secs)
        .and_then(|secs| DateTime::from_timestamp(secs, remainder_nanos))
        .unwrap_or(timestamp)
}

// The Chronicle API takes protobuf `Timestamp` values, which allow only years 1 to 9999.
// Outside that range the whole request fails, so reject the one event instead.
fn check_timestamp_range(timestamp: DateTime<Utc>) -> Result<(), SecOpsLogsBuildError> {
    let year = timestamp.year();
    if (1..=9999).contains(&year) {
        Ok(())
    } else {
        Err(SecOpsLogsBuildError::TimestampOutOfRange { year })
    }
}

fn rfc3339(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn encode_event(
    encoder: &mut vector_lib::codecs::Encoder<()>,
    event: Event,
) -> Result<BytesMut, SecOpsLogsBuildError> {
    let mut data = BytesMut::new();
    encoder
        .encode(event, &mut data)
        .map_err(|source| SecOpsLogsBuildError::Encode { source })?;
    if data.is_empty() {
        return Err(SecOpsLogsBuildError::EmptyData);
    }
    Ok(data)
}

fn reject(finalizers: &EventFinalizers, count: usize, error: &SecOpsLogsBuildError) {
    finalizers.update_status(EventStatus::Rejected);
    emit(SinkRequestBuildError { error });
    // `Encoder::encode` emits `EncoderSerializeError`, which already emits
    // `ComponentEventsDropped` for the event.
    if !matches!(error, SecOpsLogsBuildError::Encode { .. }) {
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count,
            reason: &error.to_string(),
        });
    }
}
