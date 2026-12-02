//! Encoding for the `http` sink.

use std::io;

use bytes::{BufMut, BytesMut};
use tokio_util::codec::Encoder as _;
use vector_lib::codecs::{
    CharacterDelimitedEncoder,
    encoding::{
        Framer,
        Framer::{CharacterDelimited, NewlineDelimited},
        Serializer::{Json, NativeJson},
    },
};

use crate::sinks::{
    prelude::*,
    util::encoding::{Encoder as SinkEncoder, write_all},
};

use super::batch::{HttpBatch, HttpBatchItem};

#[derive(Clone, Debug)]
pub(super) struct HttpEncoder {
    pub(super) encoder: Encoder<Framer>,
    transformer: Transformer,
    payload_prefix: String,
    payload_suffix: String,
}

impl HttpEncoder {
    /// Returns whether encoding an event here would reproduce the frame from batch sizing.
    ///
    /// Reuse requires that nothing mutates the event on the way to the request, and that
    /// framing a single event does not depend on the rest of the batch. The latter holds
    /// for every `Framer`, each of which only wraps the bytes it is given. The payload
    /// wrapper only applies to JSON arrays, but is checked so that extending it cannot
    /// silently invalidate retained frames.
    pub(super) fn can_cache_encoding(&self) -> bool {
        matches!(self.encoder.serializer(), NativeJson(_))
            && self.transformer == Transformer::default()
            && self.payload_prefix.is_empty()
            && self.payload_suffix.is_empty()
    }

    /// Creates a new `HttpEncoder`.
    pub(super) const fn new(
        encoder: Encoder<Framer>,
        transformer: Transformer,
        payload_prefix: String,
        payload_suffix: String,
    ) -> Self {
        Self {
            encoder,
            transformer,
            payload_prefix,
            payload_suffix,
        }
    }
}

impl SinkEncoder<HttpBatch> for HttpEncoder {
    fn encode_input(
        &self,
        batch: HttpBatch,
        writer: &mut dyn io::Write,
    ) -> io::Result<(usize, GroupedCountByteSize)> {
        let mut encoder = self.encoder.clone();
        // Events released at batch time are already accounted for.
        let mut byte_size = batch.json_size;
        let mut body = BytesMut::new();
        let n_events = batch.items.len();

        if let (Json(_), CharacterDelimited(CharacterDelimitedEncoder { delimiter: b',' })) =
            (self.encoder.serializer(), self.encoder.framer())
        {
            body.put(self.payload_prefix.as_bytes());
            body.put_u8(b'[');
        }

        for item in batch.items {
            match item {
                HttpBatchItem::Encoded(frame) => body.extend_from_slice(&frame),
                HttpBatchItem::Event(event) => {
                    let mut event = *event;
                    self.transformer.transform(&mut event);

                    byte_size.add_event(&event, event.estimated_json_encoded_size_of());

                    encoder
                        .encode(event, &mut body)
                        .map_err(|_| io::Error::other("unable to encode event"))?;
                }
            }
        }

        match (self.encoder.serializer(), self.encoder.framer()) {
            (Json(_), NewlineDelimited(_)) if !body.is_empty() => {
                // Remove trailing newline for backwards-compatibility
                // with Vector `0.20.x`.
                body.truncate(body.len() - 1);
            }
            (Json(_), CharacterDelimited(CharacterDelimitedEncoder { delimiter: b',' })) => {
                if !body.is_empty() {
                    // remove trailing comma from last record
                    body.truncate(body.len() - 1);
                }
                body.put_u8(b']');
                body.put(self.payload_suffix.as_bytes());
            }
            _ => {}
        }

        let body = body.freeze();

        write_all(writer, n_events, body.as_ref()).map(|()| (body.len(), byte_size))
    }
}
