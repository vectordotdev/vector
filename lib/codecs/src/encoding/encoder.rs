use bytes::{Bytes, BytesMut};
use tokio_util::codec::Encoder as _;
use vector_common::internal_event::{ComponentEventsDropped, UNINTENTIONAL, emit};
use vector_core::event::Event;

#[cfg(feature = "arrow")]
use crate::encoding::ArrowStreamSerializer;
#[cfg(feature = "parquet")]
use crate::encoding::ParquetSerializer;
use crate::{
    encoding::{Error, Framer, Serializer},
    internal_events::{EncoderFramingError, EncoderSerializeError},
};

/// The output of a batch encoding operation.
///
/// Only available when the `arrow` feature is enabled.
#[cfg(feature = "arrow")]
#[derive(Debug)]
pub enum BatchOutput {
    /// An Arrow `RecordBatch` containing all events encoded as columnar data.
    Arrow(arrow::record_batch::RecordBatch),
}

/// Serializers that support batch encoding (encoding all events at once).
///
/// Only available when the `arrow` feature is enabled (the `parquet` feature
/// implies `arrow`).
#[cfg(feature = "arrow")]
#[derive(Debug, Clone)]
pub enum BatchSerializer {
    /// Arrow IPC stream format serializer.
    Arrow(ArrowStreamSerializer),
    /// Parquet format serializer.
    #[cfg(feature = "parquet")]
    Parquet(Box<ParquetSerializer>),
}

/// An encoder that encodes batches of events.
#[cfg(feature = "arrow")]
#[derive(Debug, Clone)]
pub struct BatchEncoder {
    serializer: BatchSerializer,
}

#[cfg(feature = "arrow")]
impl BatchEncoder {
    /// Creates a new `BatchEncoder` with the specified batch serializer.
    #[must_use]
    pub const fn new(serializer: BatchSerializer) -> Self {
        Self { serializer }
    }

    /// Get the batch serializer.
    #[must_use]
    pub const fn serializer(&self) -> &BatchSerializer {
        &self.serializer
    }

    /// Get the HTTP content type.
    #[must_use]
    pub const fn content_type(&self) -> Option<&'static str> {
        match &self.serializer {
            BatchSerializer::Arrow(_) => Some("application/vnd.apache.arrow.stream"),
            #[cfg(feature = "parquet")]
            BatchSerializer::Parquet(_) => Some("application/vnd.apache.parquet"),
        }
    }

    /// Encode a batch of events into a `BatchOutput`.
    ///
    /// # Errors
    ///
    /// Returns an error if the serializer is Parquet, which only supports the
    /// `tokio_util::codec::Encoder` interface. For Arrow, returns
    /// `Error::SchemaConstraintViolation` if a non-nullable top-level schema field is missing or
    /// null in a log event, and `Error::SerializingError` if `events` contains no log events, a log
    /// event cannot be serialized to JSON, or the values cannot be decoded into the schema
    /// (including null values in non-nullable nested fields).
    pub fn encode_batch(&self, events: &[Event]) -> Result<BatchOutput, Error> {
        match &self.serializer {
            BatchSerializer::Arrow(serializer) => {
                let record_batch = serializer.encode_to_record_batch(events).map_err(|err| {
                    use crate::encoding::ArrowEncodingError;
                    match err {
                        ArrowEncodingError::NullConstraint { .. } => {
                            Error::SchemaConstraintViolation(Box::new(err))
                        }
                        _ => Error::SerializingError(Box::new(err)),
                    }
                })?;
                Ok(BatchOutput::Arrow(record_batch))
            }
            #[cfg(feature = "parquet")]
            BatchSerializer::Parquet(_) => Err(Error::SerializingError(Box::from(
                "Parquet serializer does not support encode_batch; use the tokio Encoder interface instead",
            ))),
        }
    }
}

#[cfg(feature = "arrow")]
impl tokio_util::codec::Encoder<Vec<Event>> for BatchEncoder {
    type Error = Error;

