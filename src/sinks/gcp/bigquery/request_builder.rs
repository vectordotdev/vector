use crate::codecs::encoding::ProtobufSerializer;
use bytes::{Bytes, BytesMut};
use prost::{Message, encoding::encoded_len_varint};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio_util::codec::Encoder;
use vector_lib::event::Finalizable;
use vector_lib::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};
use vector_lib::request_metadata::RequestMetadata;
use vector_lib::sink::PreparationError;

use super::proto::google::cloud::bigquery::storage::v1 as proto;
use super::service::{BigqueryRequest, BigqueryRow};
use crate::event::{Event, EventFinalizers};
use crate::sinks::util::IncrementalRequestBuilder;
use crate::sinks::util::metadata::RequestMetadataBuilder;
use crate::sinks::util::request_builder::{EncodedChunk, IncrementalPayloads};

// 10MB maximum request size:
// https://cloud.google.com/bigquery/docs/reference/storage/rpc/google.cloud.bigquery.storage.v1#appendrowsrequest
pub(super) const MAX_BATCH_PAYLOAD_SIZE: usize = 10_000_000;

// This buffer is subtracted from the row length budget to account for varint growth in nested message
// length prefixes. As rows fill up to 10MB, the size of the varint required to encode the length
// grows to 4 bytes (up from 1). The same growth occurs one level up, in ProtoData.
const LENGTH_PREFIX_BUFFER: usize = 6;

#[derive(Debug, snafu::Snafu)]
pub(super) enum BigqueryRequestBuilderError {
    #[snafu(display("Encoding protobuf failed: {}", message))]
    ProtobufEncoding { message: String },
    #[snafu(display(
        "Protobuf message `{}` references `{}` which is an external type.",
        root,
        type_name
    ))]
    ExternalTypeReference { root: String, type_name: String },
    #[snafu(display("Protobuf message `{}` is not defined with proto2 syntax.", root))]
    UnsupportedSyntax { root: String },
}

/// Returns the first referenced type that isn't self-contained.
fn find_external_type_reference(
    descriptor: &prost_types::DescriptorProto,
    root_full_name: &str,
) -> Option<String> {
    let root = format!(".{root_full_name}");
    let nested_prefix = format!("{root}.");
    let mut pending = vec![descriptor];
    while let Some(message) = pending.pop() {
        for field in &message.field {
            let type_name = field.type_name();
            if !type_name.is_empty() && type_name != root && !type_name.starts_with(&nested_prefix)
            {
                return Some(type_name.trim_start_matches('.').to_owned());
            }
        }
        pending.extend(&message.nested_type);
    }
    None
}

/// Rewrites references to the root message and its nested types so they resolve without the
/// message's package or enclosing messages.
///
/// BigQuery only receives the root `DescriptorProto` and resolves it as if it were a top-level
/// message in a file without a package. For example, a `.pkg.Root.Nested` must become `.Root.Nested`.
fn strip_type_name_prefix(descriptor: &mut prost_types::DescriptorProto, root_full_name: &str) {
    let old_root = format!(".{root_full_name}");
    let new_root = format!(".{}", descriptor.name());
    if old_root == new_root {
        return;
    }
    let mut pending = vec![descriptor];
    while let Some(message) = pending.pop() {
        for field in &mut message.field {
            if let Some(rest) = field
                .type_name
                .as_deref()
                .and_then(|type_name| type_name.strip_prefix(&old_root))
                .filter(|rest| rest.is_empty() || rest.starts_with('.'))
            {
                field.type_name = Some(format!("{new_root}{rest}"));
            }
        }
        pending.extend(&mut message.nested_type);
    }
}

impl From<vector_common::Error> for BigqueryRequestBuilderError {
    fn from(error: vector_common::Error) -> Self {
        BigqueryRequestBuilderError::ProtobufEncoding {
            message: format!("{error}"),
        }
    }
}

#[derive(Default)]
pub(super) struct BigqueryRequestMetadata {
    request_metadata: RequestMetadata,
    rows: Vec<BigqueryRow>,
}

type Chunk = EncodedChunk<
    BigqueryRequestMetadata,
    proto::append_rows_request::ProtoData,
    BigqueryRequestBuilderError,
>;

pub(super) struct BigqueryRequestBuilder {
    protobuf_serializer: ProtobufSerializer,
    write_stream: String,
    // Cached schema for inclusion in every AppendRowsRequest.
    proto_schema: proto::ProtoSchema,
    // Encoded size of a full AppendRowsRequest with no rows, used to compute batch size limits.
    request_overhead: usize,
}

