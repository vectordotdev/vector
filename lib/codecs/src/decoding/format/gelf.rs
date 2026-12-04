use std::collections::HashMap;
use std::str::FromStr;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use derivative::Derivative;
use lookup::{event_path, owned_value_path};
use serde::{Deserialize, Serialize};
use serde_with::{TimestampSecondsWithFrac, serde_as};
use smallvec::{SmallVec, smallvec};
use vector_config::configurable_component;
use vector_core::{
    config::{DataType, LogNamespace, log_schema},
    event::{Event, LogEvent},
    schema,
};
use vrl::value::{Kind, Value, kind::Collection};

use super::{Deserializer, default_lossy};
use crate::{
    VALID_FIELD_REGEX,
    decoding::framing::ChunkedGelfDecompression,
    gelf::GELF_TARGET_PATHS,
    gelf_fields::{
        FACILITY, FILE, FULL_MESSAGE, GELF_VERSION, HOST, LEVEL, LINE, SHORT_MESSAGE, TIMESTAMP,
        VERSION,
    },
};

// On GELF decoding behavior:
//   Graylog has a relaxed decoding. They are much more lenient than the spec would
//   suggest. We've elected to take a more strict approach to maintain backwards compatibility
//   in the event that we need to change the behavior to be more relaxed, so that prior versions
//   of vector will still work with the new relaxed decoding.
//
//   Additionally, Graylog's own GELF Output produces GELF messages with any field names present
//   in the sending Stream, exceeding the specified field name character set.

/// Config used to build a `GelfDeserializer`.
#[configurable_component]
#[derive(Debug, Clone, Default)]
pub struct GelfDeserializerConfig {
    /// GELF-specific decoding options.
    #[serde(default, skip_serializing_if = "vector_core::serde::is_default")]
    pub gelf: GelfDeserializerOptions,
}

/// Configures the decoding validation mode.
#[configurable_component]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ValidationMode {
    /// Uses strict validation that closely follows the GELF spec.
    #[default]
    Strict,

    /// Uses more relaxed validation that skips strict GELF specification checks.
    ///
    /// This mode does not treat specification violations as errors, allowing the decoder
    /// to accept messages from sources that don't strictly follow the GELF spec.
    /// Spec'd numeric fields (`level`, `line`, `timestamp`) sent as JSON strings with
    /// numeric values (e.g. `"level": "6"`) are coerced to numbers, like the Graylog server.
    /// Duplicate JSON keys are accepted, the last value winning.
    Relaxed,
}

/// Configures the decompression of compressed frames in the GELF decoder.
///
/// Has no effect with the `chunked_gelf` framing: there, decompression is controlled by
/// `framing.chunked_gelf.decompression` alone.
#[configurable_component]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GelfDecompressionMode {
    /// Detect compression from the magic bytes and decompress before parsing.
    #[default]
    Auto,
    /// Do not decompress; compressed messages are rejected as invalid JSON.
    None,
}

impl GelfDeserializerConfig {
    /// Creates a new `GelfDeserializerConfig`.
    #[must_use]
    pub fn new(options: GelfDeserializerOptions) -> Self {
        Self { gelf: options }
    }

    /// Build the `GelfDeserializer` from this configuration.
    #[must_use]
    pub fn build(&self) -> GelfDeserializer {
        GelfDeserializer {
            lossy: self.gelf.lossy,
            validation: self.gelf.validation,
            decompression: self.gelf.decompression,
        }
    }

    /// Return the type of event built by this deserializer.
    #[must_use]
    pub fn output_type(&self) -> DataType {
        DataType::Log
    }

