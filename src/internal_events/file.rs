use vector_lib::{
    NamedInternalEvent,
    configurable::configurable_component,
    gauge,
    internal_event::{GaugeName, InternalEvent, LossyF64},
};

#[cfg(feature = "sources-file")]
pub(crate) use self::file_source::*;
#[cfg(feature = "sinks-file")]
pub(crate) use self::sink::*;
#[cfg(any(feature = "sources-file", feature = "sources-kubernetes_logs"))]
pub(crate) use self::source::*;

/// Configuration of internal metrics for file-based components.
#[configurable_component]
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct FileInternalMetricsConfig {
    /// Whether or not to include the "file" tag on the component's corresponding internal metrics.
    ///
    /// This is useful for distinguishing between different files while monitoring. However, the tag's
    /// cardinality is unbounded.
    #[serde(default = "crate::serde::default_false")]
    pub include_file_tag: bool,
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct FileOpen {
    pub count: usize,
}

impl InternalEvent for FileOpen {
    fn emit(self) {
        gauge!(GaugeName::OpenFiles).set(LossyF64(self.count));
    }
}

/// Number of tracked files currently in the passive "idle" state: checkpoint
/// retained, but no open file handle (see
/// <https://github.com/vectordotdev/vector/issues/3567>). Reported alongside
/// [`FileOpen`] so that the effect of moving idle files out of the "open
/// handle" count is directly observable.
#[derive(Debug, NamedInternalEvent)]
pub(crate) struct FilesIdle {
    pub count: usize,
}

impl InternalEvent for FilesIdle {
    fn emit(self) {
        gauge!(GaugeName::IdleFiles).set(LossyF64(self.count));
    }
}

#[cfg(feature = "sinks-file")]
mod sink {
    use std::borrow::Cow;

    use vector_lib::{
        NamedInternalEvent, counter,
        internal_event::{
            ComponentEventsDropped, CounterName, INTENTIONAL, InternalEvent, UNINTENTIONAL, emit,
            error_stage, error_type,
        },
    };

    use crate::sinks::util::path_confinement::ConfineError;

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileBytesSent<'a> {
        pub byte_size: usize,
        pub file: Cow<'a, str>,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileBytesSent<'_> {
        fn emit(self) {
            trace!(
                message = "Bytes sent.",
                byte_size = %self.byte_size,
                protocol = "file",
                file = %self.file,
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentSentBytesTotal,
                    "protocol" => "file",
                    "file" => self.file.clone().into_owned(),
                )
            } else {
                counter!(
                    CounterName::ComponentSentBytesTotal,
                    "protocol" => "file",
                )
            }
            .increment(self.byte_size as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileIoError<'a, P> {
        pub error: std::io::Error,
        pub code: &'static str,
        pub message: &'static str,
        pub path: &'a P,
        pub dropped_events: usize,
    }

    impl<P: std::fmt::Debug> InternalEvent for FileIoError<'_, P> {
        fn emit(self) {
            error!(
                message = %self.message,
                path = ?self.path,
                error = %self.error,
                error_code = %self.code,
                error_type = error_type::IO_FAILED,
                stage = error_stage::SENDING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => self.code,
                "error_type" => error_type::IO_FAILED,
                "stage" => error_stage::SENDING,
            )
            .increment(1);

            if self.dropped_events > 0 {
                emit(ComponentEventsDropped::<UNINTENTIONAL> {
                    count: self.dropped_events,
                    reason: self.message,
                });
            }
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FilePathOutsideBaseDirError<'a> {
        pub path: &'a std::path::Path,
        pub base_dir: &'a std::path::Path,
        pub error: ConfineError,
    }

    impl InternalEvent for FilePathOutsideBaseDirError<'_> {
        fn emit(self) {
            error!(
                message = "Rendered path is outside the configured base directory; dropping event.",
                path = ?self.path,
                base_dir = ?self.base_dir,
                error = %self.error,
                error_type = error_type::CONFINEMENT_FAILED,
                stage = error_stage::PROCESSING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_type" => error_type::CONFINEMENT_FAILED,
                "stage" => error_stage::PROCESSING,
            )
            .increment(1);
            emit(ComponentEventsDropped::<INTENTIONAL> {
                count: 1,
                reason: "Rendered path outside base_dir.",
            });
        }
    }
}

#[cfg(feature = "sources-file")]
mod file_source {
    use vector_lib::{
        NamedInternalEvent, counter,
        internal_event::{CounterName, InternalEvent},
        json_size::JsonSize,
    };

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileBytesReceived<'a> {
        pub byte_size: usize,
        pub file: &'a str,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileBytesReceived<'_> {
        fn emit(self) {
            trace!(
                message = "Bytes received.",
                byte_size = %self.byte_size,
                protocol = "file",
                file = %self.file,
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentReceivedBytesTotal,
                    "protocol" => "file",
                    "file" => self.file.to_owned()
                )
            } else {
                counter!(
                    CounterName::ComponentReceivedBytesTotal,
                    "protocol" => "file",
                )
            }
            .increment(self.byte_size as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileEventsReceived<'a> {
        pub count: usize,
        pub file: &'a str,
        pub byte_size: JsonSize,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileEventsReceived<'_> {
        fn emit(self) {
            trace!(
                message = "Events received.",
                count = %self.count,
                byte_size = %self.byte_size,
                file = %self.file
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentReceivedEventsTotal,
                    "file" => self.file.to_owned(),
                )
                .increment(self.count as u64);
                counter!(
                    CounterName::ComponentReceivedEventBytesTotal,
                    "file" => self.file.to_owned(),
                )
                .increment(self.byte_size.get() as u64);
            } else {
                counter!(CounterName::ComponentReceivedEventsTotal).increment(self.count as u64);
                counter!(CounterName::ComponentReceivedEventBytesTotal)
                    .increment(self.byte_size.get() as u64);
            }
        }
    }
}

#[cfg(any(feature = "sources-file", feature = "sources-kubernetes_logs"))]
mod source {
    use std::{io::Error, path::Path, time::Duration};

    use bytes::BytesMut;
    use vector_lib::{
        NamedInternalEvent, counter,
        file_source_common::internal_events::FileSourceInternalEvents,
        internal_event::{
            ComponentEventsDropped, CounterName, INTENTIONAL, emit, error_stage, error_type,
        },
    };

    use super::{FileOpen, FilesIdle, InternalEvent};

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileChecksumFailed<'a> {
        pub file: &'a Path,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileChecksumFailed<'_> {
        fn emit(self) {
            warn!(
                message = "Currently ignoring file too small to fingerprint.",
                file = %self.file.display(),
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ChecksumErrorsTotal,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(CounterName::ChecksumErrorsTotal)
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileFingerprintReadError<'a> {
        pub file: &'a Path,
        pub error: Error,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileFingerprintReadError<'_> {
        fn emit(self) {
            error!(
                message = "Failed reading file for fingerprinting.",
                file = %self.file.display(),
                error = %self.error,
                error_code = "reading_fingerprint",
                error_type = error_type::READER_FAILED,
                stage = error_stage::RECEIVING,
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_code" => "reading_fingerprint",
                    "error_type" => error_type::READER_FAILED,
                    "stage" => error_stage::RECEIVING,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_code" => "reading_fingerprint",
                    "error_type" => error_type::READER_FAILED,
                    "stage" => error_stage::RECEIVING,
                )
            }
            .increment(1);
        }
    }

    const DELETION_FAILED: &str = "deletion_failed";

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileDeleteError<'a> {
        pub file: &'a Path,
        pub error: Error,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileDeleteError<'_> {
        fn emit(self) {
            error!(
                message = "Failed in deleting file.",
                file = %self.file.display(),
                error = %self.error,
                error_code = DELETION_FAILED,
                error_type = error_type::COMMAND_FAILED,
                stage = error_stage::RECEIVING,
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "file" => self.file.to_string_lossy().into_owned(),
                    "error_code" => DELETION_FAILED,
                    "error_type" => error_type::COMMAND_FAILED,
                    "stage" => error_stage::RECEIVING,
                )
            } else {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_code" => DELETION_FAILED,
                    "error_type" => error_type::COMMAND_FAILED,
                    "stage" => error_stage::RECEIVING,
                )
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileDeleted<'a> {
        pub file: &'a Path,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileDeleted<'_> {
        fn emit(self) {
            info!(
                message = "File deleted.",
                file = %self.file.display(),
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::FilesDeletedTotal,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(CounterName::FilesDeletedTotal)
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileUnwatched<'a> {
        pub file: &'a Path,
        pub include_file_metric_tag: bool,
        pub reached_eof: bool,
        /// Number of unread bytes, or None when the count cannot be determined.
        /// An unknown count does not imply that no unread bytes remain.
        pub bytes_unread: Option<u64>,
    }

    impl InternalEvent for FileUnwatched<'_> {
        fn emit(self) {
            let reached_eof = if self.reached_eof { "true" } else { "false" };
            info!(
                message = "Stopped watching file.",
                file = %self.file.display(),
                reached_eof,
                bytes_unread = self.bytes_unread,
                bytes_unread_known = self.bytes_unread.is_some(),
            );
            if self.include_file_metric_tag {
                let file_tag = self.file.to_string_lossy().into_owned();
                counter!(
                    CounterName::FilesUnwatchedTotal,
                    "file" => file_tag.clone(),
                    "reached_eof" => reached_eof,
                )
                .increment(1);
                match self.bytes_unread {
                    Some(bytes_unread) => counter!(
                        CounterName::FilesUnwatchedBytesUnreadTotal,
                        "file" => file_tag,
                        "reached_eof" => reached_eof,
                    )
                    .increment(bytes_unread),
                    None => counter!(
                        CounterName::FilesUnwatchedWithUnknownBytesTotal,
                        "file" => file_tag,
                        "reached_eof" => reached_eof,
                    )
                    .increment(1),
                }
            } else {
                counter!(
                    CounterName::FilesUnwatchedTotal,
                    "reached_eof" => reached_eof,
                )
                .increment(1);
                match self.bytes_unread {
                    Some(bytes_unread) => counter!(
                        CounterName::FilesUnwatchedBytesUnreadTotal,
                        "reached_eof" => reached_eof,
                    )
                    .increment(bytes_unread),
                    None => counter!(
                        CounterName::FilesUnwatchedWithUnknownBytesTotal,
                        "reached_eof" => reached_eof,
                    )
                    .increment(1),
                }
            }
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    struct FileWatchError<'a> {
        pub file: &'a Path,
        pub error: Error,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileWatchError<'_> {
        fn emit(self) {
            error!(
                message = "Failed to watch file.",
                error = %self.error,
                error_code = "watching",
                error_type = error_type::COMMAND_FAILED,
                stage = error_stage::RECEIVING,
                file = %self.file.display(),
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_code" => "watching",
                    "error_type" => error_type::COMMAND_FAILED,
                    "stage" => error_stage::RECEIVING,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(
                    CounterName::ComponentErrorsTotal,
                    "error_code" => "watching",
                    "error_type" => error_type::COMMAND_FAILED,
                    "stage" => error_stage::RECEIVING,
                )
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileResumed<'a> {
        pub file: &'a Path,
        pub file_position: u64,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileResumed<'_> {
        fn emit(self) {
            info!(
                message = "Resuming to watch file.",
                file = %self.file.display(),
                file_position = %self.file_position
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::FilesResumedTotal,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(CounterName::FilesResumedTotal)
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileAdded<'a> {
        pub file: &'a Path,
        pub include_file_metric_tag: bool,
    }

    impl InternalEvent for FileAdded<'_> {
        fn emit(self) {
            info!(
                message = "Found new file to watch.",
                file = %self.file.display(),
            );
            if self.include_file_metric_tag {
                counter!(
                    CounterName::FilesAddedTotal,
                    "file" => self.file.to_string_lossy().into_owned(),
                )
            } else {
                counter!(CounterName::FilesAddedTotal)
            }
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileCheckpointed {
        pub count: usize,
        pub duration: Duration,
    }

    impl InternalEvent for FileCheckpointed {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Checkpoint durations never exceed `u64::MAX` milliseconds"
        )]
        fn emit(self) {
            debug!(
                message = "Files checkpointed.",
                count = %self.count,
                duration_ms = self.duration.as_millis() as u64,
            );
            counter!(CounterName::CheckpointsTotal).increment(self.count as u64);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileCheckpointWriteError {
        pub error: Error,
    }

    impl InternalEvent for FileCheckpointWriteError {
        fn emit(self) {
            error!(
                message = "Failed writing checkpoints.",
                error = %self.error,
                error_code = "writing_checkpoints",
                error_type = error_type::WRITER_FAILED,
                stage = error_stage::RECEIVING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "writing_checkpoints",
                "error_type" => error_type::WRITER_FAILED,
                "stage" => error_stage::RECEIVING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct PathGlobbingError<'a> {
        pub path: &'a Path,
        pub error: &'a Error,
    }

    impl InternalEvent for PathGlobbingError<'_> {
        fn emit(self) {
            error!(
                message = "Failed to glob path.",
                error = %self.error,
                error_code = "globbing",
                error_type = error_type::READER_FAILED,
                stage = error_stage::RECEIVING,
                path = %self.path.display(),
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "globbing",
                "error_type" => error_type::READER_FAILED,
                "stage" => error_stage::RECEIVING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileLineTooBigError<'a> {
        pub truncated_bytes: &'a BytesMut,
        pub configured_limit: usize,
        pub encountered_size_so_far: usize,
    }

    impl InternalEvent for FileLineTooBigError<'_> {
        fn emit(self) {
            error!(
                message = "Found line that exceeds max_line_bytes; discarding.",
                truncated_bytes = ?self.truncated_bytes,
                configured_limit = self.configured_limit,
                encountered_size_so_far = self.encountered_size_so_far,
                error_type = error_type::CONDITION_FAILED,
                stage = error_stage::RECEIVING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "reading_line_from_file",
                "error_type" => error_type::CONDITION_FAILED,
                "stage" => error_stage::RECEIVING,
            )
            .increment(1);
            emit(ComponentEventsDropped::<INTENTIONAL> {
                count: 1,
                reason: "Found line that exceeds max_line_bytes; discarding.",
            });
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileWatchEventsOverflowed {}

    impl InternalEvent for FileWatchEventsOverflowed {
        fn emit(self) {
            warn!(
                message = "OS-level file watch event queue overflowed; some file changes may have been missed. Relying on periodic reconciliation to catch up.",
                error_code = "watch_overflow",
                error_type = error_type::READER_FAILED,
                stage = error_stage::RECEIVING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "watch_overflow",
                "error_type" => error_type::READER_FAILED,
                "stage" => error_stage::RECEIVING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileWatchBackendError {
        pub error: String,
    }

    impl InternalEvent for FileWatchBackendError {
        fn emit(self) {
            error!(
                message = "OS-level file watch backend failed. Falling back to periodic reconciliation until watching is re-established.",
                error = %self.error,
                error_code = "watch_backend_failed",
                error_type = error_type::COMMAND_FAILED,
                stage = error_stage::RECEIVING,
            );
            counter!(
                CounterName::ComponentErrorsTotal,
                "error_code" => "watch_backend_failed",
                "error_type" => error_type::COMMAND_FAILED,
                "stage" => error_stage::RECEIVING,
            )
            .increment(1);
        }
    }

    #[derive(Debug, NamedInternalEvent)]
    pub(crate) struct FileWatchDirectories {
        pub count: usize,
    }

    impl InternalEvent for FileWatchDirectories {
        fn emit(self) {
            debug!(
                message = "Watching directories for file system events.",
                count = %self.count,
            );
        }
    }

    #[derive(Clone)]
    pub(crate) struct FileSourceInternalEventsEmitter {
        pub include_file_metric_tag: bool,
    }

    impl FileSourceInternalEvents for FileSourceInternalEventsEmitter {
        fn emit_file_added(&self, file: &Path) {
            emit(FileAdded {
                file,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_resumed(&self, file: &Path, file_position: u64) {
            emit(FileResumed {
                file,
                file_position,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_watch_error(&self, file: &Path, error: Error) {
            emit(FileWatchError {
                file,
                error,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_unwatched(&self, file: &Path, reached_eof: bool, bytes_unread: Option<u64>) {
            emit(FileUnwatched {
                file,
                include_file_metric_tag: self.include_file_metric_tag,
                reached_eof,
                bytes_unread,
            });
        }

        fn emit_file_deleted(&self, file: &Path) {
            emit(FileDeleted {
                file,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_delete_error(&self, file: &Path, error: Error) {
            emit(FileDeleteError {
                file,
                error,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_fingerprint_read_error(&self, file: &Path, error: Error) {
            emit(FileFingerprintReadError {
                file,
                error,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_checksum_failed(&self, file: &Path) {
            emit(FileChecksumFailed {
                file,
                include_file_metric_tag: self.include_file_metric_tag,
            });
        }

        fn emit_file_checkpointed(&self, count: usize, duration: Duration) {
            emit(FileCheckpointed { count, duration });
        }

        fn emit_file_checkpoint_write_error(&self, error: Error) {
            emit(FileCheckpointWriteError { error });
        }

        fn emit_files_open(&self, count: usize) {
            emit(FileOpen { count });
        }

        fn emit_files_idle(&self, count: usize) {
            emit(FilesIdle { count });
        }

        fn emit_path_globbing_failed(&self, path: &Path, error: &Error) {
            emit(PathGlobbingError { path, error });
        }

        fn emit_file_line_too_long(
            &self,
            truncated_bytes: &bytes::BytesMut,
            configured_limit: usize,
            encountered_size_so_far: usize,
        ) {
            emit(FileLineTooBigError {
                truncated_bytes,
                configured_limit,
                encountered_size_so_far,
            });
        }

        fn emit_file_watch_events_overflowed(&self) {
            emit(FileWatchEventsOverflowed {});
        }

        fn emit_file_watch_backend_error(&self, error: &Error) {
            emit(FileWatchBackendError {
                error: error.to_string(),
            });
        }

        fn emit_file_watch_directories(&self, count: usize) {
            emit(FileWatchDirectories { count });
        }
    }

    #[cfg(test)]
    mod tests {
        use vector_lib::{event::MetricValue, metrics::Controller};

        use super::*;

        #[test]
        fn file_unwatched_metrics_distinguish_known_and_unknown_bytes() {
            vector_lib::metrics::init_test();
            let controller = Controller::get().unwrap();
            let file = Path::new("unwatched.log");

            for include_file_metric_tag in [false, true] {
                for reached_eof in [false, true] {
                    for (bytes_unread, expected_name, expected_value) in [
                        (Some(12), "files_unwatched_bytes_unread_total", 24.0),
                        (Some(0), "files_unwatched_bytes_unread_total", 0.0),
                        (None, "files_unwatched_with_unknown_bytes_total", 2.0),
                    ] {
                        controller.reset();
                        let emitter = FileSourceInternalEventsEmitter {
                            include_file_metric_tag,
                        };
                        for _ in 0..2 {
                            emitter.emit_file_unwatched(file, reached_eof, bytes_unread);
                        }
                        let metrics = controller.capture_metrics();
                        let counters: Vec<_> = metrics
                            .iter()
                            .filter(|metric| metric.name().starts_with("files_unwatched"))
                            .collect();
                        // The alternate size counter must be absent, so unknown
                        // measurements cannot masquerade as known zero-byte samples.
                        assert_eq!(counters.len(), 2);
                        for (name, value) in [
                            ("files_unwatched_total", 2.0),
                            (expected_name, expected_value),
                        ] {
                            let metric = counters
                                .iter()
                                .find(|metric| metric.name() == name)
                                .unwrap_or_else(|| panic!("missing counter {name}"));
                            assert_eq!(metric.value(), &MetricValue::Counter { value });
                            let tags = metric.tags().unwrap();
                            assert_eq!(
                                tags.get("reached_eof"),
                                Some(if reached_eof { "true" } else { "false" }),
                            );
                            assert_eq!(
                                tags.get("file"),
                                include_file_metric_tag.then_some("unwatched.log"),
                            );
                        }
                    }
                }
            }
        }
    }
}
