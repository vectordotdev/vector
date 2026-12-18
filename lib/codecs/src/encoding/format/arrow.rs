//! Arrow IPC streaming format codec for batched event encoding
//!
//! Provides Apache Arrow IPC stream format encoding with static schema support.
//! This implements the streaming variant of the Arrow IPC protocol, which writes
//! a continuous stream of record batches without a file footer.

use std::{net::IpAddr, sync::Arc};

use arrow::{
    array::{ArrayRef, FixedSizeBinaryBuilder},
    datatypes::{DataType, Field, FieldRef, Fields, Schema, SchemaRef},
    error::ArrowError,
    ipc::writer::StreamWriter,
    json::reader::{
        ArrayDecoder, DecoderContext, DecoderFactory, ReaderBuilder, Tape, TapeElement,
    },
    record_batch::RecordBatch,
};
use async_trait::async_trait;
use bytes::{BufMut, Bytes, BytesMut};
use snafu::{ResultExt, Snafu, ensure};
use vector_config::configurable_component;
use vector_core::event::Event;

/// Provides Arrow schema for encoding.
///
/// Sinks can implement this trait to provide custom schema fetching logic.
#[async_trait]
pub trait SchemaProvider: Send + Sync + std::fmt::Debug {
    /// Fetch the Arrow schema from the data store.
    ///
    /// This is called during sink configuration build phase to fetch
    /// the schema once at startup, rather than at runtime.
    async fn get_schema(&self) -> Result<Schema, ArrowEncodingError>;
}

/// Configuration for Arrow IPC stream serialization
#[configurable_component]
#[derive(Clone, Default)]
pub struct ArrowStreamSerializerConfig {
    /// The Arrow schema to use for encoding
    #[serde(skip)]
    pub schema: Option<arrow::datatypes::Schema>,

    /// Allow null values for non-nullable fields in the schema.
    ///
    /// When enabled, missing or incompatible values are encoded as null, even for fields
    /// marked as non-nullable in the Arrow schema. This is useful when working with downstream
    /// systems that can handle null values through defaults, computed columns, or other mechanisms.
    ///
    /// When disabled (default), missing values for non-nullable fields results in encoding errors. This is to
    /// help ensure all required data is present before sending it to the sink.
    #[serde(default)]
    pub allow_nullable_fields: bool,
}

impl std::fmt::Debug for ArrowStreamSerializerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArrowStreamSerializerConfig")
            .field(
                "schema",
                &self
                    .schema
                    .as_ref()
                    .map(|s| format!("{} fields", s.fields().len())),
            )
            .field("allow_nullable_fields", &self.allow_nullable_fields)
            .finish()
    }
}

impl ArrowStreamSerializerConfig {
    /// Create a new `ArrowStreamSerializerConfig` with a schema
    #[must_use]
    pub fn new(schema: arrow::datatypes::Schema) -> Self {
        Self {
            schema: Some(schema),
            allow_nullable_fields: false,
        }
    }

    /// The data type of events that are accepted by `ArrowStreamEncoder`.
    #[must_use]
    pub fn input_type(&self) -> vector_core::config::DataType {
        vector_core::config::DataType::Log
    }

    /// The schema required by the serializer.
    #[must_use]
    pub fn schema_requirement(&self) -> vector_core::schema::Requirement {
        vector_core::schema::Requirement::empty()
    }
}

/// Arrow IPC stream batch serializer that holds the schema
#[derive(Clone, Debug)]
pub struct ArrowStreamSerializer {
    schema: SchemaRef,
}

impl ArrowStreamSerializer {
    /// Encode events into a `RecordBatch` without writing to IPC stream format.
    ///
    /// # Errors
    ///
    /// Returns an error if `events` contains no log events, a log event cannot be serialized to
    /// JSON, a non-nullable schema field is missing or null in any event, or the values cannot be
    /// decoded into the schema.
    pub fn encode_to_record_batch(
        &self,
        events: &[Event],
    ) -> Result<RecordBatch, ArrowEncodingError> {
        let values = vector_log_events_to_json_values(events).map_err(|e| {
            ArrowEncodingError::RecordBatchCreation {
                source: arrow::error::ArrowError::JsonError(e.to_string()),
            }
        })?;
        build_record_batch(self.schema.clone(), &values)
    }

    /// Create a new `ArrowStreamSerializer` with the given configuration
    ///
    /// # Errors
    ///
    /// Returns an error if `schema` is not set, or if `allow_nullable_fields` is enabled and the
    /// schema contains a `Map` field whose entries are not a struct of exactly two fields.
    pub fn new(config: ArrowStreamSerializerConfig) -> Result<Self, ArrowEncodingError> {
        let schema = config.schema.ok_or(ArrowEncodingError::MissingSchema)?;

        // If allow_nullable_fields is enabled, transform the schema once here
        // instead of on every batch encoding
        let schema = if config.allow_nullable_fields {
            let nullable_fields: Fields = schema
                .fields()
                .iter()
                .map(|f| make_field_nullable(f))
                .collect::<Result<Vec<_>, _>>()?
                .into();
            Schema::new_with_metadata(nullable_fields, schema.metadata().clone())
        } else {
            schema
        };

        Ok(Self {
            schema: SchemaRef::new(schema),
        })
    }
}

