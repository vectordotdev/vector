//! Batch settings for the `http` sink.

use std::{cell::RefCell, time::Duration};

use bytes::{Bytes, BytesMut};
use tokio_util::codec::Encoder as _;
use vector_lib::{
    ByteSizeOf, EstimatedJsonEncodedSizeOf,
    codecs::{
        Encoder,
        encoding::{Framer, Serializer},
    },
    config::telemetry,
    event::{Event, EventFinalizers, Finalizable},
    request_metadata::GroupedCountByteSize,
    stream::{BatcherSettings, batcher::BatchConfig},
};

/// A single batch entry.
pub(super) enum HttpBatchItem {
    /// A frame retained from batch sizing, byte-identical to request-time encoding.
    Encoded(Bytes),
    /// An event to encode when the request is built.
    ///
    /// Boxed to keep the common `Encoded` entry small: request-time encoding applies
    /// configured transformations and reports serialization errors, so events only reach
    /// the request when their frames cannot be reused.
    Event(Box<Event>),
}

/// A batch of frames, events, or both, along with the telemetry of any released events.
pub(super) struct HttpBatch {
    pub(super) items: Vec<HttpBatchItem>,
    pub(super) finalizers: EventFinalizers,
    pub(super) event_bytes: usize,
    pub(super) json_size: GroupedCountByteSize,
}

impl Default for HttpBatch {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            finalizers: EventFinalizers::default(),
            event_bytes: 0,
            json_size: telemetry().create_request_count_byte_size(),
        }
    }
}

impl HttpBatch {
    pub(super) const fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub(super) fn from_events(events: impl IntoIterator<Item = Event>) -> Self {
        Self {
            items: events
                .into_iter()
                .map(|event| HttpBatchItem::Event(Box::new(event)))
                .collect(),
            ..Self::default()
        }
    }
}

/// Sizes batches with the configured encoder and retains the frames it produces.
///
/// Sizing `native_json` requires serializing the event, because `ProtoJSON` expands binary
/// fields. Keeping that output makes request encoding a copy instead of a second
/// serialization, and releases the event while the batch waits to be sent. Batches are
/// limited by framed size, so retained frames are bounded by `size_limit`.
//
// Unlike BatchConfigParts, this also passes the sizing result to batch storage.
pub(super) struct HttpBatchConfig {
    settings: BatcherSettings,
    encoder: Encoder<Framer>,
    /// Whether request encoding would reproduce the frames from sizing. Set from
    /// `HttpEncoder::can_cache_encoding`, which requires per-event framing to be
    /// independent of the surrounding batch.
    cache_encoding: bool,
    size: usize,
    /// Reused across events so that probing does not allocate. Interior mutability
    /// because `item_fits_in_batch` takes `&self`.
    scratch: RefCell<BytesMut>,
    batch: HttpBatch,
}

impl HttpBatchConfig {
    pub(super) fn new(
        settings: BatcherSettings,
        encoder: Encoder<Framer>,
        cache_encoding: bool,
    ) -> Self {
        Self {
            settings,
            encoder,
            cache_encoding,
            size: 0,
            scratch: RefCell::new(BytesMut::new()),
            batch: HttpBatch::default(),
        }
    }

    fn measure(&self, event: &Event) -> (usize, Option<Bytes>) {
        let mut serializer = match self.encoder.serializer() {
            Serializer::Json(_) => return (event.estimated_json_encoded_size_of().get(), None),
            Serializer::NativeJson(serializer) => serializer.clone(),
            _ => return (event.size_of(), None),
        };

        let mut scratch = self.scratch.borrow_mut();
        scratch.clear();
        // Probe without the encoder wrapper's telemetry. Request-time filtering may make
        // an event encodable, and request encoding reports any remaining errors.
        if serializer.encode(event.clone(), &mut scratch).is_err()
            || self
                .encoder
                .framer()
                .clone()
                .encode((), &mut scratch)
                .is_err()
        {
            return (event.size_of(), None);
        }

        // Copy only the frame, so that the batch does not retain the scratch buffer's
        // spare capacity.
        (
            scratch.len(),
            self.cache_encoding
                .then(|| Bytes::copy_from_slice(&scratch)),
        )
    }
}

impl BatchConfig<Event> for HttpBatchConfig {
    type ItemMetadata = (usize, Option<Bytes>);
    type Batch = HttpBatch;

    fn len(&self) -> usize {
        self.batch.len()
    }

    fn take_batch(&mut self) -> Self::Batch {
        self.size = 0;
        std::mem::take(&mut self.batch)
    }

