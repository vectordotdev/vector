//! Encoding for the `honeycomb` sink.

use std::{io, num::NonZeroU64};

use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use serde_json::{json, to_vec};
use vector_lib::lookup::lookup_v2::OptionalTargetPath;

use crate::sinks::{
    prelude::*,
    util::encoding::{Encoder as SinkEncoder, write_all},
};

pub(super) struct HoneycombEncoder {
    pub(super) transformer: Transformer,
    pub(super) samplerate_field: Option<OptionalTargetPath>,
}

impl HoneycombEncoder {
    /// Removes the configured sample rate field from the event, returning its value if it is a
    /// positive integer.
    fn take_samplerate(&self, log: &mut LogEvent) -> Option<NonZeroU64> {
        let path = self.samplerate_field.as_ref()?.path.as_ref()?;
        let value = log.remove(path)?;

        let samplerate = match &value {
            Value::Integer(rate) => u64::try_from(*rate).ok().and_then(NonZeroU64::new),
            // The `sample` transform inserts the rate as a string.
            Value::Bytes(bytes) => std::str::from_utf8(bytes)
                .ok()
                .and_then(|rate| rate.parse().ok()),
            Value::String(string) => string.parse().ok(),
            _ => None,
        };

        if samplerate.is_none() {
            warn!(
                message = "Samplerate field value is not a positive integer, ignoring.",
                field = %path,
                value_type = value.kind_str(),
            );
        }

        samplerate
    }
}

impl SinkEncoder<Vec<Event>> for HoneycombEncoder {
    fn encode_input(
        &self,
        events: Vec<Event>,
        writer: &mut dyn io::Write,
    ) -> io::Result<(usize, GroupedCountByteSize)> {
        let mut byte_size = telemetry().create_request_count_byte_size();
        let n_events = events.len();
        let mut json_events: Vec<serde_json::Value> = Vec::with_capacity(n_events);

        for mut event in events {
            // Extracted before the transformer runs, since `encoding.only_fields` or
            // `encoding.except_fields` could otherwise drop the field.
            let samplerate = self.take_samplerate(event.as_mut_log());

            self.transformer.transform(&mut event);

            byte_size.add_event(&event, event.estimated_json_encoded_size_of());

            let log = event.as_mut_log();

            let timestamp = match log.remove_timestamp() {
                Some(Value::Timestamp(ts)) => ts,
                _ => Utc::now(),
            };

            let mut data = json!({
                "time": timestamp.to_rfc3339_opts(SecondsFormat::Nanos, true),
                "data": log.convert_to_fields(),
            });

            if let Some(rate) = samplerate {
                data["samplerate"] = json!(rate.get());
            }

            json_events.push(data);
        }

        let body = Bytes::from(to_vec(&serde_json::Value::Array(json_events))?);

        write_all(writer, n_events, body.as_ref()).map(|()| (body.len(), byte_size))
    }
}
