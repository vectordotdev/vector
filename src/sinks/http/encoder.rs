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
        util::encoding::{Encoder as SinkEncoder, write_all},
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
    /// Whether this encoder serializes with the `otlp` codec.
    #[cfg_attr(not(feature = "codecs-opentelemetry"), expect(clippy::unused_self))]
    pub(super) const fn is_otlp(&self) -> bool {
        #[cfg(feature = "codecs-opentelemetry")]
        {
            matches!(
                self.encoder.serializer(),
                vector_lib::codecs::encoding::Serializer::Otlp(_)
            )
        }
        #[cfg(not(feature = "codecs-opentelemetry"))]
        {
            false
        }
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

        // An OTLP trace whose spans were all rejected encodes to nothing, and the codec
        // already counted its spans as discarded. Other codecs can also write zero bytes
        // without reporting a discard, so they stay in the sent count.
        #[cfg(all(feature = "codecs-opentelemetry", feature = "typed-trace"))]
        if self.is_otlp() {
            encoder.set_allow_empty_otlp_trace_output(true);
        }
        let skip_empty_otlp = cfg!(feature = "typed-trace") && self.is_otlp();
        let has_traces = self.group_native_otlp_logs
            && skip_empty_otlp
            && events.iter().any(|event| matches!(event, Event::Trace(_)));
        let mut events = events.into_iter().map(|mut event| {
            self.transformer.transform(&mut event);
            event
        });
        encoder
            .encode_batch_with(n_events, |encoder| {
                if has_traces {
                    // Encode non-trace events through `encode_batch_into` so adjacent native logs
                    // still group, while measuring `Event::Trace` individually so rejected traces
                    // that write zero bytes are omitted from the sent and metadata event counts.
                    let mut pending = Vec::new();
                    for event in events {
                        if matches!(event, Event::Trace(_)) {
                            if !pending.is_empty() {
                                encoder.encode_batch_into(pending.drain(..), &mut body)?;
                            }
                            let json_size = event.estimated_json_encoded_size_of();
                            let tags = byte_size.event_tags(&event);
                            let body_len = body.len();
                            encoder.encode_into(event, &mut body)?;
                            if body.len() > body_len {
                                byte_size.add_event_tags(tags, json_size);
                            }
                        } else {
                            byte_size.add_event(&event, event.estimated_json_encoded_size_of());
                            pending.push(event);
                        }
                    }
                    if !pending.is_empty() {
                        encoder.encode_batch_into(pending, &mut body)?;
                    }
                    Ok(())
                } else if self.group_native_otlp_logs {
                    let events = events.inspect(|event| {
                        byte_size.add_event(event, event.estimated_json_encoded_size_of());
                    });
                    encoder.encode_batch_into(events, &mut body)
                } else {
                    events.try_for_each(|event| {
                        let is_trace = matches!(event, Event::Trace(_));
                        let json_size = event.estimated_json_encoded_size_of();
                        let tags = byte_size.event_tags(&event);
                        let body_len = body.len();
                        encoder.encode_into(event, &mut body)?;
                        if !skip_empty_otlp || !is_trace || body.len() > body_len {
                            byte_size.add_event_tags(tags, json_size);
                        }
                        Ok(())
                    })
                }
            })
            .map_err(io::Error::other)?;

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