    fn encode(&mut self, events: Vec<Event>, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        match &mut self.serializer {
            BatchSerializer::Arrow(serializer) => {
                serializer.encode(events, buffer).map_err(|err| {
                    use crate::encoding::ArrowEncodingError;
                    match err {
                        ArrowEncodingError::NullConstraint { .. } => {
                            Error::SchemaConstraintViolation(Box::new(err))
                        }
                        _ => Error::SerializingError(Box::new(err)),
                    }
                })
            }
            #[cfg(feature = "parquet")]
            BatchSerializer::Parquet(serializer) => serializer
                .encode(events, buffer)
                .map_err(Error::SerializingError),
        }
    }
}

/// A wrapper that supports both framed and batch encoding modes.
#[derive(Debug, Clone)]
pub enum EncoderKind {
    /// Uses framing to encode individual events
    Framed(Box<Encoder<Framer>>),
    /// Encodes events in batches without framing
    #[cfg(feature = "arrow")]
    Batch(BatchEncoder),
}

#[derive(Debug, Clone)]
/// An encoder that can encode structured events into byte frames.
pub struct Encoder<Framer>
where
    Framer: Clone,
{
    framer: Framer,
    serializer: Serializer,
}

impl Default for Encoder<Framer> {
    fn default() -> Self {
        use crate::encoding::{NewlineDelimitedEncoder, TextSerializerConfig};

        Self {
            framer: NewlineDelimitedEncoder::default().into(),
            serializer: TextSerializerConfig::default().build().into(),
        }
    }
}

impl Default for Encoder<()> {
    fn default() -> Self {
        use crate::encoding::TextSerializerConfig;

        Self {
            framer: (),
            serializer: TextSerializerConfig::default().build().into(),
        }
    }
}

