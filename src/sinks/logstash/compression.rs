use std::{cell::RefCell, collections::BTreeSet};

use indexmap::IndexMap;
use serde::{de, ser};
use serde_json::Value;
use vector_lib::configurable::{
    Configurable, GenerateError, Metadata, ToValue,
    attributes::CustomAttribute,
    schema::{
        SchemaGenerator, SchemaObject, apply_metadata, generate_one_of_schema,
        generate_struct_schema, get_or_generate_schema,
    },
};

use crate::sinks::util::{
    Compression,
    buffer::compression::{
        ALGORITHM_NAME, CompressionLevel, ENUM_TAGGING_MODE, LEVEL_NAME, generate_string_schema,
    },
};

/// Compression configuration.
///
/// Compressed windows are sent as Lumberjack `C` frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogstashCompression {
    /// No compression.
    None,

    /// [Zlib][zlib] compression.
    ///
    /// [zlib]: https://zlib.net/
    Zlib(CompressionLevel),
}

impl Default for LogstashCompression {
    fn default() -> Self {
        Self::Zlib(CompressionLevel::const_default())
    }
}

impl LogstashCompression {
    pub(super) fn as_flate2(self) -> Option<flate2::Compression> {
        match self {
            Self::None => None,
            Self::Zlib(level) => Some(level.as_flate2()),
        }
    }
}

impl From<LogstashCompression> for Compression {
    fn from(compression: LogstashCompression) -> Self {
        match compression {
            LogstashCompression::None => Compression::None,
            LogstashCompression::Zlib(level) => Compression::Zlib(level),
        }
    }
}

impl TryFrom<Compression> for LogstashCompression {
    type Error = String;

    fn try_from(compression: Compression) -> Result<Self, Self::Error> {
        match compression {
            Compression::None => Ok(LogstashCompression::None),
            Compression::Zlib(level) => Ok(LogstashCompression::Zlib(level)),
            _ => Err("Compression type is not supported by Logstash".to_string()),
        }
    }
}

// Schema generation largely copied from `src/sinks/gcp_chronicle/compression.rs`
impl Configurable for LogstashCompression {
    fn metadata() -> Metadata {
        Compression::metadata()
    }

    fn generate_schema(
        generator: &RefCell<SchemaGenerator>,
    ) -> Result<SchemaObject, GenerateError> {
        let mut string_metadata = Metadata::with_description("Compression algorithm.");
        string_metadata.add_custom_attribute(CustomAttribute::kv(ENUM_TAGGING_MODE, "external"));

        let none_string_subschema = generate_string_schema("None", None, "No compression.");
        let zlib_string_subschema = generate_string_schema(
            "Zlib",
            Some("[Zlib][zlib] compression."),
            "[zlib]: https://zlib.net/",
        );

        let mut all_string_oneof_subschema =
            generate_one_of_schema(&[none_string_subschema, zlib_string_subschema]);
        apply_metadata(&mut all_string_oneof_subschema, string_metadata);

        let compression_level_schema =
            get_or_generate_schema(&CompressionLevel::as_configurable_ref(), generator, None)?;

        let mut required = BTreeSet::new();
        required.insert(ALGORITHM_NAME.to_string());

        let mut properties = IndexMap::new();
        properties.insert(
            ALGORITHM_NAME.to_string(),
            all_string_oneof_subschema.clone(),
        );
        properties.insert(LEVEL_NAME.to_string(), compression_level_schema);

        let mut full_subschema = generate_struct_schema(properties, required, None);
        let mut full_metadata =
            Metadata::with_description("Compression algorithm and compression level.");
        full_metadata.add_custom_attribute(CustomAttribute::flag("docs::hidden"));
        apply_metadata(&mut full_subschema, full_metadata);

        Ok(generate_one_of_schema(&[
            all_string_oneof_subschema,
            full_subschema,
        ]))
    }
}

impl ToValue for LogstashCompression {
    fn to_value(&self) -> Value {
        serde_json::to_value(Compression::from(*self))
            .expect("Could not convert compression settings to JSON")
    }
}

impl<'de> de::Deserialize<'de> for LogstashCompression {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        Compression::deserialize(deserializer)
            .and_then(|x| LogstashCompression::try_from(x).map_err(de::Error::custom))
    }
}

impl ser::Serialize for LogstashCompression {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: ser::Serializer,
    {
        Compression::serialize(&Compression::from(*self), serializer)
    }
}
