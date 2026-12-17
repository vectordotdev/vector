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
        // Same packing as `RequestBuilder::encode_events`. An empty OTLP body stays
        // empty: finishing a compressor with no input still emits a gzip or zstd
        // frame, and a collector rejects that body, which rejects acknowledgements
        // for spans the conversion already consumed.
        let mut compressor = Compressor::from(self.compression());
        let is_compressed = compressor.is_compressed();
        let (written, json_size) = encode_to_writer(self.encoder(), events, &mut compressor)?;
        if written == 0 && self.encoder.is_otlp() {
            return Ok(EncodeResult::uncompressed(Bytes::new(), json_size));
        }

        let payload = compressor
            .finish()
            .map_err(PreparationError::Transient)?
            .freeze();
        let result = if is_compressed {
            let compressed_byte_size = payload.len();
            EncodeResult::compressed(payload, compressed_byte_size, json_size)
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
        HttpRequest::new(
            payload.into_payload(),
            finalizers,
            request_metadata,
            partition_key,
        )
    }
}