impl BigqueryRequestBuilder {
    pub(super) fn new(
        protobuf_serializer: ProtobufSerializer,
        write_stream: String,
    ) -> Result<Self, BigqueryRequestBuilderError> {
        let mut descriptor_proto = protobuf_serializer.descriptor_proto().clone();
        let root_full_name = protobuf_serializer.message_full_name();

        // The Storage Write API expects rows with proto2 semantics, especially for default values.
        if protobuf_serializer.syntax() != prost_reflect::Syntax::Proto2 {
            return Err(BigqueryRequestBuilderError::UnsupportedSyntax {
                root: root_full_name.to_owned(),
            });
        }

        // BigQuery only receives the root message's `DescriptorProto`, so it must be self-contained.
        if let Some(type_name) = find_external_type_reference(&descriptor_proto, root_full_name) {
            return Err(BigqueryRequestBuilderError::ExternalTypeReference {
                root: root_full_name.to_owned(),
                type_name,
            });
        }

        // Because the entire proto is self-contained, we can rewrite the roots.
        strip_type_name_prefix(&mut descriptor_proto, root_full_name);
        let proto_schema = proto::ProtoSchema {
            proto_descriptor: Some(descriptor_proto),
        };
        let request_overhead = proto::AppendRowsRequest {
            write_stream: write_stream.clone(),
            offset: None,
            trace_id: String::new(),
            missing_value_interpretations: BTreeMap::new(),
            default_missing_value_interpretation: 0,
            rows: Some(proto::append_rows_request::Rows::ProtoRows(
                proto::append_rows_request::ProtoData {
                    writer_schema: Some(proto_schema.clone()),
                    rows: Some(proto::ProtoRows {
                        serialized_rows: vec![],
                    }),
                },
            )),
        }
        .encoded_len();

        if request_overhead.saturating_add(LENGTH_PREFIX_BUFFER) >= MAX_BATCH_PAYLOAD_SIZE {
            // This could only really happen if the proto schema is extremely large.
            // Unlikely to be a problem in the real world but it's better to be defensive.
            return Err(BigqueryRequestBuilderError::ProtobufEncoding {
                message: format!("Request overhead ({request_overhead} bytes) is too large"),
            });
        }

        Ok(Self {
            protobuf_serializer,
            write_stream,
            proto_schema,
            request_overhead,
        })
    }

    /// Builds the request metadata and payload for a chunk of rows.
    fn finish_chunk(&self, rows: Vec<BigqueryRow>, serialized_rows: Vec<Bytes>) -> Chunk {
        let proto_data = proto::append_rows_request::ProtoData {
            writer_schema: Some(self.proto_schema.clone()),
            rows: Some(proto::ProtoRows { serialized_rows }),
        };
        let size = NonZeroUsize::new(proto_data.encoded_len())
            .expect("encoded payload can never be empty");
        let (finalizers, metadata) = BigqueryRow::merged(&rows);
        let metadata = BigqueryRequestMetadata {
            request_metadata: metadata.with_request_size(size),
            rows,
        };
        EncodedChunk {
            result: Ok((metadata, proto_data)),
            finalizers,
        }
    }
}

/// A chunk for an event that can't be sent. It will be finalized as `Rejected`.
fn rejected_event(
    finalizers: EventFinalizers,
    reason: &'static str,
    error: BigqueryRequestBuilderError,
) -> Chunk {
    emit(ComponentEventsDropped::<UNINTENTIONAL> { count: 1, reason });
    EncodedChunk {
        result: Err(PreparationError::Permanent(error)),
        finalizers,
    }
}

impl IncrementalRequestBuilder<Vec<Event>> for BigqueryRequestBuilder {
    type Metadata = BigqueryRequestMetadata;
    type Payload = proto::append_rows_request::ProtoData;
    type Request = BigqueryRequest;
    type Error = BigqueryRequestBuilderError;

    fn encode_events_incremental(
        &mut self,
        input: Vec<Event>,
    ) -> IncrementalPayloads<Self::Metadata, Self::Payload, Self::Error> {
        let max_serialized_rows_len =
            MAX_BATCH_PAYLOAD_SIZE - self.request_overhead - LENGTH_PREFIX_BUFFER;
        let mut results = vec![];
        let mut rows = vec![];
        let mut serialized_rows: Vec<Bytes> = vec![];
        let mut serialized_rows_len = 0;
        for mut event in input {
            let finalizers = event.take_finalizers();
            let event_metadata = RequestMetadataBuilder::from_event(&event);
            let mut bytes = BytesMut::new();
            if let Err(e) = self.protobuf_serializer.encode(event, &mut bytes) {
                results.push(rejected_event(
                    finalizers,
                    "Failed to encode event.",
                    BigqueryRequestBuilderError::ProtobufEncoding {
                        message: format!("{e}"),
                    },
                ));
                continue;
            }

            // Each row in ProtoRows.serialized_rows (field 1, wire type 2) is encoded as
            // 1 byte tag + varint(len) bytes + payload bytes.
            let row_framed_size = bytes.len() + 1 + encoded_len_varint(bytes.len() as u64);
            if row_framed_size > max_serialized_rows_len {
                // A single event that exceeds the limit cannot be sent in any request, reject it immediately.
                results.push(rejected_event(
                    finalizers,
                    "Event is too large to send.",
                    BigqueryRequestBuilderError::ProtobufEncoding {
                        message: format!(
                            "Event ({row_framed_size} bytes including proto framing) exceeds the maximum allowed serialized rows size ({max_serialized_rows_len} bytes).",
                        ),
                    },
                ));
                continue;
            }

            if row_framed_size + serialized_rows_len > max_serialized_rows_len {
                // Adding this event would overflow the current chunk so flush it first.
                results.push(self.finish_chunk(
                    std::mem::take(&mut rows),
                    std::mem::take(&mut serialized_rows),
                ));
                serialized_rows_len = 0;
            }
            // Keeping each row's finalizers and metadata costs an allocation per event, but lets
            // rows BigQuery reports errors for be rejected individually.
            rows.push(BigqueryRow {
                finalizers,
                metadata: event_metadata,
            });
            serialized_rows_len += row_framed_size;
            serialized_rows.push(bytes.freeze());
        }

        // flush the final chunk if there are any events left.
        if !serialized_rows.is_empty() {
            results.push(self.finish_chunk(rows, serialized_rows));
        }
        results
    }