    /// The schema produced by the deserializer.
    #[must_use]
    pub fn schema_definition(&self, log_namespace: LogNamespace) -> schema::Definition {
        schema::Definition::new_with_default_metadata(
            Kind::object(Collection::empty()),
            [log_namespace],
        )
        .with_event_field(&owned_value_path!(VERSION), Kind::bytes(), None)
        .with_event_field(&owned_value_path!(HOST), Kind::bytes(), None)
        .with_event_field(&owned_value_path!(SHORT_MESSAGE), Kind::bytes(), None)
        .optional_field(&owned_value_path!(FULL_MESSAGE), Kind::bytes(), None)
        .optional_field(&owned_value_path!(TIMESTAMP), Kind::timestamp(), None)
        .optional_field(&owned_value_path!(LEVEL), Kind::integer(), None)
        .optional_field(&owned_value_path!(FACILITY), Kind::bytes(), None)
        .optional_field(&owned_value_path!(LINE), Kind::integer(), None)
        .optional_field(&owned_value_path!(FILE), Kind::bytes(), None)
        // Every field with an underscore (_) prefix will be treated as an additional field.
        // Allowed characters in field names are any word character (letter, number, underscore), dashes and dots.
        // Libraries SHOULD not allow to send id as additional field ( _id). Graylog server nodes omit this field automatically.
        .unknown_fields(Kind::bytes().or_integer().or_float())
    }
}

/// GELF-specific decoding options.
#[configurable_component]
#[derive(Debug, Clone, PartialEq, Eq, Derivative)]
#[derivative(Default)]
pub struct GelfDeserializerOptions {
    /// Determines whether to replace invalid UTF-8 sequences instead of failing.
    ///
    /// When true, invalid UTF-8 sequences are replaced with the [`U+FFFD REPLACEMENT CHARACTER`][U+FFFD].
    ///
    /// [U+FFFD]: https://en.wikipedia.org/wiki/Specials_(Unicode_block)#Replacement_character
    #[serde(
        default = "default_lossy",
        skip_serializing_if = "vector_core::serde::is_default"
    )]
    #[derivative(Default(value = "default_lossy()"))]
    pub lossy: bool,

    /// Configures the decoding validation mode.
    #[serde(default, skip_serializing_if = "vector_core::serde::is_default")]
    pub validation: ValidationMode,

    /// Configures the decompression of compressed frames on stream transports.
    ///
    /// Compressed frames are decompressed before parsing; set this to `None` to reject
    /// them. Does not apply with the `chunked_gelf` framing, which follows its own
    /// `framing.chunked_gelf.decompression` setting.
    #[serde(default, skip_serializing_if = "vector_core::serde::is_default")]
    pub decompression: GelfDecompressionMode,
}

/// Deserializer that builds an `Event` from a byte frame containing a GELF log message.
#[derive(Debug, Clone, Derivative)]
#[derivative(Default)]
pub struct GelfDeserializer {
    #[derivative(Default(value = "default_lossy()"))]
    lossy: bool,

    validation: ValidationMode,

    decompression: GelfDecompressionMode,
}

impl GelfDeserializer {
    /// Create a new `GelfDeserializer`.
    #[must_use]
    pub fn new(
        lossy: bool,
        validation: ValidationMode,
        decompression: GelfDecompressionMode,
    ) -> GelfDeserializer {
        GelfDeserializer {
            lossy,
            validation,
            decompression,
        }
    }

