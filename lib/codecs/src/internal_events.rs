//! Internal events for codecs.

use tracing::error;
use vector_common::{
    counter,
    internal_event::{
        ComponentEventsDropped, CounterName, InternalEvent, UNINTENTIONAL, emit, error_stage,
        error_type,
    },
};
use vector_common_macros::NamedInternalEvent;

#[derive(Debug, NamedInternalEvent)]
/// Emitted when a decoder framing error occurs.
pub struct DecoderFramingError<E> {
    /// The framing error that occurred.
    pub error: E,
}

impl<E: std::fmt::Display> InternalEvent for DecoderFramingError<E> {
    fn emit(self) {
        error!(
            message = "Failed framing bytes.",
            error = %self.error,
            error_code = "decoder_frame",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "decoder_frame",
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
/// Emitted when a decoder discards a frame that exceeds the configured maximum length.
pub struct DecoderFrameTooLongError {
    /// The length of the discarded frame in bytes, not including the delimiter.
    pub length: usize,
    /// The configured maximum frame length in bytes.
    pub max_length: usize,
}

impl InternalEvent for DecoderFrameTooLongError {
    fn emit(self) {
        error!(
            message = "Discarding frame larger than max_length.",
            length = self.length,
            max_length = self.max_length,
            error_code = "decoder_frame_too_long",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "decoder_frame_too_long",
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
/// Emitted when a decoder fails to deserialize a frame.
pub struct DecoderDeserializeError<'a> {
    /// The deserialize error that occurred.
    pub error: &'a vector_common::Error,
}

impl InternalEvent for DecoderDeserializeError<'_> {
    fn emit(self) {
        error!(
            message = "Failed deserializing frame.",
            error = %self.error,
            error_code = "decoder_deserialize",
            error_type = error_type::PARSER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "decoder_deserialize",
            "error_type" => error_type::PARSER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
/// Emitted when an encoder framing error occurs.
pub struct EncoderFramingError<'a> {
    /// The framing error that occurred.
    pub error: &'a crate::encoding::BoxedFramingError,
}

impl InternalEvent for EncoderFramingError<'_> {
    fn emit(self) {
        let reason = "Failed framing bytes.";
        error!(
            message = reason,
            error = %self.error,
            error_code = "encoder_frame",
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "encoder_frame",
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
        emit(ComponentEventsDropped::<UNINTENTIONAL> { count: 1, reason });
    }
}

#[derive(Debug, NamedInternalEvent)]
/// Emitted when an encoder fails to serialize a frame.
pub struct EncoderSerializeError<'a> {
    /// The serialization error that occurred.
    pub error: &'a vector_common::Error,
}

impl InternalEvent for EncoderSerializeError<'_> {
    fn emit(self) {
        const SERIALIZE_REASON: &str = "Failed serializing frame.";
        error!(
            message = SERIALIZE_REASON,
            error = %self.error,
            error_code = "encoder_serialize",
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "encoder_serialize",
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count: 1,
            reason: SERIALIZE_REASON,
        });
    }
}

#[cfg(feature = "typed-trace")]
#[derive(Debug, NamedInternalEvent)]
/// Emitted when typed OTLP trace encoding drops or normalizes part of an event and still
/// encodes what remains.
pub struct OtlpTraceConversionError<'a> {
    /// The reported issue. Its error code and drop decision are derived from it.
    pub issue: vector_core::event::typed_trace::TraceConversionIssue<'a>,
    /// Accumulates span discards until the batch's encoding result is known.
    pub(crate) deferred_discards: Option<&'a mut usize>,
}

#[cfg(feature = "typed-trace")]
impl InternalEvent for OtlpTraceConversionError<'_> {
    fn emit(self) {
        let error_code = conversion_error_code(&self.issue);
        error!(
            message = "Dropped or normalized a value while encoding an OTLP trace.",
            error_code,
            error_type = error_type::CONVERSION_FAILED,
            stage = error_stage::SENDING,
            issue = ?self.issue,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => error_code,
            "error_type" => error_type::CONVERSION_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
        if drops_span(&self.issue) {
            match self.deferred_discards {
                Some(count) => *count += 1,
                None => report_otlp_trace_discards(1),
            }
        }
    }
}

#[cfg(feature = "typed-trace")]
pub(crate) fn report_otlp_trace_discards(count: usize) {
    if count > 0 {
        emit(ComponentEventsDropped::<UNINTENTIONAL> {
            count,
            reason: "Dropped spans while encoding OTLP traces.",
        });
    }
}

/// Bounded `error_code` for one conversion issue. Field names stay out of the metric tags.
#[cfg(feature = "typed-trace")]
fn conversion_error_code(
    issue: &vector_core::event::typed_trace::TraceConversionIssue<'_>,
) -> &'static str {
    use vector_core::event::typed_trace::{IdField, TraceConversionIssue};

    match issue {
        TraceConversionIssue::RejectedSpan {
            field: IdField::TraceId,
            ..
        }
        | TraceConversionIssue::DroppedLink {
            field: IdField::TraceId,
            ..
        } => "invalid_trace_id",
        TraceConversionIssue::RejectedSpan {
            field: IdField::SpanId | IdField::ParentSpanId,
            ..
        }
        | TraceConversionIssue::DroppedLink {
            field: IdField::SpanId | IdField::ParentSpanId,
            ..
        } => "invalid_span_id",
        TraceConversionIssue::MalformedGrouping => "discarded_span",
        TraceConversionIssue::DiscardedGrouping | TraceConversionIssue::EmptyEvent => {
            "discarded_empty_chunk"
        }
        TraceConversionIssue::UnrepresentableChunkContext
        | TraceConversionIssue::MalformedField { .. }
        | TraceConversionIssue::UnmappedField { .. } => "legacy_layout_error",
        TraceConversionIssue::MalformedEvent => "discarded_event",
        TraceConversionIssue::MalformedAttribute => "invalid_attribute_value",
        TraceConversionIssue::DuplicateAttribute { .. } => "duplicate_attribute",
        TraceConversionIssue::AttributeCollision { .. } => "attribute_collision",
        TraceConversionIssue::InvalidReservedAttribute { .. } => "invalid_reserved_attribute",
        TraceConversionIssue::ConflictingChunkContext { .. } => "conflicting_chunk_context",
        TraceConversionIssue::NonconformingStatus => "nonconforming_status",
        TraceConversionIssue::ReversedSpanTimestamps => "reversed_span_timestamps",
        TraceConversionIssue::ClampedTimestamp => "timestamp_clamped",
    }
}

/// A rejected span or malformed grouping removes span data from the encoded request.
#[cfg(feature = "typed-trace")]
fn drops_span(issue: &vector_core::event::typed_trace::TraceConversionIssue<'_>) -> bool {
    matches!(
        issue,
        vector_core::event::typed_trace::TraceConversionIssue::RejectedSpan { .. }
            | vector_core::event::typed_trace::TraceConversionIssue::MalformedGrouping
    )
}

#[derive(Debug, NamedInternalEvent)]
/// Emitted when writing encoded bytes fails.
pub struct EncoderWriteError<'a, E> {
    /// The write error that occurred.
    pub error: &'a E,
    /// The number of events dropped by the failed write.
    pub count: usize,
}

