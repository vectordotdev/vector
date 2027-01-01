//! `RequestBuilder` implementation for the `http` sink.

use std::io;

use bytes::Bytes;

use super::encoder::HttpEncoder;
use crate::sinks::{
    http::sink::PartitionKey,
    prelude::*,
    util::{Compressor, http::HttpRequest, request_builder::encode_to_writer},
};

pub(super) struct HttpRequestBuilder {
    pub(super) encoder: HttpEncoder,
    pub(super) compression: Compression,
}

impl RequestBuilder<(PartitionKey, Vec<Event>)> for HttpRequestBuilder {
    type Metadata = PartitionKey;
    type Events = Vec<Event>;
    type Encoder = HttpEncoder;
    type Payload = Bytes;
    type Request = HttpRequest<PartitionKey>;
    type Error = io::Error;

    fn compression(&self) -> Compression {
        self.compression
    }

    fn encoder(&self) -> &Self::Encoder {
        &self.encoder
    }

    fn encode_events(
        &self,
        events: Self::Events,
    ) -> Result<EncodeResult<Self::Payload>, PreparationError<Self::Error>> {
        // Same packing as `RequestBuilder::encode_events`. Under `typed-trace`, an empty OTLP body
        // stays empty: finishing a compressor with no input still emits a gzip or zstd frame, and
        // a collector rejects that body.
        let mut compressor = Compressor::from(self.compression());
        let is_compressed = compressor.is_compressed();
        let (written, json_size) = encode_to_writer(self.encoder(), events, &mut compressor)?;
        if written == 0 && cfg!(feature = "typed-trace") && self.encoder.is_otlp() {
            return Ok(EncodeResult::uncompressed(Bytes::new(), json_size));
        }

        let payload = compressor
            .finish()
            .map_err(PreparationError::Transient)?
            .freeze();
        let result = if is_compressed {
            EncodeResult::compressed(payload, written, json_size)
        } else {
            EncodeResult::uncompressed(payload, json_size)
        };
        Ok(result)
    }

    fn split_input(
        &self,
        input: (PartitionKey, Vec<Event>),
    ) -> RequestParts<Self::Metadata, Self::Events> {
        let (partition_key, mut events) = input;

        let finalizers = events.take_finalizers();
        let builder = RequestMetadataBuilder::from_events(&events);
        RequestParts {
            metadata: partition_key,
            request_metadata_builder: builder,
            events,
            finalizers,
        }
    }

    fn build_request(
        &self,
        partition_key: Self::Metadata,
        finalizers: EventFinalizers,
        request_metadata: RequestMetadata,
        payload: EncodeResult<Self::Payload>,
    ) -> Self::Request {
        // Mirror the encoded event count on `RequestMetadata` so failed requests (e.g. HTTP 400)
        // do not double-count OTLP traces whose spans were already counted as discarded by the
        // codec. Known RFC 25329 Stage 2 limitation: `finalizers` still holds all batch inputs
        // (extracted in `split_input` before encoding), so a rejected trace in a failed mixed
        // batch also gets `EventStatus::Rejected`; Stage 3/4 intake conversion resolves both.
        #[cfg(all(feature = "codecs-opentelemetry", feature = "typed-trace"))]
        let request_metadata = if self.encoder.is_otlp() {
            let encoded_count = request_metadata
                .events_estimated_json_encoded_byte_size()
                .event_count();
            if encoded_count == request_metadata.event_count() {
                request_metadata
            } else {
                RequestMetadata::new(
                    encoded_count,
                    request_metadata.events_byte_size(),
                    request_metadata.request_encoded_size(),
                    request_metadata.request_wire_size(),
                    request_metadata.into_events_estimated_json_encoded_byte_size(),
                )
            }
        } else {
            request_metadata
        };

        HttpRequest::new(
            payload.into_payload(),
            finalizers,
            request_metadata,
            partition_key,
        )
    }
}
