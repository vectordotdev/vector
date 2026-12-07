#[cfg(feature = "sources-aws_s3")]
pub(crate) use s3::*;
use vector_lib::counter;
#[cfg(any(feature = "sources-aws_s3", feature = "sources-aws_sqs"))]
use vector_lib::{
    NamedInternalEvent,
    internal_event::{CounterName, InternalEvent, error_stage, error_type},
};

#[cfg(feature = "sources-aws_s3")]
mod s3 {
    use std::time::Duration;

    use aws_sdk_sqs::types::{
        BatchResultErrorEntry, DeleteMessageBatchRequestEntry, DeleteMessageBatchResultEntry,
        SendMessageBatchRequestEntry, SendMessageBatchResultEntry,
    };
    use vector_lib::histogram;
    use vector_lib::internal_event::HistogramName;

    use super::{CounterName, InternalEvent, NamedInternalEvent, counter, error_stage, error_type};
    use crate::sources::aws_s3::sqs::ProcessingError;

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct S3ObjectProcessingSucceeded<'a> {
        pub bucket: &'a str,
        pub duration: Duration,
    }

    impl InternalEvent for S3ObjectProcessingSucceeded<'_> {
        fn emit(self) {
            debug!(
                message = "S3 object processing succeeded.",
                bucket = %self.bucket,
                duration_ms = %self.duration.as_millis(),
            );
            histogram!(
                HistogramName::S3ObjectProcessingSucceededDurationSeconds,
                "bucket" => self.bucket.to_owned(),
            )
            .record(self.duration);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct S3ObjectProcessingFailed<'a> {
        pub bucket: &'a str,
        pub duration: Duration,
    }

    impl InternalEvent for S3ObjectProcessingFailed<'_> {
        fn emit(self) {
            debug!(
                message = "S3 object processing failed.",
                bucket = %self.bucket,
                duration_ms = %self.duration.as_millis(),
            );
            histogram!(
                HistogramName::S3ObjectProcessingFailedDurationSeconds,
                "bucket" => self.bucket.to_owned(),
            )
            .record(self.duration);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageProcessingError<'a> {
        pub message_id: &'a str,
        pub error: &'a ProcessingError,
    }

    impl InternalEvent for SqsMessageProcessingError<'_> {
        fn emit(self) {
            error!(
                message = "Failed to process SQS message.",
                message_id = %self.message_id,
                error = %self.error,
                error_code = "failed_processing_sqs_message",
                error_type = error_type::PARSER_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "failed_processing_sqs_message",
                "error_type" => error_type::PARSER_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageDeleteSucceeded {
        pub message_ids: Vec<DeleteMessageBatchResultEntry>,
    }

    impl InternalEvent for SqsMessageDeleteSucceeded {
        fn emit(self) {
            trace!(message = "Deleted SQS message(s).",
            message_ids = %self.message_ids.iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>()
                .join(", "));
            counter!(CounterName::SqsMessageDeleteSucceededTotal)
                .increment(self.message_ids.len() as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageDeletePartialError {
        pub entries: Vec<BatchResultErrorEntry>,
    }

    impl InternalEvent for SqsMessageDeletePartialError {
        fn emit(self) {
            error!(
                message = "Deletion of SQS message(s) failed.",
                message_ids = %self.entries.iter()
                    .map(|x| format!("{}/{}", x.id, x.code))
                    .collect::<Vec<_>>()
                    .join(", "),
                error_code = "failed_deleting_some_sqs_messages",
                error_type = error_type::ACKNOWLEDGMENT_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "failed_deleting_some_sqs_messages",
                "error_type" => error_type::ACKNOWLEDGMENT_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageDeleteBatchError<E> {
        pub entries: Vec<DeleteMessageBatchRequestEntry>,
        pub error: E,
    }

    impl<E: std::fmt::Display> InternalEvent for SqsMessageDeleteBatchError<E> {
        fn emit(self) {
            error!(
                message = "Deletion of SQS message(s) failed.",
                message_ids = %self.entries.iter()
                    .map(|x| x.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                error = %self.error,
                error_code = "failed_deleting_all_sqs_messages",
                error_type = error_type::ACKNOWLEDGMENT_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "failed_deleting_all_sqs_messages",
                "error_type" => error_type::ACKNOWLEDGMENT_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageSentSucceeded {
        pub message_ids: Vec<SendMessageBatchResultEntry>,
    }

    impl InternalEvent for SqsMessageSentSucceeded {
        fn emit(self) {
            trace!(message = "Deferred SQS message(s).",
            message_ids = %self.message_ids.iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>()
                .join(", "));
            counter!(CounterName::SqsMessageDeferSucceededTotal)
                .increment(self.message_ids.len() as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageSentPartialError {
        pub entries: Vec<BatchResultErrorEntry>,
    }

    impl InternalEvent for SqsMessageSentPartialError {
        fn emit(self) {
            error!(
                message = "Sending of deferred SQS message(s) failed.",
                message_ids = %self.entries.iter()
                    .map(|x| format!("{}/{}", x.id, x.code))
                    .collect::<Vec<_>>()
                    .join(", "),
                error_code = "failed_deferring_some_sqs_messages",
                error_type = error_type::ACKNOWLEDGMENT_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "failed_deferring_some_sqs_messages",
                "error_type" => error_type::ACKNOWLEDGMENT_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageSendBatchError<E> {
        pub entries: Vec<SendMessageBatchRequestEntry>,
        pub error: E,
    }

    impl<E: std::fmt::Display> InternalEvent for SqsMessageSendBatchError<E> {
        fn emit(self) {
            error!(
                message = "Sending of deferred SQS message(s) failed.",
                message_ids = %self.entries.iter()
                    .map(|x| x.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                error = %self.error,
                error_code = "failed_deferring_all_sqs_messages",
                error_type = error_type::ACKNOWLEDGMENT_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "failed_deferring_all_sqs_messages",
                "error_type" => error_type::ACKNOWLEDGMENT_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageReceiveSucceeded {
        pub count: usize,
    }

    impl InternalEvent for SqsMessageReceiveSucceeded {
        fn emit(self) {
            trace!(message = "Received SQS messages.", count = %self.count);
            counter!(CounterName::SqsMessageReceiveSucceededTotal).increment(1);
            counter!(CounterName::SqsMessageReceivedMessagesTotal).increment(self.count as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsMessageProcessingSucceeded<'a> {
        pub message_id: &'a str,
    }

    impl InternalEvent for SqsMessageProcessingSucceeded<'_> {
        fn emit(self) {
            trace!(message = "Processed SQS message successfully.", message_id = %self.message_id);
            counter!(CounterName::SqsMessageProcessingSucceededTotal).increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct SqsS3EventRecordInvalidEventIgnored<'a> {
        pub bucket: &'a str,
        pub key: &'a str,
        pub kind: &'a str,
        pub name: &'a str,
    }

    impl InternalEvent for SqsS3EventRecordInvalidEventIgnored<'_> {
        fn emit(self) {
            warn!(message = "Ignored S3 record in SQS message for an event that was not ObjectCreated.",
                bucket = %self.bucket, key = %self.key, kind = %self.kind, name = %self.name);
            counter!(CounterName::SqsS3EventRecordIgnoredTotal, "ignore_type" => "invalid_event_kind")
                .increment(1);
        }
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct SqsMessageReceiveError<'a, E> {
    pub error: &'a E,
}

impl<E: std::fmt::Display> InternalEvent for SqsMessageReceiveError<'_, E> {
    fn emit(self) {
        error!(
            message = "Failed to fetch SQS events.",
            error = %self.error,
            error_code = "failed_fetching_sqs_events",
            error_type = error_type::REQUEST_FAILED,
            stage = error_stage::RECEIVING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "failed_fetching_sqs_events",
            "error_type" => error_type::REQUEST_FAILED,
            "stage" => error_stage::RECEIVING,
        )
        .increment(1);
    }
}

// AWS SQS source

#[cfg(feature = "sources-aws_sqs")]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct SqsVisibilityRenewalError<'a> {
    pub code: &'a str,
}

#[cfg(feature = "sources-aws_sqs")]
impl InternalEvent for SqsVisibilityRenewalError<'_> {
    fn emit(self) {
        error!(
            message =
                "Failed to renew SQS message visibility; unfinished messages may be redelivered.",
            error = self.code,
            error_code = "failed_renewing_sqs_visibility",
            error_type = error_type::REQUEST_FAILED,
            stage = error_stage::PROCESSING,
            internal_log_rate_limit = true,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_code" => "failed_renewing_sqs_visibility",
            "error_type" => error_type::REQUEST_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}

#[cfg(feature = "sources-aws_sqs")]
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct SqsMessageDeleteError<'a, E> {
    pub error: &'a E,
}

#[cfg(feature = "sources-aws_sqs")]
impl<E: std::fmt::Display> InternalEvent for SqsMessageDeleteError<'_, E> {
    fn emit(self) {
        error!(
            message = "Failed to delete SQS events.",
            error = %self.error,
            error_type = error_type::WRITER_FAILED,
            stage = error_stage::PROCESSING,
        );
        counter!(
            CounterName::ComponentErrorsTotal,
            "error_type" => error_type::WRITER_FAILED,
            "stage" => error_stage::PROCESSING,
        )
        .increment(1);
    }
}