    fn push(&mut self, mut event: Event, (size, encoded): Self::ItemMetadata) {
        self.size += size;
        let item = match encoded {
            // Account for the event here, because retaining its frame releases it.
            Some(frame) => {
                self.batch.finalizers.merge(event.take_finalizers());
                self.batch.event_bytes += event.size_of();
                self.batch
                    .json_size
                    .add_event(&event, event.estimated_json_encoded_size_of());
                HttpBatchItem::Encoded(frame)
            }
            None => HttpBatchItem::Event(Box::new(event)),
        };
        self.batch.items.push(item);
    }

    fn is_batch_full(&self) -> bool {
        self.len() >= self.settings.item_limit || self.size >= self.settings.size_limit
    }

    fn item_fits_in_batch(&self, event: &Event) -> (bool, Self::ItemMetadata) {
        let (size, encoded) = self.measure(event);
        (
            self.is_empty() || self.size + size <= self.settings.size_limit,
            (size, encoded),
        )
    }

    fn timeout(&self) -> Duration {
        self.settings.timeout
    }
}

#[cfg(test)]
mod tests {
    use vector_lib::{
        codecs::{
            LengthDelimitedEncoderConfig, NativeJsonSerializerConfig, NewlineDelimitedEncoderConfig,
        },
        event::{LogEvent, Metric, MetricKind, MetricValue, TraceEvent, Value},
        metrics::{self, Controller},
    };

    use super::*;

    #[test]
    fn http_native_json_batch_sizing_uses_the_framed_size() {
        let mut encoder = Encoder::<Framer>::new(
            NewlineDelimitedEncoderConfig.build().into(),
            NativeJsonSerializerConfig.build().into(),
        );
        let batch = batch_config(encoder.clone(), false);
        let mut event = Event::Log(LogEvent::from("small"));
        *event.metadata_mut().value_mut() = Value::Bytes(vec![b'x'; 4096].into());

        let (_, (batch_size, _)) = batch.item_fits_in_batch(&event);
        let ordinary_json_size = event.estimated_json_encoded_size_of().get();
        let mut buffer = BytesMut::new();
        encoder
            .encode(event, &mut buffer)
            .expect("the event should encode");

        assert_eq!(batch_size, buffer.len());
        assert!(batch_size > ordinary_json_size);
    }

    #[test]
    fn http_native_json_batch_sizing_does_not_report_dropped_events() {
        metrics::init_test();
        let controller = Controller::get().expect("the metrics controller should be initialized");

        let mut framing = LengthDelimitedEncoderConfig::default();
        framing.length_delimited.max_frame_length = 1;
        let encoder = Encoder::<Framer>::new(
            framing.build().into(),
            NativeJsonSerializerConfig.build().into(),
        );
        let batch = batch_config(encoder, true);
        let event = Event::Log(LogEvent::from("larger than the frame limit"));

        let (_, (size, frame)) = batch.item_fits_in_batch(&event);
        assert_eq!(size, event.size_of());
        assert!(frame.is_none());
        let metrics = controller.capture_metrics();
        for name in ["component_errors_total", "component_discarded_events_total"] {
            assert!(
                !metrics.iter().any(|metric| metric.name() == name),
                "sizing should not emit {name}"
            );
        }
    }

    fn structured_log() -> LogEvent {
        let mut log = LogEvent::from("hello");
        for index in 0..16 {
            log.insert(vrl::event_path!(format!("field{index}").as_str()), index);
        }
        log
    }

    fn deeply_nested_log() -> LogEvent {
        let mut log = LogEvent::from("hello");
        let value = (0..41).fold(Value::from("leaf"), |value, _| Value::Array(vec![value]));
        log.insert(vrl::event_path!("bad"), value);
        log
    }

    fn batch_config(encoder: Encoder<Framer>, cache_encoding: bool) -> HttpBatchConfig {
        HttpBatchConfig::new(
            BatcherSettings {
                timeout: Duration::from_secs(1),
                size_limit: 1024 * 1024,
                item_limit: 100,
            },
            encoder,
            cache_encoding,
        )
    }