impl tokio_util::codec::Encoder<Vec<Event>> for ArrowStreamSerializer {
    type Error = ArrowEncodingError;

    fn encode(&mut self, events: Vec<Event>, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        if events.is_empty() {
            return Err(ArrowEncodingError::NoEvents);
        }

        let bytes = encode_events_to_arrow_ipc_stream(&events, self.schema.clone())?;

        buffer.extend_from_slice(&bytes);
        Ok(())
    }
}

/// Errors that can occur during Arrow encoding
#[derive(Debug, Snafu)]
pub enum ArrowEncodingError {
    /// Failed to create Arrow record batch
    #[snafu(display("Failed to create Arrow record batch: {source}"))]
    RecordBatchCreation {
        /// The underlying Arrow error
        source: arrow::error::ArrowError,
    },

    /// Failed to write Arrow IPC data
    #[snafu(display("Failed to write Arrow IPC data: {source}"))]
    IpcWrite {
        /// The underlying Arrow error
        source: arrow::error::ArrowError,
    },

    /// No events provided for encoding
    #[snafu(display("No events provided for encoding"))]
    NoEvents,

    /// Failed to fetch schema from provider
    #[snafu(display("Failed to fetch schema from provider: {message}"))]
    SchemaFetchError {
        /// Error message from the provider
        message: String,
    },

    /// Null value encountered for non-nullable field
    #[snafu(display("Null value for non-nullable field '{field_name}'"))]
    NullConstraint {
        /// The field name
        field_name: String,
    },

    /// Arrow serializer requires a schema
    #[snafu(display("Arrow serializer requires a schema"))]
    MissingSchema,

    /// IO error during encoding
    #[snafu(display("IO error: {source}"), context(false))]
    Io {
        /// The underlying IO error
        source: std::io::Error,
    },

    /// Arrow JSON decoding error
    #[snafu(display("Arrow JSON decoding error: {source}"))]
    ArrowJsonDecode {
        /// The underlying Arrow error
        source: arrow::error::ArrowError,
    },

    /// Invalid Map schema structure
    #[snafu(display("Invalid Map schema for field '{field_name}': {reason}"))]
    InvalidMapSchema {
        /// The field name
        field_name: String,
        /// Description of the schema violation
        reason: String,
    },
}

/// Field metadata key marking a `FixedSizeBinary(16)` field whose values are IP address strings.
///
/// The encoder parses each string and writes the address as 16 bytes in network byte order, with
/// IPv4 addresses mapped to IPv6 (`::ffff:a.b.c.d`). This is how ClickHouse stores `IPv6`, and
/// the form it reads back verbatim. Set the key to `"true"` on the field to enable it.
pub const IP_ADDRESS_FIELD_METADATA_KEY: &str = "vector.ip_address";

/// Width in bytes of an encoded IP address.
const IP_ADDRESS_WIDTH: i32 = 16;

/// Uses [`IpAddressDecoder`] for fields marked with [`IP_ADDRESS_FIELD_METADATA_KEY`].
#[derive(Debug)]
struct IpAddressDecoderFactory;

impl DecoderFactory for IpAddressDecoderFactory {
    fn make_default_decoder(
        &self,
        _ctx: &DecoderContext,
        field: &FieldRef,
        _is_nullable: bool,
    ) -> Result<Option<Box<dyn ArrayDecoder>>, ArrowError> {
        let marked = field
            .metadata()
            .get(IP_ADDRESS_FIELD_METADATA_KEY)
            .is_some_and(|value| value == "true");
        if !marked {
            return Ok(None);
        }
        if field.data_type() != &DataType::FixedSizeBinary(IP_ADDRESS_WIDTH) {
            return Err(ArrowError::SchemaError(format!(
                "field '{}' is marked as an IP address but has type {}, expected FixedSizeBinary({IP_ADDRESS_WIDTH})",
                field.name(),
                field.data_type()
            )));
        }
        Ok(Some(Box::new(IpAddressDecoder)))
    }
}

/// Decodes IP address strings into 16-byte IPv6 addresses.
struct IpAddressDecoder;

impl ArrayDecoder for IpAddressDecoder {
    fn decode(&mut self, tape: &Tape<'_>, pos: &[u32]) -> Result<ArrayRef, ArrowError> {
        let mut builder = FixedSizeBinaryBuilder::with_capacity(pos.len(), IP_ADDRESS_WIDTH);
        for &p in pos {
            match tape.get(p) {
                TapeElement::Null => builder.append_null(),
                TapeElement::String(idx) => {
                    let text = tape.get_string(idx);
                    let address = text.parse::<IpAddr>().map_err(|_| {
                        ArrowError::JsonError(format!("invalid IP address '{text}'"))
                    })?;
                    let octets = match address {
                        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
                        IpAddr::V6(v6) => v6.octets(),
                    };
                    builder.append_value(octets)?;
                }
                _ => return Err(tape.error(p, "IP address string")),
            }
        }
        Ok(Arc::new(builder.finish()))
    }
}