impl<Framer> Encoder<Framer>
where
    Framer: Clone,
{
    /// Serialize the event without applying framing.
    ///
    /// # Errors
    ///
    /// Returns `Error::SerializingError` if the serializer fails to encode the event.
    pub fn serialize(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Error> {
        let len = buffer.len();
        let mut payload = buffer.split_off(len);

        self.serialize_at_start(event, &mut payload)?;

        buffer.unsplit(payload);

        Ok(())
    }

    /// Serialize the event without applying framing, at the start of the provided buffer.
    fn serialize_at_start(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Error> {
        self.serializer
            .encode(event, buffer)
            .map_err(report_serialization_error)
    }
}

fn report_serialization_error(error: vector_common::Error) -> Error {
    emit(EncoderSerializeError { error: &error });
    Error::SerializingError(error)
}

impl<Framer> Encoder<Framer>
where
    Framer: Clone,
    Self: tokio_util::codec::Encoder<Event, Error = Error>,
{
    /// Encode one event into owned bytes, applying the configured framing if any.
    ///
    /// # Errors
    /// Returns an error if serialization or framing fails.
    pub fn encode_to_bytes(&mut self, event: Event) -> Result<Bytes, Error> {
        let mut buffer = BytesMut::new();
        self.encode_into(event, &mut buffer)?;
        Ok(buffer.freeze())
    }

    /// Append one encoded event to the buffer, applying the configured framing if any.
    ///
    /// # Errors
    /// Returns an error if serialization or framing fails. On error, the buffer retains its
    /// original contents.
    pub fn encode_into(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Error> {
        self.encode(event, buffer)
    }
}

impl Encoder<Framer> {
    /// Creates a new `Encoder` with the specified `Serializer` to produce bytes
    /// from a structured event, and the `Framer` to wrap these into a byte
    /// frame.
    #[must_use]
    pub const fn new(framer: Framer, serializer: Serializer) -> Self {
        Self { framer, serializer }
    }

    /// Run a sink's batch encoding operation and account for any discarded inputs.
    ///
    /// OTLP conversion can discard spans before a later encode error. Report
    /// those span drops on success, or count the abandoned inputs on failure.
    /// The codec already reports one discard for the encode error itself.
    ///
    /// # Errors
    /// Propagates serialization or framing errors from `encode`.
    pub fn encode_batch_with<T>(
        &mut self,
        event_count: usize,
        encode: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        #[cfg(all(feature = "opentelemetry", feature = "typed-trace"))]
        if let Serializer::Otlp(serializer) = &mut self.serializer {
            serializer.defer_span_discards();
        }

        let result = encode(self);

        #[cfg(all(feature = "opentelemetry", feature = "typed-trace"))]
        if let Serializer::Otlp(serializer) = &mut self.serializer {
            serializer.finish_span_discards(result.is_ok());
        }

        let count = event_count.saturating_sub(1);
        if result.is_err() && count > 0 {
            emit(ComponentEventsDropped::<UNINTENTIONAL> {
                count,
                reason: "Failed to encode events in batch.",
            });
        }
        result
    }

    /// Encode all events into one payload. Unframed OTLP encoding groups adjacent native logs.
    ///
    /// # Errors
    /// Returns an error if serialization or framing fails and leaves the buffer unchanged.
    pub fn encode_batch_into(
        &mut self,
        events: impl IntoIterator<Item = Event>,
        buffer: &mut BytesMut,
    ) -> Result<(), Error> {
        let mut payload = buffer.split_off(buffer.len());
        #[cfg(feature = "opentelemetry")]
        if let (Framer::Bytes(_), Serializer::Otlp(serializer)) =
            (&self.framer, &mut self.serializer)
        {
            serializer
                .encode_batch(events, &mut payload)
                .map_err(report_serialization_error)?;
            buffer.unsplit(payload);
            return Ok(());
        }

        for event in events {
            self.encode_into(event, &mut payload)?;
        }
        buffer.unsplit(payload);
        Ok(())
    }

    /// Forwards to [`OtlpSerializer::set_allow_empty_trace_output`].
    #[cfg(all(feature = "opentelemetry", feature = "typed-trace"))]
    pub const fn set_allow_empty_otlp_trace_output(&mut self, allow: bool) {
        if let Serializer::Otlp(serializer) = &mut self.serializer {
            serializer.set_allow_empty_trace_output(allow);
        }
    }

    /// Get the framer.
    #[must_use]
    pub const fn framer(&self) -> &Framer {
        &self.framer
    }

    /// Get the serializer.
    #[must_use]
    pub const fn serializer(&self) -> &Serializer {
        &self.serializer
    }

    /// Get the prefix that encloses a batch of events.
    #[must_use]
    pub const fn batch_prefix(&self) -> &[u8] {
        match (&self.framer, &self.serializer) {
            (
                Framer::CharacterDelimited(crate::encoding::CharacterDelimitedEncoder {
                    delimiter: b',',
                }),
                Serializer::Json(_) | Serializer::NativeJson(_),
            ) => b"[",
            _ => &[],
        }
    }

    /// Get the suffix that encloses a batch of events.
    #[must_use]
    pub const fn batch_suffix(&self, empty: bool) -> &[u8] {
        match (&self.framer, &self.serializer, empty) {
            (
                Framer::CharacterDelimited(crate::encoding::CharacterDelimitedEncoder {
                    delimiter: b',',
                }),
                Serializer::Json(_) | Serializer::NativeJson(_),
                _,
            ) => b"]",
            (Framer::NewlineDelimited(_), _, false) => b"\n",
            _ => &[],
        }
    }

    /// Get the HTTP content type.
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match (&self.serializer, &self.framer) {
            (Serializer::Json(_) | Serializer::NativeJson(_), Framer::NewlineDelimited(_)) => {
                "application/x-ndjson"
            }
            (
                Serializer::Gelf(_) | Serializer::Json(_) | Serializer::NativeJson(_),
                Framer::CharacterDelimited(crate::encoding::CharacterDelimitedEncoder {
                    delimiter: b',',
                }),
            ) => "application/json",
            (Serializer::Native(_) | Serializer::Protobuf(_), _) => "application/octet-stream",
            (
                Serializer::Avro(_)
                | Serializer::Cef(_)
                | Serializer::Csv(_)
                | Serializer::Gelf(_)
                | Serializer::Json(_)
                | Serializer::Logfmt(_)
                | Serializer::NativeJson(_)
                | Serializer::RawMessage(_)
                | Serializer::Text(_),
                _,
            ) => "text/plain",
            #[cfg(feature = "syslog")]
            (Serializer::Syslog(_), _) => "text/plain",
            #[cfg(feature = "opentelemetry")]
            (Serializer::Otlp(_), _) => "application/x-protobuf",
        }
    }
}

impl Encoder<()> {
    /// Creates a new `Encoder` with the specified `Serializer` to produce bytes
    /// from a structured event.
    #[must_use]
    pub const fn new(serializer: Serializer) -> Self {
        Self {
            framer: (),
            serializer,
        }
    }

    /// Get the serializer.
    #[must_use]
    pub const fn serializer(&self) -> &Serializer {
        &self.serializer
    }
}

impl tokio_util::codec::Encoder<Event> for Encoder<Framer> {
    type Error = Error;

    fn encode(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        let len = buffer.len();
        let mut payload = buffer.split_off(len);

        #[cfg(all(feature = "opentelemetry", feature = "typed-trace"))]
        let is_trace = matches!(&event, Event::Trace(_));

        self.serialize_at_start(event, &mut payload)?;

        // Skip framing when an opted-in OTLP trace serialized to zero bytes.
        #[cfg(all(feature = "opentelemetry", feature = "typed-trace"))]
        if is_trace && matches!(self.serializer, Serializer::Otlp(_)) && payload.is_empty() {
            buffer.unsplit(payload);
            return Ok(());
        }

        // Frame the serialized event.
        self.framer.encode((), &mut payload).map_err(|error| {
            emit(EncoderFramingError { error: &error });
            Error::FramingError(error)
        })?;

        buffer.unsplit(payload);

        Ok(())
    }
}

impl tokio_util::codec::Encoder<Event> for Encoder<()> {
    type Error = Error;

    fn encode(&mut self, event: Event, buffer: &mut BytesMut) -> Result<(), Self::Error> {
        self.serialize(event, buffer)
    }
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;
    use futures::{SinkExt, StreamExt};
    use tokio_util::codec::FramedWrite;
    use vector_core::event::LogEvent;

    use super::*;
    use crate::encoding::BoxedFramingError;

    #[derive(Debug, Clone)]
    struct ParenEncoder;

    impl ParenEncoder {
        pub(super) const fn new() -> Self {
            Self
        }
    }

    impl tokio_util::codec::Encoder<()> for ParenEncoder {
        type Error = BoxedFramingError;

        fn encode(&mut self, (): (), dst: &mut BytesMut) -> Result<(), Self::Error> {
            dst.reserve(2);
            let inner = dst.split();
            dst.put_u8(b'(');
            dst.unsplit(inner);
            dst.put_u8(b')');
            Ok(())
        }
    }

    #[derive(Debug, Clone)]
    struct ErrorNthEncoder<T>(T, usize, usize)
    where
        T: tokio_util::codec::Encoder<(), Error = BoxedFramingError>;

    impl<T> ErrorNthEncoder<T>
    where
        T: tokio_util::codec::Encoder<(), Error = BoxedFramingError>,
    {
        pub(super) const fn new(encoder: T, n: usize) -> Self {
            Self(encoder, 0, n)
        }
    }

    impl<T> tokio_util::codec::Encoder<()> for ErrorNthEncoder<T>
    where
        T: tokio_util::codec::Encoder<(), Error = BoxedFramingError>,
    {
        type Error = BoxedFramingError;

        fn encode(&mut self, (): (), dst: &mut BytesMut) -> Result<(), Self::Error> {
            self.0.encode((), dst)?;
            let result = if self.1 == self.2 {
                Err(Box::new(std::io::Error::other("error")) as _)
            } else {
                Ok(())
            };
            self.1 += 1;
            result
        }
    }

    #[test]
    fn test_encode_to_bytes_uses_configured_framing() {
        let event = Event::Log(LogEvent::from("foo"));
        let framed = Encoder::<Framer>::default()
            .encode_to_bytes(event.clone())
            .unwrap();
        let unframed = Encoder::<()>::default().encode_to_bytes(event).unwrap();

        assert_eq!(framed.as_ref(), b"foo\n");
        assert_eq!(unframed.as_ref(), b"foo");
    }

    #[test]
    fn test_encode_into_preserves_existing_bytes_on_framing_error() {
        let mut encoder = Encoder::<Framer>::new(
            Framer::Boxed(Box::new(ErrorNthEncoder::new(ParenEncoder::new(), 1))),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let mut buffer = BytesMut::from("prefix");

        encoder
            .encode_into(Event::Log(LogEvent::from("foo")), &mut buffer)
            .unwrap();
        assert_eq!(buffer.as_ref(), b"prefix(foo)");

        let error = encoder
            .encode_into(Event::Log(LogEvent::from("bar")), &mut buffer)
            .unwrap_err();
        assert!(matches!(error, Error::FramingError(_)));
        assert_eq!(buffer.as_ref(), b"prefix(foo)");
    }

    #[tokio::test]
    async fn test_encode_events_sink_empty() {
        let encoder = Encoder::<Framer>::new(
            Framer::Boxed(Box::new(ParenEncoder::new())),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let source = futures::stream::iter(vec![
            Event::Log(LogEvent::from("foo")),
            Event::Log(LogEvent::from("bar")),
            Event::Log(LogEvent::from("baz")),
        ])
        .map(Ok);
        let sink = Vec::new();
        let mut framed = FramedWrite::new(sink, encoder);
        source.forward(&mut framed).await.unwrap();
        let sink = framed.into_inner();
        assert_eq!(sink, b"(foo)(bar)(baz)");
    }

    #[tokio::test]
    async fn test_encode_events_sink_non_empty() {
        let encoder = Encoder::<Framer>::new(
            Framer::Boxed(Box::new(ParenEncoder::new())),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let source = futures::stream::iter(vec![
            Event::Log(LogEvent::from("bar")),
            Event::Log(LogEvent::from("baz")),
            Event::Log(LogEvent::from("bat")),
        ])
        .map(Ok);
        let sink = Vec::from("(foo)");
        let mut framed = FramedWrite::new(sink, encoder);
        source.forward(&mut framed).await.unwrap();
        let sink = framed.into_inner();
        assert_eq!(sink, b"(foo)(bar)(baz)(bat)");
    }

    #[tokio::test]
    async fn test_encode_events_sink_empty_handle_framing_error() {
        let encoder = Encoder::<Framer>::new(
            Framer::Boxed(Box::new(ErrorNthEncoder::new(ParenEncoder::new(), 1))),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let source = futures::stream::iter(vec![
            Event::Log(LogEvent::from("foo")),
            Event::Log(LogEvent::from("bar")),
            Event::Log(LogEvent::from("baz")),
        ])
        .map(Ok);
        let sink = Vec::new();
        let mut framed = FramedWrite::new(sink, encoder);
        assert!(source.forward(&mut framed).await.is_err());
        framed.flush().await.unwrap();
        let sink = framed.into_inner();
        assert_eq!(sink, b"(foo)");
    }

    #[tokio::test]
    async fn test_encode_events_sink_non_empty_handle_framing_error() {
        let encoder = Encoder::<Framer>::new(
            Framer::Boxed(Box::new(ErrorNthEncoder::new(ParenEncoder::new(), 1))),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let source = futures::stream::iter(vec![
            Event::Log(LogEvent::from("bar")),
            Event::Log(LogEvent::from("baz")),
            Event::Log(LogEvent::from("bat")),
        ])
        .map(Ok);
        let sink = Vec::from("(foo)");
        let mut framed = FramedWrite::new(sink, encoder);
        assert!(source.forward(&mut framed).await.is_err());
        framed.flush().await.unwrap();
        let sink = framed.into_inner();
        assert_eq!(sink, b"(foo)(bar)");
    }

    #[tokio::test]
    async fn test_encode_batch_newline() {
        let encoder = Encoder::<Framer>::new(
            Framer::NewlineDelimited(crate::encoding::NewlineDelimitedEncoder::default()),
            crate::encoding::TextSerializerConfig::default()
                .build()
                .into(),
        );
        let source = futures::stream::iter(vec![
            Event::Log(LogEvent::from("bar")),
            Event::Log(LogEvent::from("baz")),
            Event::Log(LogEvent::from("bat")),
        ])
        .map(Ok);
        let sink: Vec<u8> = Vec::new();
        let mut framed = FramedWrite::new(sink, encoder);
        source.forward(&mut framed).await.unwrap();
        let sink = framed.into_inner();
        assert_eq!(sink, b"bar\nbaz\nbat\n");
    }
}