    /// Builds a `LogEvent` from the parsed `GelfMessage`.
    /// The logic follows strictly the documented GELF standard.
    fn message_to_event(&self, parsed: &GelfMessage) -> vector_common::Result<Event> {
        let mut log = LogEvent::from_str_legacy(parsed.short_message.clone());

        // GELF spec defines the version as 1.1 which has not changed since 2013
        if self.validation == ValidationMode::Strict && parsed.version != GELF_VERSION {
            return Err(
                format!("{VERSION} does not match GELF spec version ({GELF_VERSION})").into(),
            );
        }

        log.insert(&GELF_TARGET_PATHS.version, parsed.version.clone());
        log.insert(&GELF_TARGET_PATHS.host, parsed.host.clone());

        if let Some(full_message) = &parsed.full_message {
            log.insert(&GELF_TARGET_PATHS.full_message, full_message.clone());
        }

        if let Some(timestamp_key) = log_schema().timestamp_key_target_path() {
            if let Some(timestamp) = parsed.timestamp {
                log.insert(timestamp_key, timestamp);
                // per GELF spec- add timestamp if not provided
            } else {
                log.insert(timestamp_key, Utc::now());
            }
        }

        if let Some(level) = parsed.level {
            log.insert(&GELF_TARGET_PATHS.level, level);
        }
        if let Some(facility) = &parsed.facility {
            log.insert(&GELF_TARGET_PATHS.facility, facility.clone());
        }
        if let Some(line) = parsed.line {
            log.insert(
                &GELF_TARGET_PATHS.line,
                Value::Float(ordered_float::NotNan::new(line).expect("JSON doesn't allow NaNs")),
            );
        }
        if let Some(file) = &parsed.file {
            log.insert(&GELF_TARGET_PATHS.file, file.clone());
        }

        if let Some(add) = &parsed.additional_fields {
            for (key, val) in add {
                // per GELF spec, filter out _id
                if key == "_id" {
                    continue;
                }
                // per GELF spec, Additional field names must be prefixed with an underscore
                if self.validation == ValidationMode::Strict && !key.starts_with('_') {
                    return Err(format!(
                        "'{key}' field is invalid. \
                                       Additional field names must be prefixed with an underscore."
                    )
                    .into());
                }
                // per GELF spec, Additional field names must be characters dashes or dots
                if self.validation == ValidationMode::Strict && !VALID_FIELD_REGEX.is_match(key) {
                    return Err(format!(
                        "'{key}' field contains invalid characters. Field names may \
                                       contain only letters, numbers, underscores, dashes and dots."
                    )
                    .into());
                }

                // per GELF spec, Additional field values must be either strings or numbers
                if self.validation != ValidationMode::Strict || val.is_string() || val.is_number() {
                    let vector_val: Value = val.into();
                    log.insert(event_path!(key.as_str()), vector_val);
                } else {
                    let type_ = match val {
                        serde_json::Value::Null => "null",
                        serde_json::Value::Bool(_) => "boolean",
                        serde_json::Value::Number(_) => "number",
                        serde_json::Value::String(_) => "string",
                        serde_json::Value::Array(_) => "array",
                        serde_json::Value::Object(_) => "object",
                    };
                    return Err(format!("The value type for field {key} is an invalid type ({type_}). Additional field values \
                                       should be either strings or numbers.").into());
                }
            }
        }
        Ok(Event::Log(log))
    }
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug)]
struct GelfMessage {
    version: String,
    host: String,
    short_message: String,
    full_message: Option<String>,
    #[serde_as(as = "Option<TimestampSecondsWithFrac<f64>>")]
    timestamp: Option<DateTime<Utc>>,
    level: Option<u8>,
    facility: Option<String>,
    line: Option<f64>,
    file: Option<String>,
    #[serde(flatten)]
    additional_fields: Option<HashMap<String, serde_json::Value>>,
}

impl GelfMessage {
    fn from_frame(
        buffer: &[u8],
        lossy: bool,
        validation: ValidationMode,
    ) -> Result<Self, serde_json::Error> {
        let direct: Result<Self, _> = deserialize_json(buffer, lossy);
        if validation == ValidationMode::Strict {
            return direct;
        }
        direct.or_else(|_| {
            let mut value: serde_json::Value = deserialize_json(buffer, lossy)?;
            if let serde_json::Value::Object(fields) = &mut value {
                coerce_numeric_string_fields(fields);
            }
            serde_json::from_value(value)
        })
    }
}

fn deserialize_json<T: serde::de::DeserializeOwned>(
    buffer: &[u8],
    lossy: bool,
) -> Result<T, serde_json::Error> {
    if lossy {
        serde_json::from_str(&String::from_utf8_lossy(buffer))
    } else {
        serde_json::from_slice(buffer)
    }
}