/// Encodes a batch of events into Arrow IPC streaming format
pub fn encode_events_to_arrow_ipc_stream(
    events: &[Event],
    schema: SchemaRef,
) -> Result<Bytes, ArrowEncodingError> {
    if events.is_empty() {
        return Err(ArrowEncodingError::NoEvents);
    }

    let json_values = vector_log_events_to_json_values(events).map_err(|e| {
        ArrowEncodingError::RecordBatchCreation {
            source: ArrowError::JsonError(e.to_string()),
        }
    })?;

    let record_batch = build_record_batch(schema, &json_values)?;

    let mut buffer = BytesMut::new().writer();
    let mut writer =
        StreamWriter::try_new(&mut buffer, record_batch.schema_ref()).context(IpcWriteSnafu)?;
    writer.write(&record_batch).context(IpcWriteSnafu)?;
    writer.finish().context(IpcWriteSnafu)?;

    Ok(buffer.into_inner().freeze())
}

/// Recursively makes a Field and all its nested fields nullable
fn make_field_nullable(field: &Field) -> Result<Field, ArrowEncodingError> {
    let new_data_type = match field.data_type() {
        DataType::List(inner_field) => DataType::List(make_field_nullable(inner_field)?.into()),
        DataType::Struct(fields) => DataType::Struct(
            fields
                .iter()
                .map(|f| make_field_nullable(f))
                .collect::<Result<Vec<_>, _>>()?
                .into(),
        ),
        DataType::Map(inner, sorted) => {
            // A Map's inner field is a "entries" Struct<Key, Value>
            let DataType::Struct(fields) = inner.data_type() else {
                return InvalidMapSchemaSnafu {
                    field_name: field.name(),
                    reason: format!("inner type must be Struct, found {:?}", inner.data_type()),
                }
                .fail();
            };

            ensure!(
                fields.len() == 2,
                InvalidMapSchemaSnafu {
                    field_name: field.name(),
                    reason: format!("expected 2 fields (key, value), found {}", fields.len()),
                },
            );
            let key_field = &fields[0];
            let value_field = &fields[1];

            let new_struct_fields: Fields =
                [key_field.clone(), make_field_nullable(value_field)?.into()].into();

            // Reconstruct the inner "entries" field
            // The inner field itself must be non-nullable (only the Map wrapper is nullable)
            let new_inner_field = inner
                .as_ref()
                .clone()
                .with_data_type(DataType::Struct(new_struct_fields))
                .with_nullable(false);

            DataType::Map(new_inner_field.into(), *sorted)
        }
        other => other.clone(),
    };

    Ok(field
        .clone()
        .with_data_type(new_data_type)
        .with_nullable(true))
}

/// Returns true if the field is absent from the value's object map, or explicitly null.
/// Find non-nullable schema fields that are missing or null in any of the given events.
#[must_use]
pub fn find_null_non_nullable_fields<'a>(
    schema: &'a Schema,
    values: &[serde_json::Value],
) -> Vec<&'a str> {
    schema
        .fields()
        .iter()
        .filter(|field| {
            !field.is_nullable()
                && values.iter().any(|value| {
                    value
                        .as_object()
                        .and_then(|map| map.get(field.name().as_str()))
                        .is_none_or(serde_json::Value::is_null)
                })
        })
        .map(|field| field.name().as_str())
        .collect()
}

pub(crate) fn vector_log_events_to_json_values(
    events: &[Event],
) -> Result<Vec<serde_json::Value>, serde_json::Error> {
    events
        .iter()
        .filter_map(Event::maybe_as_log)
        .map(serde_json::to_value)
        .collect()
}

