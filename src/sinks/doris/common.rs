use crate::{
    http::{Auth, MaybeAuth},
    sinks::{
        doris::{
            DorisConfig, client::ThreadSafeDorisSinkClient, request_builder::DorisRequestBuilder,
        },
        util::UriSerde,
    },
    tls::TlsSettings,
};
use http::Uri;
use vector_lib::codecs::{Encoder, SinkType, encoding::Framer};

#[derive(Debug, Clone)]
pub(super) struct DorisCommon {
    pub base_url: Uri,
    pub auth: Option<Auth>,
    pub request_builder: DorisRequestBuilder,
    pub tls_settings: TlsSettings,
}

impl DorisCommon {
    pub(super) fn parse_config(config: &DorisConfig, endpoint: &UriSerde) -> crate::Result<Self> {
        if endpoint.uri.host().is_none() {
            return Err(
                format!("Invalid host: {}, host must include hostname", endpoint.uri).into(),
            );
        }

        // basic auth must be some for now
        let auth = config.auth.choose_one(&endpoint.auth)?;
        let base_url = endpoint.uri.clone();
        let tls_settings = TlsSettings::from_options(config.tls.as_ref())?;

        // Build encoder from the encoding configuration
        let transformer = config.encoding.transformer();
        let (framer, serializer) = config.encoding.build(SinkType::StreamBased)?;
        let encoder = Encoder::<Framer>::new(framer, serializer);

        if config.compression == crate::sinks::prelude::Compression::Snappy {
            return Err(
                "Doris Stream Load does not support raw Snappy compression; use gzip, zlib, or zstd"
                    .into(),
            );
        }

        let request_builder = DorisRequestBuilder {
            compression: config.compression,
            encoder: (transformer, encoder),
        };

        Ok(Self {
            base_url,
            auth,
            request_builder,
            tls_settings,
        })
    }
    pub(super) fn parse_many(config: &DorisConfig) -> crate::Result<Vec<Self>> {
        let mut commons = Vec::new();
        for endpoint in &config.endpoints {
            commons.push(Self::parse_config(config, endpoint)?);
        }
        Ok(commons)
    }

    pub(super) async fn healthcheck(&self, client: ThreadSafeDorisSinkClient) -> crate::Result<()> {
        client.healthcheck_fenode(&self.base_url).await
    }
}

#[cfg(test)]
mod tests {
    use vector_common::decompression::CappedDecoder;
    use vector_lib::event::{Event, LogEvent};

    use super::*;
    use crate::sinks::prelude::Compression;
    use crate::sinks::util::RequestBuilder as _;

    #[test]
    fn parse_config_wires_compression_into_request_builder() {
        let config = DorisConfig {
            compression: Compression::gzip_default(),
            ..Default::default()
        };
        let endpoint = UriSerde {
            uri: "http://127.0.0.1:8030".parse().unwrap(),
            auth: None,
        };

        let common = DorisCommon::parse_config(&config, &endpoint).unwrap();
        assert_eq!(
            common.request_builder.compression(),
            Compression::gzip_default()
        );

        let payload = common
            .request_builder
            .encode_events(vec![Event::Log(LogEvent::from("hello doris"))])
            .unwrap()
            .into_payload();
        assert_eq!(&payload[..2], &[0x1f, 0x8b]);

        let decoded_bytes = CappedDecoder::gzip(&payload[..]).decompress().unwrap();
        let decoded = String::from_utf8(decoded_bytes).unwrap();
        assert!(decoded.contains("hello doris"));
    }

    #[test]
    fn parse_config_rejects_raw_snappy_compression() {
        let config = DorisConfig {
            compression: Compression::Snappy,
            ..Default::default()
        };
        let endpoint = UriSerde {
            uri: "http://127.0.0.1:8030".parse().unwrap(),
            auth: None,
        };

        let err = DorisCommon::parse_config(&config, &endpoint).unwrap_err();
        assert!(err.to_string().contains("Snappy"));
    }
}