/// Only the spec'd numeric fields, as the Graylog server does; additional fields are
/// left untouched.
fn coerce_numeric_string_fields(fields: &mut serde_json::Map<String, serde_json::Value>) {
    for field in [LEVEL, LINE, TIMESTAMP] {
        if let Some(serde_json::Value::String(value)) = fields.get(field)
            && let Ok(number) = serde_json::Number::from_str(value)
        {
            fields.insert(field.to_owned(), serde_json::Value::Number(number));
        }
    }
}

impl Deserializer for GelfDeserializer {
    fn parse(
        &self,
        bytes: Bytes,
        _log_namespace: LogNamespace,
    ) -> vector_common::Result<SmallVec<[Event; 1]>> {
        // Stream transports deliver compressed GELF frames as-is (datagram transports
        // decompress in the `chunked_gelf` framing), so decompress them here before
        // JSON parsing, honoring the `decompression` option. No-op for uncompressed JSON.
        let bytes = match self.decompression {
            GelfDecompressionMode::None => bytes,
            GelfDecompressionMode::Auto => match ChunkedGelfDecompression::from_magic(&bytes) {
                ChunkedGelfDecompression::None => bytes,
                compression => compression
                    .decompress(bytes)
                    .map_err(|error| format!("failed decompressing GELF message: {error}"))?,
            },
        };

        let parsed = GelfMessage::from_frame(&bytes, self.lossy, self.validation)?;
        let event = self.message_to_event(&parsed)?;

        Ok(smallvec![event])
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use lookup::event_path;
    use serde_json::json;
    use similar_asserts::assert_eq;
    use smallvec::SmallVec;
    use vector_core::{config::log_schema, event::Event};
    use vrl::value::Value;

    use super::*;

    fn deserialize_gelf_input(
        input: &serde_json::Value,
        options: GelfDeserializerOptions,
    ) -> vector_common::Result<SmallVec<[Event; 1]>> {
        let config = GelfDeserializerConfig::new(options);
        let deserializer = config.build();
        let buffer = Bytes::from(serde_json::to_vec(&input).unwrap());
        deserializer.parse(buffer, LogNamespace::Legacy)
    }

    /// Validates all the spec'd fields of GELF are deserialized correctly.
    #[test]
    fn gelf_deserialize_correctness() {
        let add_on_int_in = "_an.add-field_int";
        let add_on_str_in = "_an.add-field_str";

        let input = json!({
            VERSION: "1.1",
            HOST: "example.org",
            SHORT_MESSAGE: "A short message that helps you identify what is going on",
            FULL_MESSAGE: "Backtrace here\n\nmore stuff",
            TIMESTAMP: 1_385_053_862.307_2,
            LEVEL: 1,
            FACILITY: "foo",
            LINE: 42,
            FILE: "/tmp/bar",
            add_on_int_in: 2001.1002,
            add_on_str_in: "A Space Odyssey",
        });

        // Ensure that we can parse the gelf json successfully
        let events = deserialize_gelf_input(&input, GelfDeserializerOptions::default()).unwrap();
        assert_eq!(events.len(), 1);

        let log = events[0].as_log();

        assert_eq!(
            log.get(event_path!(VERSION)),
            Some(&Value::from_static_str("1.1"))
        );
        assert_eq!(
            log.get(event_path!(HOST)),
            Some(&Value::from_static_str("example.org"))
        );
        assert_eq!(
            log.get(log_schema().message_key_target_path().unwrap()),
            Some(&Value::from_static_str(
                "A short message that helps you identify what is going on"
            ))
        );
        assert_eq!(
            log.get(event_path!(FULL_MESSAGE)),
            Some(&Value::from_static_str("Backtrace here\n\nmore stuff"))
        );
        let dt = DateTime::from_timestamp(1_385_053_862, 307_200_000).expect("invalid timestamp");
        assert_eq!(log.get(event_path!(TIMESTAMP)), Some(&Value::Timestamp(dt)));
        assert_eq!(log.get(event_path!(LEVEL)), Some(&Value::Integer(1)));
        assert_eq!(
            log.get(event_path!(FACILITY)),
            Some(&Value::from_static_str("foo"))
        );
        assert_eq!(
            log.get(event_path!(LINE)),
            Some(&Value::Float(ordered_float::NotNan::new(42.0).unwrap()))
        );
        assert_eq!(
            log.get(event_path!(FILE)),
            Some(&Value::from_static_str("/tmp/bar"))
        );
        assert_eq!(
            log.get(event_path!(add_on_int_in)),
            Some(&Value::Float(
                ordered_float::NotNan::new(2001.1002).unwrap()
            ))
        );
        assert_eq!(
            log.get(event_path!(add_on_str_in)),
            Some(&Value::from_static_str("A Space Odyssey"))
        );
    }

    /// Validates deserialization succeeds for edge case inputs.
    #[test]
    fn gelf_deserializing_edge_cases() {
        // timestamp is set if omitted from input
        {
            let input = json!({
                HOST: "example.org",
                SHORT_MESSAGE: "foobar",
                VERSION: "1.1",
            });
            let events =
                deserialize_gelf_input(&input, GelfDeserializerOptions::default()).unwrap();
            assert_eq!(events.len(), 1);
            let log = events[0].as_log();
            assert!(log.contains(log_schema().message_key_target_path().unwrap()));
        }

        // filter out id
        {
            let input = json!({
                HOST: "example.org",
                SHORT_MESSAGE: "foobar",
                VERSION: "1.1",
                "_id": "S3creTz",
            });
            let events =
                deserialize_gelf_input(&input, GelfDeserializerOptions::default()).unwrap();
            assert_eq!(events.len(), 1);
            let log = events[0].as_log();
            assert!(!log.contains(event_path!("_id")));
        }
    }

    /// Validates the error conditions in deserialization
    #[test]
    fn gelf_deserializing_err() {
        fn validate_err(input: &serde_json::Value) {
            assert!(deserialize_gelf_input(input, GelfDeserializerOptions::default()).is_err());
        }
        //  invalid character in field name
        validate_err(&json!({
            HOST: "example.org",
            SHORT_MESSAGE: "foobar",
            VERSION: "1.1",
            "_bad%key": "raboof",
        }));

        //  not prefixed with underscore
        validate_err(&json!({
            HOST: "example.org",
            SHORT_MESSAGE: "foobar",
            VERSION: "1.1",
            "bad-key": "raboof",
        }));

        // missing short_message
        validate_err(&json!({
            HOST: "example.org",
            VERSION: "1.1",
        }));

        // host is not specified
        validate_err(&json!({
            SHORT_MESSAGE: "foobar",
            VERSION: "1.1",
        }));

        // host is not a string
        validate_err(&json!({
            HOST: 42,
            SHORT_MESSAGE: "foobar",
            VERSION: "1.1",
        }));

        //  level / line is string and not numeric
        validate_err(&json!({
            HOST: "example.org",
            VERSION: "1.1",
            SHORT_MESSAGE: "foobar",
            LEVEL: "baz",
        }));

        //  level is a numeric string, which only relaxed mode coerces
        validate_err(&json!({
            HOST: "example.org",
            VERSION: "1.1",
            SHORT_MESSAGE: "foobar",
            LEVEL: "6",
        }));
    }

    /// Validates the relaxed validation mode
    #[test]
    fn gelf_deserialize_relaxed() {
        let incorrect_extra_field = "incorrect^_extra_field";
        let input = json!({
            VERSION: "1.0",
            HOST: "example.org",
            SHORT_MESSAGE: "A short message that helps you identify what is going on",
            FULL_MESSAGE: "Backtrace here\n\nmore stuff",
            TIMESTAMP: 1_385_053_862.307_2,
            LEVEL: 1,
            FACILITY: "foo",
            LINE: 42,
            FILE: "/tmp/bar",
            incorrect_extra_field: null,
        });

        assert!(
            deserialize_gelf_input(
                &input,
                GelfDeserializerOptions {
                    validation: ValidationMode::Strict,
                    ..Default::default()
                }
            )
            .is_err()
        );

        let events = deserialize_gelf_input(
            &input,
            GelfDeserializerOptions {
                validation: ValidationMode::Relaxed,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(events.len(), 1);

        let log = events[0].as_log();

        assert_eq!(
            log.get(event_path!(VERSION)),
            Some(&Value::from_static_str("1.0"))
        );

        assert_eq!(
            log.get(event_path!(incorrect_extra_field)),
            Some(&Value::Null)
        );
    }

    fn compress_zlib(payload: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, payload).unwrap();
        encoder.finish().unwrap()
    }

    fn compress_gzip(payload: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, payload).unwrap();
        encoder.finish().unwrap()
    }

    /// Validates that gzip/zlib-compressed GELF frames are decompressed before parsing.
    #[test]
    fn gelf_deserialize_compressed() {
        let input = json!({
            VERSION: "1.1",
            HOST: "example.org",
            SHORT_MESSAGE: "foobar",
            LEVEL: 6,
        });
        let payload = serde_json::to_vec(&input).unwrap();

        let deserializer = GelfDeserializerConfig::default().build();
        for (compression, compressed) in [
            ("zlib", compress_zlib(&payload)),
            ("gzip", compress_gzip(&payload)),
        ] {
            let events = deserializer
                .parse(Bytes::from(compressed), LogNamespace::Legacy)
                .unwrap_or_else(|error| panic!("{compression} frame must decode: {error}"));
            assert_eq!(events.len(), 1);
            let log = events[0].as_log();
            assert_eq!(
                log.get(event_path!(VERSION)),
                Some(&Value::from_static_str("1.1"))
            );
            assert_eq!(
                log.get(log_schema().message_key_target_path().unwrap()),
                Some(&Value::from_static_str("foobar"))
            );
        }
    }

    /// Validates that a corrupt compressed frame surfaces a decompression error instead of a
    /// JSON parse error.
    #[test]
    fn gelf_deserialize_corrupt_compression_err() {
        // Valid zlib magic bytes (CMF/FLG) followed by a garbage body.
        let mut corrupt = vec![0x78, 0x9c];
        corrupt.extend_from_slice(b"not a zlib stream");

        let deserializer = GelfDeserializerConfig::default().build();
        let error = deserializer
            .parse(Bytes::from(corrupt), LogNamespace::Legacy)
            .expect_err("corrupt compressed frame must fail");
        assert!(
            error
                .to_string()
                .contains("failed decompressing GELF message"),
            "unexpected error: {error}"
        );
    }

    /// Validates that `decompression: None` keeps compressed frames rejected as invalid JSON.
    #[test]
    fn gelf_deserialize_compressed_disabled() {
        let input = json!({
            VERSION: "1.1",
            HOST: "example.org",
            SHORT_MESSAGE: "foobar",
        });
        let compressed = compress_zlib(&serde_json::to_vec(&input).unwrap());

        let deserializer = GelfDeserializerConfig::new(GelfDeserializerOptions {
            decompression: GelfDecompressionMode::None,
            ..Default::default()
        })
        .build();
        let error = deserializer
            .parse(Bytes::from(compressed), LogNamespace::Legacy)
            .expect_err("compressed frame must fail without decompression");
        assert!(
            error.to_string().contains("expected value"),
            "unexpected error: {error}"
        );
    }

    /// With `chunked_gelf` framing, its setting alone decides: `None` rejects, `Auto` accepts.
    #[test]
    fn gelf_chunked_framing_owns_decompression() {
        use crate::decoding::framing::{
            ChunkedGelfDecoderConfig, ChunkedGelfDecoderOptions, ChunkedGelfDecompressionConfig,
        };
        use crate::decoding::{DecodingConfig, FramingConfig};
        use tokio_util::codec::Decoder as _;

        let input = json!({
            VERSION: "1.1",
            HOST: "example.org",
            SHORT_MESSAGE: "foobar",
        });
        let compressed = compress_zlib(&serde_json::to_vec(&input).unwrap());

        for (framing, accepted) in [
            (ChunkedGelfDecompressionConfig::None, false),
            (ChunkedGelfDecompressionConfig::Auto, true),
        ] {
            let options = ChunkedGelfDecoderOptions {
                decompression: framing,
                ..Default::default()
            };
            let mut decoder = DecodingConfig::new(
                FramingConfig::ChunkedGelf(ChunkedGelfDecoderConfig {
                    chunked_gelf: options,
                }),
                GelfDeserializerConfig::default().into(),
                LogNamespace::Legacy,
            )
            .build()
            .unwrap();

            let result = decoder.decode_eof(&mut bytes::BytesMut::from(compressed.as_slice()));
            assert_eq!(
                result.ok().flatten().is_some(),
                accepted,
                "framing.chunked_gelf.decompression: {framing:?}"
            );
        }
    }

    /// Validates the relaxed validation mode coerces numeric strings for numeric fields.
    #[test]
    fn gelf_deserialize_relaxed_numeric_strings() {
        // level/line/timestamp are sent as JSON strings holding numeric values
        let input = json!({
            VERSION: "1.1",
            HOST: "example.org",
            SHORT_MESSAGE: "A short message that helps you identify what is going on",
            TIMESTAMP: "1385053862.3072",
            LEVEL: "6",
            LINE: "42.5",
            "_pid": "123",
        });

        let events = deserialize_gelf_input(
            &input,
            GelfDeserializerOptions {
                validation: ValidationMode::Relaxed,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(events.len(), 1);

        let log = events[0].as_log();

        let dt = DateTime::from_timestamp(1_385_053_862, 307_200_000).expect("invalid timestamp");
        assert_eq!(log.get(event_path!(TIMESTAMP)), Some(&Value::Timestamp(dt)));
        assert_eq!(log.get(event_path!(LEVEL)), Some(&Value::Integer(6)));
        assert_eq!(
            log.get(event_path!(LINE)),
            Some(&Value::Float(ordered_float::NotNan::new(42.5).unwrap()))
        );

        // additional fields are not coerced and keep their string values
        assert_eq!(
            log.get(event_path!("_pid")),
            Some(&Value::from_static_str("123"))
        );

        // non-numeric strings are not coerced and still fail
        assert!(
            deserialize_gelf_input(
                &json!({
                    VERSION: "1.1",
                    HOST: "example.org",
                    SHORT_MESSAGE: "foobar",
                    LEVEL: "baz",
                }),
                GelfDeserializerOptions {
                    validation: ValidationMode::Relaxed,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    /// Validates that only relaxed mode accepts duplicate JSON keys, keeping the last value.
    #[test]
    fn gelf_deserialize_duplicate_keys() {
        let buffer = Bytes::from_static(
            br#"{"version":"1.1","host":"example.org","short_message":"foobar","level":1,"level":2}"#,
        );

        let strict = GelfDeserializerConfig::new(GelfDeserializerOptions {
            validation: ValidationMode::Strict,
            ..Default::default()
        })
        .build();
        assert!(strict.parse(buffer.clone(), LogNamespace::Legacy).is_err());

        let relaxed = GelfDeserializerConfig::new(GelfDeserializerOptions {
            validation: ValidationMode::Relaxed,
            ..Default::default()
        })
        .build();
        let events = relaxed.parse(buffer, LogNamespace::Legacy).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].as_log().get(event_path!(LEVEL)),
            Some(&Value::Integer(2))
        );
    }
}