/// Build an Arrow `RecordBatch` from a slice of events using the provided schema.
pub(crate) fn build_record_batch(
    schema: SchemaRef,
    values: &[serde_json::Value],
) -> Result<RecordBatch, ArrowEncodingError> {
    if values.is_empty() {
        return Err(ArrowEncodingError::NoEvents);
    }

    let missing = find_null_non_nullable_fields(&schema, values);
    if !missing.is_empty() {
        let error: vector_common::Error = Box::new(ArrowEncodingError::NullConstraint {
            field_name: missing.join(", "),
        });
        vector_common::internal_event::emit(crate::internal_events::EncoderNullConstraintError {
            error: &error,
        });
        return Err(ArrowEncodingError::NullConstraint {
            field_name: missing.join(", "),
        });
    }

    let mut decoder = ReaderBuilder::new(schema)
        .with_decoder_factory(Arc::new(IpAddressDecoderFactory))
        .build_decoder()
        .inspect_err(|e| {
            vector_common::internal_event::emit(crate::internal_events::EncoderRecordBatchError {
                error: e,
                error_code: "arrow_record_batch_creation",
            });
        })
        .context(RecordBatchCreationSnafu)?;

    decoder
        .serialize(values)
        .inspect_err(|e| {
            vector_common::internal_event::emit(crate::internal_events::EncoderRecordBatchError {
                error: e,
                error_code: "arrow_json_decode",
            });
        })
        .context(ArrowJsonDecodeSnafu)?;

    decoder
        .flush()
        .inspect_err(|e| {
            vector_common::internal_event::emit(crate::internal_events::EncoderRecordBatchError {
                error: e,
                error_code: "arrow_json_decode",
            });
        })
        .context(ArrowJsonDecodeSnafu)?
        .ok_or(ArrowEncodingError::NoEvents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::{
        array::{Array, AsArray},
        datatypes::TimeUnit,
        ipc::reader::StreamReader,
    };
    use chrono::Utc;
    use std::io::Cursor;
    use vector_core::event::{LogEvent, Value};
    use vrl::event_path;

    /// Helper to encode events and return the decoded `RecordBatch`
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Keep the existing owned-argument API during the lint rollout."
    )]
    fn encode_and_decode(
        events: Vec<Event>,
        schema: SchemaRef,
    ) -> Result<RecordBatch, Box<dyn std::error::Error>> {
        let bytes = encode_events_to_arrow_ipc_stream(&events, schema)?;
        let cursor = Cursor::new(bytes);
        let mut reader = StreamReader::try_new(cursor, None)?;
        Ok(reader.next().unwrap()?)
    }

    /// Create a simple event from key-value pairs
    fn create_event<V>(fields: Vec<(&str, V)>) -> Event
    where
        V: Into<Value>,
    {
        let mut log = LogEvent::default();
        for (key, value) in fields {
            log.insert(&vrl::path::parse_target_path(key).unwrap(), value.into());
        }
        Event::Log(log)
    }

    mod ip_address {
        use super::*;
        use std::collections::HashMap;

        fn ip_field(name: &str, data_type: DataType) -> Field {
            Field::new(name, data_type, true).with_metadata(HashMap::from([(
                IP_ADDRESS_FIELD_METADATA_KEY.to_string(),
                "true".to_string(),
            )]))
        }

        #[test]
        fn test_encode_ip_addresses_as_16_bytes() {
            let schema = SchemaRef::new(Schema::new(vec![ip_field(
                "ip",
                DataType::FixedSizeBinary(16),
            )]));
            // "2001:db8:abcd::1" is exactly 16 characters long; it must still be parsed.
            let events = vec![
                create_event(vec![("ip", "2001:db8:abcd::1")]),
                create_event(vec![("ip", "1.2.3.4")]),
                Event::Log(LogEvent::default()),
            ];

            let batch = encode_and_decode(events, schema).unwrap();
            let column = batch.column(0).as_fixed_size_binary();
            let expected_v6: std::net::Ipv6Addr = "2001:db8:abcd::1".parse().unwrap();
            let expected_v4: std::net::Ipv6Addr = "::ffff:1.2.3.4".parse().unwrap();
            assert_eq!(column.value(0), expected_v6.octets());
            assert_eq!(column.value(1), expected_v4.octets());
            assert!(column.is_null(2));
        }

        #[test]
        fn test_encode_ip_addresses_in_list() {
            let item = Arc::new(ip_field("item", DataType::FixedSizeBinary(16)));
            let schema = SchemaRef::new(Schema::new(vec![Field::new(
                "ips",
                DataType::List(item),
                true,
            )]));
            let events = vec![create_event(vec![(
                "ips",
                Value::Array(vec!["::1".into(), "10.0.0.1".into()]),
            )])];

            let batch = encode_and_decode(events, schema).unwrap();
            let list = batch.column(0).as_list::<i32>();
            let values = list.value(0);
            let values = values.as_fixed_size_binary();
            let loopback: std::net::Ipv6Addr = "::1".parse().unwrap();
            assert_eq!(values.value(0), loopback.octets());
            assert_eq!(
                values.value(1),
                "10.0.0.1"
                    .parse::<std::net::Ipv4Addr>()
                    .unwrap()
                    .to_ipv6_mapped()
                    .octets()
            );
        }

        #[test]
        fn test_encode_ip_address_map_keys() {
            let entries = Field::new(
                "entries",
                DataType::Struct(Fields::from(vec![
                    ip_field("keys", DataType::FixedSizeBinary(16)).with_nullable(false),
                    Field::new("values", DataType::Utf8, true),
                ])),
                false,
            );
            let schema = SchemaRef::new(Schema::new(vec![Field::new(
                "m",
                DataType::Map(Arc::new(entries), false),
                true,
            )]));
            let mut log = LogEvent::default();
            log.insert(event_path!("m", "::1"), "loopback");
            let events = vec![Event::Log(log)];

            let batch = encode_and_decode(events, schema).unwrap();
            let map = batch.column(0).as_map();
            let keys = map.keys().as_fixed_size_binary();
            let loopback: std::net::Ipv6Addr = "::1".parse().unwrap();
            assert_eq!(keys.value(0), loopback.octets());
            assert_eq!(map.values().as_string::<i32>().value(0), "loopback");
        }

        #[test]
        fn test_encode_invalid_ip_address_fails() {
            let schema = SchemaRef::new(Schema::new(vec![ip_field(
                "ip",
                DataType::FixedSizeBinary(16),
            )]));
            let events = vec![create_event(vec![("ip", "not-an-ip")])];

            let error = encode_events_to_arrow_ipc_stream(&events, schema).unwrap_err();
            assert!(
                error.to_string().contains("invalid IP address 'not-an-ip'"),
                "unexpected error: {error}"
            );
        }

        #[test]
        fn test_ip_address_marker_requires_fixed_size_binary() {
            let schema = SchemaRef::new(Schema::new(vec![ip_field("ip", DataType::Utf8)]));
            let events = vec![create_event(vec![("ip", "::1")])];

            assert!(encode_events_to_arrow_ipc_stream(&events, schema).is_err());
        }
    }

    mod comprehensive {
        use super::*;

        #[test]
        // https://github.com/vectordotdev/vector/issues/23659
        #[allow(
            clippy::too_many_lines,
            reason = "Keep this codec mapping together during the lint rollout."
        )]
        fn test_encode_all_types() {
            use arrow::datatypes::{
                Decimal128Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
                Int64Type, TimestampMillisecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
            };
            use vrl::value::ObjectMap;

            let now = Utc::now();

            // Create a struct (tuple) value with unnamed fields
            let mut tuple_value = ObjectMap::new();
            tuple_value.insert("f0".into(), Value::Bytes("nested_str".into()));
            tuple_value.insert("f1".into(), Value::Integer(999));

            // Create a named struct (named tuple) value
            let mut named_tuple_value = ObjectMap::new();
            named_tuple_value.insert("category".into(), Value::Bytes("test_category".into()));
            named_tuple_value.insert("tag".into(), Value::Bytes("test_tag".into()));

            // Create a list value
            let list_value = Value::Array(vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
            ]);

            // Create a map value
            let mut map_value = ObjectMap::new();
            map_value.insert("key1".into(), Value::Integer(100));
            map_value.insert("key2".into(), Value::Integer(200));

            let mut log = LogEvent::default();
            // Primitive types
            log.insert(event_path!("string_field"), "test");
            log.insert(event_path!("int8_field"), 127);
            log.insert(event_path!("int16_field"), 32000);
            log.insert(event_path!("int32_field"), 1_000_000);
            log.insert(event_path!("int64_field"), 42);
            log.insert(event_path!("uint8_field"), 255);
            log.insert(event_path!("uint16_field"), 65535);
            log.insert(event_path!("uint32_field"), 4_000_000);
            log.insert(event_path!("uint64_field"), 9_000_000_000_i64);
            log.insert(event_path!("float32_field"), 3.15);
            log.insert(event_path!("float64_field"), 3.15);
            log.insert(event_path!("bool_field"), true);
            log.insert(event_path!("timestamp_field"), now);
            log.insert(event_path!("decimal_field"), 99.99);
            // Complex types
            log.insert(event_path!("list_field"), list_value);
            log.insert(event_path!("struct_field"), Value::Object(tuple_value));
            log.insert(
                event_path!("named_struct_field"),
                Value::Object(named_tuple_value),
            );
            log.insert(event_path!("map_field"), Value::Object(map_value));

            let events = vec![Event::Log(log)];

            // Build schema with all supported types
            let struct_fields = arrow::datatypes::Fields::from(vec![
                Field::new("f0", DataType::Utf8, true),
                Field::new("f1", DataType::Int64, true),
            ]);

            let named_struct_fields = arrow::datatypes::Fields::from(vec![
                Field::new("category", DataType::Utf8, true),
                Field::new("tag", DataType::Utf8, true),
            ]);

            let map_entries = Field::new(
                "entries",
                DataType::Struct(arrow::datatypes::Fields::from(vec![
                    Field::new("keys", DataType::Utf8, false),
                    Field::new("values", DataType::Int64, true),
                ])),
                false,
            );

            let schema = Schema::new(vec![
                Field::new("string_field", DataType::Utf8, true),
                Field::new("int8_field", DataType::Int8, true),
                Field::new("int16_field", DataType::Int16, true),
                Field::new("int32_field", DataType::Int32, true),
                Field::new("int64_field", DataType::Int64, true),
                Field::new("uint8_field", DataType::UInt8, true),
                Field::new("uint16_field", DataType::UInt16, true),
                Field::new("uint32_field", DataType::UInt32, true),
                Field::new("uint64_field", DataType::UInt64, true),
                Field::new("float32_field", DataType::Float32, true),
                Field::new("float64_field", DataType::Float64, true),
                Field::new("bool_field", DataType::Boolean, true),
                Field::new(
                    "timestamp_field",
                    DataType::Timestamp(TimeUnit::Millisecond, None),
                    true,
                ),
                Field::new("decimal_field", DataType::Decimal128(10, 2), true),
                Field::new(
                    "list_field",
                    DataType::List(Field::new("item", DataType::Int64, true).into()),
                    true,
                ),
                Field::new("struct_field", DataType::Struct(struct_fields), true),
                Field::new(
                    "named_struct_field",
                    DataType::Struct(named_struct_fields),
                    true,
                ),
                Field::new("map_field", DataType::Map(map_entries.into(), false), true),
            ])
            .into();

            let batch = encode_and_decode(events, schema).expect("Failed to encode");

            assert_eq!(batch.num_rows(), 1);
            assert_eq!(batch.num_columns(), 18);

            // Verify all primitive types
            assert_eq!(batch.column(0).as_string::<i32>().value(0), "test");
            assert_eq!(batch.column(1).as_primitive::<Int8Type>().value(0), 127);
            assert_eq!(batch.column(2).as_primitive::<Int16Type>().value(0), 32000);
            assert_eq!(
                batch.column(3).as_primitive::<Int32Type>().value(0),
                1_000_000
            );
            assert_eq!(batch.column(4).as_primitive::<Int64Type>().value(0), 42);
            assert_eq!(batch.column(5).as_primitive::<UInt8Type>().value(0), 255);
            assert_eq!(batch.column(6).as_primitive::<UInt16Type>().value(0), 65535);
            assert_eq!(
                batch.column(7).as_primitive::<UInt32Type>().value(0),
                4_000_000
            );
            assert_eq!(
                batch.column(8).as_primitive::<UInt64Type>().value(0),
                9_000_000_000
            );
            assert!((batch.column(9).as_primitive::<Float32Type>().value(0) - 3.15).abs() < 0.001);
            assert!((batch.column(10).as_primitive::<Float64Type>().value(0) - 3.15).abs() < 0.001);
            assert!(batch.column(11).as_boolean().value(0));
            assert_eq!(
                batch
                    .column(12)
                    .as_primitive::<TimestampMillisecondType>()
                    .value(0),
                now.timestamp_millis()
            );
            assert_eq!(
                batch.column(13).as_primitive::<Decimal128Type>().value(0),
                9999
            );

            let list_array = batch.column(14).as_list::<i32>();
            assert!(!list_array.is_null(0));
            let list_values = list_array.value(0);
            assert_eq!(list_values.len(), 3);
            let int_array = list_values.as_primitive::<Int64Type>();
            assert_eq!(int_array.value(0), 1);
            assert_eq!(int_array.value(1), 2);
            assert_eq!(int_array.value(2), 3);

            // Verify struct field (unnamed)
            let struct_array = batch.column(15).as_struct();
            assert!(!struct_array.is_null(0));
            assert_eq!(
                struct_array.column(0).as_string::<i32>().value(0),
                "nested_str"
            );
            assert_eq!(
                struct_array.column(1).as_primitive::<Int64Type>().value(0),
                999
            );

            // Verify named struct field (named tuple)
            let named_struct_array = batch.column(16).as_struct();
            assert!(!named_struct_array.is_null(0));
            assert_eq!(
                named_struct_array.column(0).as_string::<i32>().value(0),
                "test_category"
            );
            assert_eq!(
                named_struct_array.column(1).as_string::<i32>().value(0),
                "test_tag"
            );

            // Verify map field
            let map_array = batch.column(17).as_map();
            assert!(!map_array.is_null(0));
            let map_value = map_array.value(0);
            assert_eq!(map_value.len(), 2);
        }
    }

    mod error_handling {
        use super::*;

        #[test]
        fn test_encode_empty_events() {
            let schema = Schema::new(vec![Field::new("message", DataType::Utf8, true)]).into();
            let events: Vec<Event> = vec![];
            let result = encode_events_to_arrow_ipc_stream(&events, schema);
            assert!(matches!(result.unwrap_err(), ArrowEncodingError::NoEvents));
        }

        #[test]
        fn test_missing_non_nullable_field_errors() {
            let events = vec![create_event(vec![("other_field", "value")])];

            let schema = Schema::new(vec![Field::new(
                "required_field",
                DataType::Utf8,
                false, // non-nullable
            )])
            .into();

            let result = encode_events_to_arrow_ipc_stream(&events, schema);
            assert!(result.is_err());
        }
    }

    mod temporal_types {
        use super::*;
        use arrow::datatypes::{
            TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
            TimestampSecondType,
        };

        #[test]
        fn test_encode_timestamp_precisions() {
            let now = Utc::now();
            let mut log = LogEvent::default();
            log.insert(event_path!("ts_second"), now);
            log.insert(event_path!("ts_milli"), now);
            log.insert(event_path!("ts_micro"), now);
            log.insert(event_path!("ts_nano"), now);

            let events = vec![Event::Log(log)];

            let schema = Schema::new(vec![
                Field::new(
                    "ts_second",
                    DataType::Timestamp(TimeUnit::Second, None),
                    true,
                ),
                Field::new(
                    "ts_milli",
                    DataType::Timestamp(TimeUnit::Millisecond, None),
                    true,
                ),
                Field::new(
                    "ts_micro",
                    DataType::Timestamp(TimeUnit::Microsecond, None),
                    true,
                ),
                Field::new(
                    "ts_nano",
                    DataType::Timestamp(TimeUnit::Nanosecond, None),
                    true,
                ),
            ])
            .into();

            let batch = encode_and_decode(events, schema).unwrap();

            assert_eq!(batch.num_rows(), 1);
            assert_eq!(batch.num_columns(), 4);

            let ts_second = batch.column(0).as_primitive::<TimestampSecondType>();
            assert!(!ts_second.is_null(0));
            assert_eq!(ts_second.value(0), now.timestamp());

            let ts_milli = batch.column(1).as_primitive::<TimestampMillisecondType>();
            assert!(!ts_milli.is_null(0));
            assert_eq!(ts_milli.value(0), now.timestamp_millis());

            let ts_micro = batch.column(2).as_primitive::<TimestampMicrosecondType>();
            assert!(!ts_micro.is_null(0));
            assert_eq!(ts_micro.value(0), now.timestamp_micros());

            let ts_nano = batch.column(3).as_primitive::<TimestampNanosecondType>();
            assert!(!ts_nano.is_null(0));
            assert_eq!(ts_nano.value(0), now.timestamp_nanos_opt().unwrap());
        }

        #[test]
        fn test_encode_mixed_timestamp_string_native_and_integer() {
            let now = Utc::now();

            let mut log1 = LogEvent::default();
            log1.insert(event_path!("ts"), "2025-10-22T10:18:44.256Z"); // RFC3339 String

            let mut log2 = LogEvent::default();
            log2.insert(event_path!("ts"), now); // Native Timestamp

            let mut log3 = LogEvent::default();
            log3.insert(event_path!("ts"), 1_729_594_724_256_000_000_i64); // Integer (nanoseconds)

            let events = vec![Event::Log(log1), Event::Log(log2), Event::Log(log3)];

            let schema = Schema::new(vec![Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Nanosecond, Some("+00:00".into())),
                true,
            )])
            .into();

            let batch = encode_and_decode(events, schema).unwrap();

            assert_eq!(batch.num_rows(), 3);

            let ts_array = batch.column(0).as_primitive::<TimestampNanosecondType>();

            // All three should be non-null
            assert!(!ts_array.is_null(0));
            assert!(!ts_array.is_null(1));
            assert!(!ts_array.is_null(2));

            // First one should match the parsed RFC3339 string
            let expected = chrono::DateTime::parse_from_rfc3339("2025-10-22T10:18:44.256Z")
                .unwrap()
                .timestamp_nanos_opt()
                .unwrap();
            assert_eq!(ts_array.value(0), expected);

            // Second one should match the native timestamp
            assert_eq!(ts_array.value(1), now.timestamp_nanos_opt().unwrap());

            // Third one should match the integer
            assert_eq!(ts_array.value(2), 1_729_594_724_256_000_000_i64);
        }
    }

    mod config_tests {
        use super::*;
        use tokio_util::codec::Encoder;

        #[test]
        fn test_config_allow_nullable_fields_overrides_schema() {
            let mut log1 = LogEvent::default();
            log1.insert(event_path!("strict_field"), 42);
            let log2 = LogEvent::default();
            let events = vec![Event::Log(log1), Event::Log(log2)];

            let schema = Schema::new(vec![Field::new("strict_field", DataType::Int64, false)]);

            let mut config = ArrowStreamSerializerConfig::new(schema);
            config.allow_nullable_fields = true;

            let mut serializer =
                ArrowStreamSerializer::new(config).expect("Failed to create serializer");

            let mut buffer = BytesMut::new();
            serializer
                .encode(events, &mut buffer)
                .expect("Encoding should succeed when allow_nullable_fields is true");

            let cursor = Cursor::new(buffer);
            let mut reader = StreamReader::try_new(cursor, None).expect("Failed to create reader");
            let batch = reader.next().unwrap().expect("Failed to read batch");

            assert_eq!(batch.num_rows(), 2);

            let binding = batch.schema();
            let output_field = binding.field(0);
            assert!(
                output_field.is_nullable(),
                "The output schema field should have been transformed to nullable=true"
            );

            let array = batch
                .column(0)
                .as_primitive::<arrow::datatypes::Int64Type>();

            assert_eq!(array.value(0), 42);
            assert!(!array.is_null(0));
            assert!(
                array.is_null(1),
                "The missing value should be encoded as null"
            );
        }

        #[test]
        fn test_make_field_nullable_with_nested_types() {
            let inner_struct_field = Field::new("nested_field", DataType::Int64, false);
            let inner_struct =
                DataType::Struct(arrow::datatypes::Fields::from(vec![inner_struct_field]));
            let list_field = Field::new("item", inner_struct, false);
            let list_type = DataType::List(list_field.into());
            let outer_field = Field::new("inner_list", list_type, false);
            let outer_struct = DataType::Struct(arrow::datatypes::Fields::from(vec![outer_field]));

            let original_field = Field::new("root", outer_struct, false);
            let nullable_field = make_field_nullable(&original_field).unwrap();

            assert!(
                nullable_field.is_nullable(),
                "Root field should be nullable"
            );

            if let DataType::Struct(root_fields) = nullable_field.data_type() {
                let inner_list_field = &root_fields[0];
                assert!(inner_list_field.is_nullable());

                if let DataType::List(list_item_field) = inner_list_field.data_type() {
                    assert!(list_item_field.is_nullable());

                    if let DataType::Struct(inner_struct_fields) = list_item_field.data_type() {
                        let nested_field = &inner_struct_fields[0];
                        assert!(nested_field.is_nullable());
                    } else {
                        panic!("Expected Struct type for list items");
                    }
                } else {
                    panic!("Expected List type for inner_list");
                }
            } else {
                panic!("Expected Struct type for root field");
            }
        }

        #[test]
        fn test_make_field_nullable_with_map_type() {
            let key_field = Field::new("key", DataType::Utf8, false);
            let value_field = Field::new("value", DataType::Int64, false);
            let entries_struct =
                DataType::Struct(arrow::datatypes::Fields::from(vec![key_field, value_field]));
            let entries_field = Field::new("entries", entries_struct, false);
            let map_type = DataType::Map(entries_field.into(), false);

            let original_field = Field::new("my_map", map_type, false);
            let nullable_field = make_field_nullable(&original_field).unwrap();

            assert!(
                nullable_field.is_nullable(),
                "Root map field should be nullable"
            );

            if let DataType::Map(entries_field, _sorted) = nullable_field.data_type() {
                assert!(
                    !entries_field.is_nullable(),
                    "Map entries field should be non-nullable"
                );

                if let DataType::Struct(struct_fields) = entries_field.data_type() {
                    let key_field = &struct_fields[0];
                    let value_field = &struct_fields[1];
                    assert!(
                        !key_field.is_nullable(),
                        "Map key field should be non-nullable"
                    );
                    assert!(
                        value_field.is_nullable(),
                        "Map value field should be nullable"
                    );
                } else {
                    panic!("Expected Struct type for map entries");
                }
            } else {
                panic!("Expected Map type for my_map field");
            }
        }
    }

    mod null_non_nullable {
        use super::*;

        #[test]
        fn test_missing_non_nullable_field_error_names_fields() {
            let schema: SchemaRef = Schema::new(vec![
                Field::new("required_field", DataType::Utf8, false),
                Field::new("optional_field", DataType::Utf8, true),
            ])
            .into();

            // Event is missing "required_field" entirely
            let event = create_event(vec![("optional_field", "hello")]);

            let result = encode_events_to_arrow_ipc_stream(&[event], schema);
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("required_field"),
                "Error should name the missing field, got: {err}"
            );
            assert!(
                !err.contains("optional_field"),
                "Error should not name nullable fields, got: {err}"
            );
        }

        #[test]
        fn test_null_value_in_non_nullable_field_error_names_fields() {
            let schema: SchemaRef = Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("name", DataType::Utf8, false),
            ])
            .into();

            // Event has "id" but "name" is null
            let event = create_event(vec![("id", Value::Integer(1))]);

            let result = encode_events_to_arrow_ipc_stream(&[event], schema);
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("name"),
                "Error should name the null field, got: {err}"
            );
        }

        #[test]
        fn test_find_null_non_nullable_fields_returns_empty_when_all_present() {
            let schema = Schema::new(vec![
                Field::new("a", DataType::Utf8, false),
                Field::new("b", DataType::Int64, false),
            ]);

            let event = create_event(vec![
                ("a", Value::Bytes("val".into())),
                ("b", Value::Integer(42)),
            ]);
            let missing = find_null_non_nullable_fields(
                &schema,
                &vector_log_events_to_json_values(&[event]).unwrap(),
            );
            assert!(
                missing.is_empty(),
                "Expected no missing fields, got: {missing:?}"
            );
        }

        #[test]
        fn test_find_null_non_nullable_fields_detects_explicit_null() {
            let schema = Schema::new(vec![Field::new("a", DataType::Utf8, false)]);

            let event = create_event(vec![("a", Value::Null)]);
            let missing = find_null_non_nullable_fields(
                &schema,
                &vector_log_events_to_json_values(&[event]).unwrap(),
            );
            assert_eq!(missing, vec!["a"]);
        }
    }
}
