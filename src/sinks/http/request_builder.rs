//! `RequestBuilder` implementation for the `http` sink.

use std::io;

use bytes::Bytes;

use super::{
    batch::{HttpBatch, HttpBatchItem},
    encoder::HttpEncoder,
};
use crate::sinks::{http::sink::PartitionKey, prelude::*, util::http::HttpRequest};

pub(super) struct HttpRequestBuilder {
    pub(super) encoder: HttpEncoder,
    pub(super) compression: Compression,
}

impl RequestBuilder<(PartitionKey, HttpBatch)> for HttpRequestBuilder {
    type Metadata = PartitionKey;
    type Events = HttpBatch;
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

    fn split_input(
        &self,
        input: (PartitionKey, HttpBatch),
    ) -> RequestParts<Self::Metadata, Self::Events> {
        let (partition_key, mut batch) = input;

        // Events released at batch time are already accounted for.
        let mut finalizers = std::mem::take(&mut batch.finalizers);
        let mut event_bytes = batch.event_bytes;
        for item in &mut batch.items {
            if let HttpBatchItem::Event(event) = item {
                finalizers.merge(event.take_finalizers());
                event_bytes += event.size_of();
            }
        }
        // The encoder supplies JSON sizes, including after any configured transformations.
        let builder = RequestMetadataBuilder::new(
            batch.len(),
            event_bytes,
            telemetry().create_request_count_byte_size(),
        );
        RequestParts {
            metadata: partition_key,
            request_metadata_builder: builder,
            events: batch,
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
