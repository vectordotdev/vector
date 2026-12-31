use std::{fmt::Debug, io};
use vector_lib::internal_event::emit;

use bytes::Bytes;
use vector_lib::codecs::{CharacterDelimitedEncoder, JsonSerializerConfig, encoding::Framer};
use vector_lib::lookup::PathPrefix;

use crate::sinks::prelude::*;

use super::service::AzureLogsIngestionRequest;

pub(super) struct AzureLogsIngestionSink<S> {
    batch_settings: BatcherSettings,
    encoding: JsonEncoding,
    compression: Compression,
    service: S,
    protocol: String,
}

impl<S> AzureLogsIngestionSink<S>
where
    S: Service<AzureLogsIngestionRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: Debug + Into<crate::Error> + Send,
{
    pub(super) fn new(
        batch_settings: BatcherSettings,
        transformer: Transformer,
        compression: Compression,
        service: S,
        timestamp_field: String,
        protocol: String,
    ) -> Self {
        Self {
            batch_settings,
            encoding: JsonEncoding::new(transformer, timestamp_field),
            compression,
            service,
            protocol,
        }
    }

    async fn run_inner(self: Box<Self>, input: BoxStream<'_, Event>) -> Result<(), ()> {
        input
            .batched(self.batch_settings.as_byte_size_config())
            .request_builder(
                default_request_builder_concurrency_limit(),
                AzureLogsIngestionRequestBuilder {
                    encoding: self.encoding,
                    compression: self.compression,
                },
            )
            .filter_map(|request| async {
                match request {
                    Err(error) => {
                        emit(SinkRequestBuildError { error });
                        None
                    }
                    Ok(req) => Some(req),
                }
            })
            .into_driver(self.service)
            .protocol(self.protocol.clone())
            .run()
            .await
    }
}

#[async_trait::async_trait]
impl<S> StreamSink<Event> for AzureLogsIngestionSink<S>
where
    S: Service<AzureLogsIngestionRequest> + Send + 'static,
    S::Future: Send + 'static,
    S::Response: DriverResponse + Send + 'static,
    S::Error: Debug + Into<crate::Error> + Send,
{
    async fn run(
        self: Box<Self>,
        input: futures_util::stream::BoxStream<'_, Event>,
    ) -> Result<(), ()> {
        self.run_inner(input).await
    }
}

/// Customized encoding specific to the Azure Logs Ingestion sink.
#[derive(Clone, Debug)]
pub(super) struct JsonEncoding {
    timestamp_field: String,
    encoder: (Transformer, Encoder<Framer>),
}

impl JsonEncoding {
    pub(super) fn new(transformer: Transformer, timestamp_field: String) -> Self {
        Self {
            timestamp_field,
            encoder: (
                transformer,
                Encoder::<Framer>::new(
                    CharacterDelimitedEncoder::new(b',').into(),
                    JsonSerializerConfig::default().build().into(),
                ),
            ),
        }
    }
}

impl crate::sinks::util::encoding::Encoder<Vec<Event>> for JsonEncoding {
    fn encode_input(
        &self,
        mut input: Vec<Event>,
        writer: &mut dyn io::Write,
    ) -> io::Result<(usize, GroupedCountByteSize)> {
        for event in &mut input {
            let log = event.as_mut_log();

            // `.remove_timestamp()` will return the `timestamp` value regardless of location in Event or
            // Metadata, the following `insert()` ensures it's encoded in the request.
            let timestamp = if let Some(Value::Timestamp(ts)) = log.remove_timestamp() {
                ts
            } else {
                chrono::Utc::now()
            };

            // `timestamp_field` is a plain `String` on the config. Parse per-insert
            // rather than at config load to keep this change scoped to the
            // `string_path` removal. Silently skipping on parse error matches the
            // pre-migration behavior, where the JIT parser tolerated unparseable
            // inputs without panicking. A follow-up should validate this at config
            // load time (see `ConfigValuePath`/`OptionalValuePath`).
            if let Ok(ts_path) = vrl::path::parse_value_path(&self.timestamp_field) {
                log.insert(
                    (PathPrefix::Event, &ts_path),
                    serde_json::Value::String(
                        timestamp.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                    ),
                );
            }
        }

        self.encoder.encode_input(input, writer)
    }
}

struct AzureLogsIngestionRequestBuilder {
    encoding: JsonEncoding,
    compression: Compression,
}

impl RequestBuilder<Vec<Event>> for AzureLogsIngestionRequestBuilder {
    type Metadata = ();
    type Events = Vec<Event>;
    type Encoder = JsonEncoding;
    type Payload = Bytes;
    type Request = AzureLogsIngestionRequest;
    type Error = std::io::Error;

    fn compression(&self) -> Compression {
        self.compression
    }

    fn encoder(&self) -> &Self::Encoder {
        &self.encoding
    }

    fn split_input(&self, mut events: Vec<Event>) -> RequestParts<Self::Metadata, Self::Events> {
        let finalizers = events.take_finalizers();
        let builder = RequestMetadataBuilder::from_events(&events);
        RequestParts {
            metadata: (),
            request_metadata_builder: builder,
            events,
            finalizers,
        }
    }

    fn build_request(
        &self,
        (): Self::Metadata,
        finalizers: EventFinalizers,
        request_metadata: RequestMetadata,
        payload: EncodeResult<Self::Payload>,
    ) -> Self::Request {
        AzureLogsIngestionRequest {
            body: payload.into_payload(),
            compression: self.compression,
            finalizers,
            metadata: request_metadata,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_request_metadata_distinguishes_encoded_and_wire_sizes() {
        let builder = AzureLogsIngestionRequestBuilder {
            encoding: JsonEncoding::new(Transformer::default(), "TimeGenerated".into()),
            compression: Compression::gzip_default(),
        };
        let events = vec![Event::Log(crate::event::LogEvent::from(
            "repeated log ".repeat(100),
        ))];
        let RequestParts {
            metadata,
            request_metadata_builder,
            events,
            finalizers,
        } = builder.split_input(events);
        let encoded = builder.encode_events(events).unwrap();
        let request_metadata = request_metadata_builder.build(&encoded);
        let request = builder.build_request(metadata, finalizers, request_metadata, encoded);
        assert_eq!(request.metadata.request_wire_size(), request.body.len());
        let decoded = vector_common::decompression::CappedDecoder::gzip(request.body.as_ref())
            .decompress()
            .unwrap();
        assert!(decoded.len() > request.body.len());
        assert_eq!(request.metadata.request_encoded_size(), decoded.len());
        let json: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["message"], "repeated log ".repeat(100));
    }
}
