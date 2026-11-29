use std::{collections::HashSet, future, path::PathBuf, time::Duration};

use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt, TryFutureExt, future::BoxFuture};
use tokio::sync::oneshot;
use tracing::{Instrument, Span};
use vector_lib::{
    file_source::{
        file_server::{FileServer, Line, calculate_ignore_before},
        paths_provider::{Glob, MatchOptions},
    },
    file_source_common::{
        Checkpointer, FileFingerprint, FingerprintStrategy, Fingerprinter, ReadFrom,
    },
    finalizer::OrderedFinalizer,
    internal_event::emit,
};

use crate::{
    SourceSender,
    event::{BatchNotifier, BatchStatus, LogEvent},
    internal_events::{
        FileBytesReceived, FileOpen, FileSourceInternalEventsEmitter, StreamClosedError,
    },
    shutdown::ShutdownSignal,
};

#[derive(Debug)]
struct FinalizerEntry {
    file_id: FileFingerprint,
    offset: u64,
}

/// Configuration options shared by file-tailing sources built on [`FileServer`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "Mirrors the shared file server configuration flags."
)]
pub(crate) struct FileServerOptions {
    pub(crate) include: Vec<PathBuf>,
    pub(crate) exclude: Vec<PathBuf>,
    pub(crate) ignore_checkpoints: bool,
    pub(crate) read_from: ReadFrom,
    pub(crate) ignore_older_secs: Option<u64>,
    pub(crate) max_line_bytes: usize,
    pub(crate) fingerprint_max_bytes: usize,
    pub(crate) max_read_bytes: usize,
    pub(crate) glob_minimum_cooldown: Duration,
    pub(crate) fingerprint: FingerprintStrategy,
    pub(crate) ignore_not_found: bool,
    pub(crate) oldest_first: bool,
    pub(crate) remove_after_secs: Option<u64>,
    pub(crate) line_delimiter: Bytes,
    pub(crate) rotate_wait: Duration,
    pub(crate) include_file_metric_tag: bool,
}

pub(crate) type LineStream = Box<dyn Stream<Item = Line> + Send + std::marker::Unpin>;

fn setup_acknowledgements(
    acknowledgements: bool,
    checkpointer: &Checkpointer,
    shutdown: &ShutdownSignal,
) -> (
    Option<OrderedFinalizer<FinalizerEntry>>,
    BoxFuture<'static, ()>,
) {
    if acknowledgements {
        // The shutdown sent in to the finalizer is the global
        // shutdown handle used to tell it to stop accepting new batch
        // statuses and just wait for the remaining acks to come in.
        let (finalizer, mut ack_stream) = OrderedFinalizer::<FinalizerEntry>::new(None);

        // We set up a separate shutdown signal to tie together the
        // finalizer and the checkpoint writer task in the file
        // server, to make it continue to write out updated
        // checkpoints until all the acks have come in.
        let (send_shutdown, shutdown2) = oneshot::channel::<()>();
        let checkpoints = checkpointer.view();
        crate::spawn_in_current_span(async move {
            // Once a batch for a file fails, later deliveries for that file must not
            // advance its checkpoint past the failed offset.
            let mut failed_files = HashSet::new();
            while let Some((status, entry)) = ack_stream.next().await {
                if status != BatchStatus::Delivered {
                    failed_files.insert(entry.file_id);
                } else if !failed_files.contains(&entry.file_id) {
                    checkpoints.update(entry.file_id, entry.offset);
                }
            }
            send_shutdown.send(())
        });
        (Some(finalizer), shutdown2.map(|_| ()).boxed())
    } else {
        // When not dealing with end-to-end acknowledgements, just
        // clone the global shutdown to stop the checkpoint writer.
        (None, shutdown.clone().map(|_| ()).boxed())
    }
}

fn build_glob_paths_provider(
    options: &FileServerOptions,
    emitter: FileSourceInternalEventsEmitter,
) -> crate::Result<Glob<FileSourceInternalEventsEmitter>> {
    if options.include.is_empty() {
        return Err(
            "`include` configuration option must contain at least one file pattern.".into(),
        );
    }

    for (field, patterns) in [
        ("include", options.include.as_slice()),
        ("exclude", options.exclude.as_slice()),
    ] {
        for pattern in patterns {
            let pattern_str = pattern.to_str().ok_or_else(|| {
                format!(
                    "Glob pattern `{}` in `{field}` is not valid UTF-8.",
                    pattern.display()
                )
            })?;
            glob::Pattern::new(pattern_str).map_err(|error| {
                format!("Invalid glob pattern `{pattern_str}` in `{field}`: {error}.")
            })?;
        }
    }

    let exclude_patterns = options
        .exclude
        .iter()
        .map(|path_buf| path_buf.iter().collect::<PathBuf>())
        .collect::<Vec<PathBuf>>();

    Glob::new(
        &options.include,
        &exclude_patterns,
        MatchOptions::default(),
        emitter,
    )
    .ok_or("Invalid glob pattern in `include` or `exclude`.")
    .map_err(Into::into)
}

