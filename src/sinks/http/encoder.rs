//! Encoding for the `http` sink.

use std::io;

use bytes::{BufMut, BytesMut};
use vector_lib::codecs::{
    CharacterDelimitedEncoder,
    encoding::{
        Framer,
        Framer::{CharacterDelimited, NewlineDelimited},
        Serializer::Json,
    },
};

use crate::{
    event::Event,
    sinks::{
        prelude::*,
        util::encoding::{Encoder as SinkEncoder, emit_dropped, write_all},
    },
};

#[derive(Clone, Debug)]
pub(super) struct HttpEncoder {
    pub(super) encoder: Encoder<Framer>,
    transformer: Transformer,
    payload_prefix: String,
    payload_suffix: String,
    group_native_otlp_logs: bool,
}

impl HttpEncoder {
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
            group_native_otlp_logs: false,
        }
    }

    pub(super) const fn with_native_otlp_log_grouping(mut self, enabled: bool) -> Self {
        self.group_native_otlp_logs = enabled;
        self
    }
}

impl SinkEncoder<Vec<Event>> for HttpEncoder {
    fn encode_input(
        &self,
        events: Vec<Event>,
        writer: &mut dyn io::Write,
    ) -> io::Result<(usize, GroupedCountByteSize)> {
        let mut encoder = self.encoder.clone();
        let mut byte_size = telemetry().create_request_count_byte_size();
        let mut body = BytesMut::new();
        let n_events = events.len();

        if let (Json(_), CharacterDelimited(CharacterDelimitedEncoder { delimiter: b',' })) =
            (self.encoder.serializer(), self.encoder.framer())
        {
            body.put(self.payload_prefix.as_bytes());
            body.put_u8(b'[');
        }

        let mut events = events.into_iter().map(|mut event| {
            self.transformer.transform(&mut event);
            byte_size.add_event(&event, event.estimated_json_encoded_size_of());
            event
        });
        if self.group_native_otlp_logs {
            encoder.encode_batch_into(events, &mut body)
        } else {
            events.try_for_each(|event| encoder.encode_into(event, &mut body))
        }
        .map_err(|_| {
            // Returning the error discards the whole batch, so every event in it is
            // lost, not just the one that failed. The codec reports that one; report
            // the rest here, otherwise they are counted in neither
            // `component_sent_events_total` nor `component_discarded_events_total`.
            emit_dropped(n_events - 1);
            io::Error::other("unable to encode event")
        })?;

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
