use serde_with::{TryFromInto, serde_as};
use vector_lib::configurable::configurable_component;

use crate::sinks::util::{Compression, buffer::compression::CompressionLevel};

/// Compression configuration.
#[serde_as]
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AzureLogsIngestionCompression(
    #[serde_as(deserialize_as = "TryFromInto<Compression>")] CompressionConfig,
);

impl Default for AzureLogsIngestionCompression {
    fn default() -> Self {
        Self(CompressionConfig::Algorithm(CompressionAlgorithm::None))
    }
}

/// Compression algorithm, with an optional level in the object form.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(untagged)]
enum CompressionConfig {
    Algorithm(CompressionAlgorithm),
    #[configurable(metadata(docs::hidden))]
    Options(CompressionOptions),
}

/// Compression algorithm.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum CompressionAlgorithm {
    /// No compression.
    None,

    /// [Gzip][gzip] compression.
    ///
    /// [gzip]: https://www.gzip.org/
    Gzip,
}

/// Compression algorithm and compression level.
#[configurable_component]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[serde(tag = "algorithm", rename_all = "snake_case", deny_unknown_fields)]
enum CompressionOptions {
    /// No compression.
    None {},

    /// Gzip compression.
    Gzip {
        /// Gzip compression level.
        #[serde(default)]
        level: GzipLevel,
    },
}

/// Gzip compression level, as a preset or an integer in 0..=9.
#[configurable_component]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum GzipLevel {
    /// Disable compression within the gzip stream.
    None,
    /// Use the default compression level.
    #[default]
    Default,
    /// Optimize for compression ratio.
    Best,
    /// Optimize for encoding speed.
    Fast,
    /// Use an explicit compression level.
    #[serde(untagged)]
    Numeric(#[configurable(validation(range(max = 9)))] u32),
}

impl From<CompressionLevel> for GzipLevel {
    fn from(level: CompressionLevel) -> Self {
        match level {
            CompressionLevel::None => Self::None,
            CompressionLevel::Default => Self::Default,
            CompressionLevel::Best => Self::Best,
            CompressionLevel::Fast => Self::Fast,
            CompressionLevel::Val(level) => Self::Numeric(level),
        }
    }
}

impl From<GzipLevel> for CompressionLevel {
    fn from(level: GzipLevel) -> Self {
        match level {
            GzipLevel::None => Self::None,
            GzipLevel::Default => Self::Default,
            GzipLevel::Best => Self::Best,
            GzipLevel::Fast => Self::Fast,
            GzipLevel::Numeric(level) => Self::Val(level),
        }
    }
}

impl TryFrom<Compression> for CompressionConfig {
    type Error = &'static str;

    fn try_from(compression: Compression) -> Result<Self, Self::Error> {
        match compression {
            Compression::None => Ok(Self::Algorithm(CompressionAlgorithm::None)),
            Compression::Gzip(CompressionLevel::Default) => {
                Ok(Self::Algorithm(CompressionAlgorithm::Gzip))
            }
            Compression::Gzip(level) => Ok(Self::Options(CompressionOptions::Gzip {
                level: level.into(),
            })),
            _ => Err("Azure Logs Ingestion supports only none or gzip compression"),
        }
    }
}

impl TryFrom<Compression> for AzureLogsIngestionCompression {
    type Error = &'static str;

    fn try_from(compression: Compression) -> Result<Self, Self::Error> {
        CompressionConfig::try_from(compression).map(Self)
    }
}

impl From<AzureLogsIngestionCompression> for Compression {
    fn from(compression: AzureLogsIngestionCompression) -> Self {
        match compression.0 {
            CompressionConfig::Algorithm(CompressionAlgorithm::None)
            | CompressionConfig::Options(CompressionOptions::None {}) => Self::None,
            CompressionConfig::Algorithm(CompressionAlgorithm::Gzip) => Self::gzip_default(),
            CompressionConfig::Options(CompressionOptions::Gzip { level }) => {
                Self::Gzip(level.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn roundtrip_supported_compression() {
        for (input, expected) in [
            (json!("none"), Compression::None),
            (json!({"algorithm": "none"}), Compression::None),
            (json!("gzip"), Compression::gzip_default()),
            (json!({"algorithm": "gzip"}), Compression::gzip_default()),
            (
                json!({"algorithm": "gzip", "level": "default"}),
                Compression::gzip_default(),
            ),
            (
                json!({"algorithm": "gzip", "level": "fast"}),
                Compression::Gzip(CompressionLevel::Fast),
            ),
            (
                json!({"algorithm": "gzip", "level": 9}),
                Compression::Gzip(CompressionLevel::Val(9)),
            ),
        ] {
            let compression: AzureLogsIngestionCompression = serde_json::from_value(input).unwrap();
            assert_eq!(Compression::from(compression), expected);
            assert_eq!(
                serde_json::to_value(compression).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[test]
    fn schema_matches_supported_compression_and_levels() {
        use vector_lib::configurable::schema::generate_root_schema;

        let schema =
            serde_json::to_value(generate_root_schema::<AzureLogsIngestionCompression>().unwrap())
                .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let valid = [
            json!("none"),
            json!("gzip"),
            json!({"algorithm": "none"}),
            json!({"algorithm": "gzip"}),
            json!({"algorithm": "gzip", "level": "none"}),
            json!({"algorithm": "gzip", "level": "fast"}),
            json!({"algorithm": "gzip", "level": "default"}),
            json!({"algorithm": "gzip", "level": "best"}),
        ];
        for value in valid
            .into_iter()
            .chain((0..=9).map(|level| json!({"algorithm": "gzip", "level": level})))
        {
            assert!(validator.is_valid(&value), "schema rejected {value}");
            assert!(serde_json::from_value::<AzureLogsIngestionCompression>(value).is_ok());
        }

        let invalid = [
            json!("zstd"),
            json!("GZIP"),
            json!({"algorithm": "none", "level": "none"}),
            json!({"algorithm": "none", "level": 0}),
            json!({"algorithm": "gzip", "level": -1}),
            json!({"algorithm": "gzip", "level": "unknown"}),
            json!({"algorithm": "gzip", "level": null}),
            json!({"gzip": null}),
            json!({"algorithm": "gzip", "level": {"fast": null}}),
            json!({"algorithm": "gzip", "extra": true}),
            json!({"level": 1}),
        ];
        for value in invalid
            .into_iter()
            .chain((10..=21).map(|level| json!({"algorithm": "gzip", "level": level})))
        {
            assert!(!validator.is_valid(&value), "schema accepted {value}");
            assert!(serde_json::from_value::<AzureLogsIngestionCompression>(value).is_err());
        }
    }

    #[test]
    fn rejects_unsupported_compression_and_levels() {
        for value in [
            json!("snappy"),
            json!({"algorithm": "zstd", "level": 1}),
            json!({"algorithm": "zlib", "level": 1}),
            json!({"algorithm": "gzip", "level": 10}),
        ] {
            assert!(serde_json::from_value::<AzureLogsIngestionCompression>(value).is_err());
        }
    }
}