    #[test]
    fn retained_frames_preserve_bytes_for_logs_metrics_and_traces() {
        let events = || {
            vec![
                Event::Log(structured_log()),
                Event::Log(LogEvent::from("hello")),
                Event::Metric(Metric::new(
                    "requests",
                    MetricKind::Absolute,
                    MetricValue::Counter { value: 1.0 },
                )),
                Event::Trace(TraceEvent::from(LogEvent::from("trace"))),
            ]
        };
        let framers: Vec<Framer> = vec![
            NewlineDelimitedEncoderConfig.build().into(),
            LengthDelimitedEncoderConfig::default().build().into(),
            vector_lib::codecs::encoding::CharacterDelimitedEncoder::new(b',').into(),
        ];
        for framer in framers {
            let encoder = Encoder::<Framer>::new(framer, NativeJsonSerializerConfig.build().into());
            let mut batch = batch_config(encoder.clone(), true);
            let mut expected = BytesMut::new();
            let mut expected_encoder = encoder.clone();
            for event in events() {
                let (_, metadata) = batch.item_fits_in_batch(&event);
                expected_encoder
                    .encode(event.clone(), &mut expected)
                    .unwrap();
                batch.push(event, metadata);
            }
            let batch = batch.take_batch();
            assert!(
                batch
                    .items
                    .iter()
                    .all(|item| matches!(item, HttpBatchItem::Encoded(_))),
                "every event should be retained as a frame"
            );
            let encoder = crate::sinks::http::encoder::HttpEncoder::new(
                encoder,
                vector_lib::codecs::Transformer::default(),
                String::new(),
                String::new(),
            );
            let mut actual = Vec::new();
            crate::sinks::util::encoding::Encoder::encode_input(&encoder, batch, &mut actual)
                .unwrap();
            assert_eq!(actual.as_slice(), expected.as_ref());
        }
    }

    #[test]
    fn frames_are_retained_regardless_of_event_size_and_sharing() {
        let encoder = Encoder::<Framer>::new(
            NewlineDelimitedEncoderConfig.build().into(),
            NativeJsonSerializerConfig.build().into(),
        );
        let batch = batch_config(encoder.clone(), false);
        let event = Event::Log(structured_log());
        assert!(
            batch.item_fits_in_batch(&event).1.1.is_none(),
            "sizing should not retain frames the request cannot reuse"
        );

        let batch = batch_config(encoder, true);
        // Frames are bounded by the batch size limit, so neither expansion beyond the
        // event's own allocation nor a shared fields allocation prevents retention.
        let expanding = Event::Log(LogEvent::from(Value::Bytes(vec![0xff; 65536].into())));
        let (_, (size, frame)) = batch.item_fits_in_batch(&expanding);
        assert!(size > expanding.allocated_bytes());
        assert!(frame.is_some());
        let shared = event.clone();
        assert!(batch.item_fits_in_batch(&event).1.1.is_some());
        drop(shared);
        let trace = Event::Trace(TraceEvent::from(structured_log()));
        assert!(batch.item_fits_in_batch(&trace).1.1.is_some());
    }

    #[test]
    fn a_failed_probe_only_affects_its_own_event() {
        let encoder = Encoder::<Framer>::new(
            NewlineDelimitedEncoderConfig.build().into(),
            NativeJsonSerializerConfig.build().into(),
        );
        let mut batch = batch_config(encoder, true);
        for event in [
            Event::Log(deeply_nested_log()),
            Event::Log(structured_log()),
            Event::Log(LogEvent::from("hello")),
        ] {
            let (fits, metadata) = batch.item_fits_in_batch(&event);
            assert!(fits);
            batch.push(event, metadata);
        }

        assert!(
            matches!(
                batch.take_batch().items.as_slice(),
                [
                    HttpBatchItem::Event(_),
                    HttpBatchItem::Encoded(_),
                    HttpBatchItem::Encoded(_)
                ]
            ),
            "an event that cannot be sized should not stop later frames from being retained"
        );
    }

    #[test]
    fn batch_limits_and_resets_match_size_limit() {
        let encoder = Encoder::<Framer>::new(
            NewlineDelimitedEncoderConfig.build().into(),
            NativeJsonSerializerConfig.build().into(),
        );
        let event = Event::Log(LogEvent::from("hello"));
        let mut batch = batch_config(encoder, true);
        let (_, (size, _)) = batch.item_fits_in_batch(&event);
        batch.settings.size_limit = size + 1;
        let (fits, metadata) = batch.item_fits_in_batch(&event);
        assert!(fits);
        batch.push(event.clone(), metadata);
        assert!(!batch.item_fits_in_batch(&event).0);
        assert_eq!(batch.take_batch().len(), 1);
        assert!(batch.is_empty());
        batch.settings.size_limit = 1;
        let (fits, metadata) = batch.item_fits_in_batch(&event);
        assert!(fits, "the first event must fit even when oversized");
        batch.push(event, metadata);
        assert!(batch.is_batch_full());
    }
}