    fn build_request(
        &mut self,
        metadata: Self::Metadata,
        finalizers: EventFinalizers,
        payload: Self::Payload,
    ) -> Self::Request {
        let request = proto::AppendRowsRequest {
            write_stream: self.write_stream.clone(),
            offset: None, // not supported by _default stream
            trace_id: String::new(),
            missing_value_interpretations: BTreeMap::new(),
            default_missing_value_interpretation: 0,
            rows: Some(proto::append_rows_request::Rows::ProtoRows(payload)),
        };
        let uncompressed_size = request.encoded_len();
        BigqueryRequest {
            request,
            metadata: metadata.request_metadata,
            finalizers,
            rows: metadata.rows.into(),
            flagged: Arc::default(),
            uncompressed_size,
        }
    }
}

#[cfg(test)]
mod test {
    use crate::codecs::encoding::{ProtobufSerializerConfig, ProtobufSerializerOptions};
    use crate::event::{Event, EventMetadata, LogEvent, ObjectMap, Value};
    use bytes::{BufMut, Bytes, BytesMut};
    use std::path::PathBuf;

    use super::{BigqueryRequestBuilder, MAX_BATCH_PAYLOAD_SIZE};
    use crate::sinks::util::IncrementalRequestBuilder;

    const OVERSIZED_PAYLOAD: &[u8] = &[0u8; MAX_BATCH_PAYLOAD_SIZE];

    fn make_oversized_event() -> Event {
        Event::Log(LogEvent::from_parts(
            Value::Object(ObjectMap::from([(
                "email".into(),
                Value::Bytes(Bytes::from_static(OVERSIZED_PAYLOAD)),
            )])),
            EventMetadata::default(),
        ))
    }

    fn make_request_builder() -> BigqueryRequestBuilder {
        let desc_file = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join("lib/codecs/tests/data/protobuf/protos/test_protobuf.desc");
        let protobuf_serializer = ProtobufSerializerConfig {
            protobuf: ProtobufSerializerOptions {
                desc_file,
                message_type: "test_protobuf.Person".into(),
                use_json_names: false,
            },
        }
        .build()
        .unwrap();
        BigqueryRequestBuilder::new(
            protobuf_serializer,
            "/projects/123/datasets/456/tables/789/streams/_default".to_string(),
        )
        .unwrap()
    }

    #[test]
    fn no_events() {
        let mut request_builder = make_request_builder();
        let results = request_builder.encode_events_incremental(vec![]);
        assert!(results.is_empty());
    }

    #[test]
    fn batch_is_split_into_chunks() {
        let mut request_builder = make_request_builder();
        let mut data = BytesMut::with_capacity(63336);
        for i in 1..data.capacity() {
            data.put_u64(i as u64);
        }
        let events = (0..128)
            .map(|_| {
                Event::Log(LogEvent::from_parts(
                    Value::Object(ObjectMap::from([
                        ("name".into(), Value::Bytes(Bytes::from("hello world"))),
                        ("email".into(), Value::Bytes(data.clone().into())),
                    ])),
                    EventMetadata::default(),
                ))
            })
            .collect();
        let results = request_builder.encode_events_incremental(events);
        assert!(results.iter().all(|chunk| chunk.result.is_ok()));
        assert!(results.len() > 1);
    }

    #[test]
    fn oversized_event_is_rejected() {
        let mut request_builder = make_request_builder();
        let results = request_builder.encode_events_incremental(vec![make_oversized_event()]);
        assert_eq!(results.len(), 1);
        assert!(results[0].result.is_err());
    }

    #[test]
    fn oversized_event_mixed_with_normal_event() {
        let mut request_builder = make_request_builder();
        let normal_event = Event::Log(LogEvent::from_parts(
            Value::Object(ObjectMap::from([(
                "name".into(),
                Value::Bytes(Bytes::from("hello")),
            )])),
            EventMetadata::default(),
        ));
        let results =
            request_builder.encode_events_incremental(vec![normal_event, make_oversized_event()]);
        assert_eq!(
            results.iter().filter(|chunk| chunk.result.is_ok()).count(),
            1
        );
        assert_eq!(
            results.iter().filter(|chunk| chunk.result.is_err()).count(),
            1
        );
    }
}