/// Builds a file-tailing [`crate::sources::Source`] backed by [`FileServer`].
///
/// `map_line` returning `None` drops the line but still advances its checkpoint,
/// with or without acknowledgements.
///
/// # Errors
///
/// Returns an error if `include` is empty or a glob pattern is invalid.
pub(crate) fn build_file_source_with_stream<T, F>(
    options: FileServerOptions,
    data_dir: PathBuf,
    shutdown: ShutdownSignal,
    mut out: SourceSender,
    acknowledgements: bool,
    transform_stream: T,
    mut map_line: F,
) -> crate::Result<crate::sources::Source>
where
    T: FnOnce(LineStream) -> LineStream + Send + 'static,
    F: FnMut(Line) -> Option<LogEvent> + Send + 'static,
{
    let emitter = FileSourceInternalEventsEmitter {
        include_file_metric_tag: options.include_file_metric_tag,
    };
    let paths_provider = build_glob_paths_provider(&options, emitter.clone())?;

    let checkpointer = Checkpointer::new(&data_dir);
    let (finalizer, shutdown_checkpointer) =
        setup_acknowledgements(acknowledgements, &checkpointer, &shutdown);
    let checkpoints = checkpointer.view();

    let include = options.include;
    let exclude = options.exclude;
    let include_file_metric_tag = options.include_file_metric_tag;

    let file_server = FileServer {
        paths_provider,
        max_read_bytes: options.max_read_bytes,
        ignore_checkpoints: options.ignore_checkpoints,
        read_from: options.read_from,
        ignore_before: calculate_ignore_before(options.ignore_older_secs),
        max_line_bytes: options.max_line_bytes,
        line_delimiter: options.line_delimiter,
        data_dir,
        glob_minimum_cooldown: options.glob_minimum_cooldown,
        fingerprinter: Fingerprinter::new(
            options.fingerprint,
            options.fingerprint_max_bytes,
            options.ignore_not_found,
        ),
        oldest_first: options.oldest_first,
        remove_after: options.remove_after_secs.map(Duration::from_secs),
        emitter,
        rotate_wait: options.rotate_wait,
    };

    Ok(crate::sources::opaque_source(async move {
        info!(message = "Starting file server.", include = ?include, exclude = ?exclude);

        // sizing here is just a guess
        let (tx, rx) = futures::channel::mpsc::channel::<Vec<Line>>(2);
        let rx = rx.map(futures::stream::iter).flatten().map(move |line| {
            emit(FileBytesReceived {
                byte_size: line.text.len(),
                file: &line.filename,
                include_file_metric_tag,
            });
            line
        });

        let messages = transform_stream(Box::new(rx));

        // Once file server ends this will run until it has finished processing remaining
        // logs in the queue.
        let span = Span::current();
        let mut messages = messages.filter_map(move |line| {
            let file_id = line.file_id;
            let offset = line.end_offset;
            let event = map_line(line);

            let maybe_event = if let Some(finalizer) = &finalizer {
                let (batch, receiver) = BatchNotifier::new_with_receiver();
                // A notifier dropped with no attached events resolves as Delivered, so
                // lines skipped by `map_line` still advance the checkpoint in order.
                let event = event.map(|e| e.with_batch_notifier(&batch));
                drop(batch);
                let entry = FinalizerEntry { file_id, offset };
                // checkpoints.update will be called from ack_stream's thread
                finalizer.add(entry, receiver);
                event
            } else {
                checkpoints.update(file_id, offset);
                event
            };

            future::ready(maybe_event)
        });
        tokio::spawn(async move {
            if let Ok(()) = out
                .send_event_stream(&mut messages)
                .instrument(span.or_current())
                .await
            {
                debug!("Finished sending.");
            } else {
                let (count, _) = messages.size_hint();
                emit(StreamClosedError { count });
            }
        });

        let span = info_span!("file_server");
        tokio::task::spawn_blocking(move || {
            let _enter = span.enter();
            let rt = tokio::runtime::Handle::current();
            let result =
                rt.block_on(file_server.run(tx, shutdown, shutdown_checkpointer, checkpointer));
            emit(FileOpen { count: 0 });
            // Panic if we encounter any error originating from the file server.
            // We're at the `spawn_blocking` call, the panic will be caught and
            // passed to the `JoinHandle` error, similar to the usual threads.
            result.expect("file server exited with an error");
        })
        .map_err(|error| error!(message="File server unexpectedly stopped.", %error, internal_log_rate_limit = false))
        .await
    }))
}

#[cfg(test)]
mod tests {
    use vector_lib::file_source_common::{Checkpointer, FileFingerprint};

    use super::{FinalizerEntry, setup_acknowledgements};
    use crate::{
        event::{BatchNotifier, EventFinalizer, EventStatus},
        shutdown::ShutdownSignal,
    };

    #[tokio::test]
    async fn acknowledgements_do_not_advance_checkpoint_past_failed_batch() {
        let data_dir = tempfile::tempdir().unwrap();
        let checkpointer = Checkpointer::new(data_dir.path());
        let (finalizer, shutdown_checkpointer) =
            setup_acknowledgements(true, &checkpointer, &ShutdownSignal::noop());
        let finalizer = finalizer.expect("acknowledgements are enabled");

        let file_a = FileFingerprint::FirstLinesChecksum(1);
        let file_b = FileFingerprint::FirstLinesChecksum(2);
        let file_c = FileFingerprint::FirstLinesChecksum(3);

        for (file_id, offset, status) in [
            (file_a, 50, EventStatus::Delivered),
            (file_b, 30, EventStatus::Errored),
            (file_a, 100, EventStatus::Rejected),
            (file_c, 80, EventStatus::Delivered),
            (file_b, 60, EventStatus::Delivered),
            (file_a, 120, EventStatus::Delivered),
        ] {
            let (batch, receiver) = BatchNotifier::new_with_receiver();
            finalizer.add(FinalizerEntry { file_id, offset }, receiver);
            EventFinalizer::new(batch).update_status(status);
        }

        // Closing the finalizer lets the ack task drain every status and then
        // resolve the checkpointer shutdown future.
        drop(finalizer);
        shutdown_checkpointer.await;

        let checkpoints = checkpointer.view();
        assert_eq!(checkpoints.get(file_a), Some(50));
        assert_eq!(checkpoints.get(file_b), None);
        assert_eq!(checkpoints.get(file_c), Some(80));
    }
}