impl<E: std::fmt::Display> InternalEvent for EncoderWriteError<'_, E> {
    fn emit(self) {
        let reason = "Failed writing bytes.";
        error!(
            message = reason,
            error = %self.error,
            error_type = error_type::IO_FAILED,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
        if self.count > 0 {
            emit(ComponentEventsDropped::<UNINTENTIONAL> {
                count: self.count,
                reason,
            });
        }
    }
}

#[cfg(feature = "arrow")]
#[derive(Debug, NamedInternalEvent)]
/// Emitted when encoding violates a schema constraint.
pub struct EncoderNullConstraintError<'a> {
    /// The schema constraint error that occurred.
    pub error: &'a vector_common::Error,
}

#[cfg(feature = "arrow")]
impl InternalEvent for EncoderNullConstraintError<'_> {
    fn emit(self) {
        error!(
            message = "Schema constraint violation.",
            error = %self.error,
            error_code = "encoding_null_constraint",
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "encoding_null_constraint",
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}

#[cfg(feature = "arrow")]
#[derive(Debug, NamedInternalEvent)]
/// Emitted when Arrow record batch construction fails (e.g. schema decoder build,
/// JSON-to-Arrow decoding such as type mismatches).
pub struct EncoderRecordBatchError<'a, E> {
    /// The encoding error that occurred.
    pub error: &'a E,
    /// Stable error code identifying the failure mode.
    pub error_code: &'static str,
}

#[cfg(feature = "arrow")]
impl<E: std::fmt::Display> InternalEvent for EncoderRecordBatchError<'_, E> {
    fn emit(self) {
        error!(
            message = "Failed to build Arrow record batch.",
            error = %self.error,
            error_code = self.error_code,
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => self.error_code,
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}

#[cfg(feature = "parquet")]
#[derive(NamedInternalEvent)]
pub(crate) struct SchemaGenerationError<'a> {
    pub error: &'a arrow::error::ArrowError,
}

#[cfg(feature = "parquet")]
impl InternalEvent for SchemaGenerationError<'_> {
    fn emit(self) {
        error!(
            message = "Could not generate schema for batched events",
            error = %self.error,
            error_code = "parquet_schema_generation_failed",
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
            internal_log_rate_limit = false,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "parquet_schema_generation_failed",
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}

#[cfg(feature = "parquet")]
#[derive(NamedInternalEvent)]
pub(crate) struct ArrowWriterError<'a> {
    pub error: &'a parquet::errors::ParquetError,
}

#[cfg(feature = "parquet")]
impl InternalEvent for ArrowWriterError<'_> {
    fn emit(self) {
        error!(
            message = "Failed to write record batch with ArrowWriter.",
            error = %self.error,
            error_code = "parquet_arrow_writer_failed",
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
            internal_log_rate_limit = false,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "parquet_arrow_writer_failed",
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}

#[cfg(feature = "parquet")]
#[derive(NamedInternalEvent)]
pub(crate) struct JsonSerializationError<'a> {
    pub error: &'a serde_json::Error,
}

#[cfg(feature = "parquet")]
impl InternalEvent for JsonSerializationError<'_> {
    fn emit(self) {
        error!(
            message = "Could not serialize event to JSON.",
            error = %self.error,
            error_type = error_type::ENCODER_FAILED,
            stage = error_stage::SENDING,
            internal_log_rate_limit = true,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::ENCODER_FAILED,
            "stage" => error_stage::SENDING,
        )
        .increment(1);
    }
}
