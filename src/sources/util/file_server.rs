use std::path::PathBuf;

use futures::{FutureExt, StreamExt, future::BoxFuture};
use tokio::sync::oneshot;
use vector_lib::{
    file_source::paths_provider::{Glob, MatchOptions},
    file_source_common::{Checkpointer, FileFingerprint},
    finalizer::OrderedFinalizer,
};

use crate::{
    event::BatchStatus,
    internal_events::FileSourceInternalEventsEmitter,
    shutdown::ShutdownSignal,
};

#[derive(Debug)]
pub(crate) struct FinalizerEntry {
    pub(crate) file_id: FileFingerprint,
    pub(crate) offset: u64,
}

pub(crate) fn setup_acknowledgements(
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
            while let Some((status, entry)) = ack_stream.next().await {
                if status == BatchStatus::Delivered {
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

pub(crate) fn build_glob_paths_provider(
    include: &[PathBuf],
    exclude: &[PathBuf],
    emitter: FileSourceInternalEventsEmitter,
) -> crate::Result<Glob<FileSourceInternalEventsEmitter>> {
    if include.is_empty() {
        return Err(
            "`include` configuration option must contain at least one file pattern.".into(),
        );
    }

    for (field, patterns) in [("include", include), ("exclude", exclude)] {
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

    let exclude_patterns = exclude
        .iter()
        .map(|path_buf| path_buf.iter().collect::<PathBuf>())
        .collect::<Vec<PathBuf>>();

    Glob::new(include, &exclude_patterns, MatchOptions::default(), emitter)
        .ok_or("Invalid glob pattern in `include` or `exclude`.")
        .map_err(Into::into)
}
