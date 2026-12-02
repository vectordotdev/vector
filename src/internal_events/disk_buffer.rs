use std::path::{Path, PathBuf};

use vector_lib::{
    NamedInternalEvent,
    buffers::DiskBufferUsageSnapshot,
    config::ComponentKey,
    counter,
    internal_event::{CounterName, InternalEvent},
};

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct TopologyDiskBufferRemoved<'a> {
    pub component_id: &'a ComponentKey,
    pub buffer_dirs: &'a [PathBuf],
    pub usage: Option<DiskBufferUsageSnapshot>,
    pub drain_in_background: bool,
}

impl InternalEvent for TopologyDiskBufferRemoved<'_> {
    fn emit(self) {
        let message = match (self.usage.is_some(), self.drain_in_background) {
            (true, true) => {
                "Removing sink with attached disk buffer containing buffered bytes. Its current instance will continue draining in the background until the buffer is empty or Vector shuts down."
            }
            (true, false) => {
                "Removing sink with attached disk buffer containing buffered bytes. Configuration reload will wait for its current instance to drain the buffer."
            }
            (false, true) => {
                "Removing sink with attached disk buffer. A disk buffer writer was busy writing or waiting for free space, so the buffer's usage could not be read. Its current instance will continue draining in the background until the buffer is empty or Vector shuts down."
            }
            (false, false) => {
                "Removing sink with attached disk buffer. A disk buffer writer was busy writing or waiting for free space, so the buffer's usage could not be read. Configuration reload will wait for its current instance to drain the buffer."
            }
        };
        if let Some(usage) = self.usage {
            info!(
                component_id = %self.component_id,
                buffer_dirs = ?self.buffer_dirs,
                buffered_events = usage.event_count,
                buffered_bytes = usage.byte_size,
                drain_in_background = self.drain_in_background,
                message,
            );
        } else {
            info!(
                component_id = %self.component_id,
                buffer_dirs = ?self.buffer_dirs,
                drain_in_background = self.drain_in_background,
                usage_unavailable = true,
                message,
            );
        }
        counter!(
            CounterName::TopologyDiskBufferLifecycleEventsTotal,
            "event" => "removed",
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct TopologyDiskBufferReplacementUnreferenced<'a> {
    pub component_id: &'a ComponentKey,
    pub buffer_dirs: &'a [PathBuf],
    pub new_buffer_dirs: &'a [PathBuf],
    pub usage: Option<DiskBufferUsageSnapshot>,
}

impl InternalEvent for TopologyDiskBufferReplacementUnreferenced<'_> {
    fn emit(self) {
        match self.usage {
            Some(usage) if usage.event_count > 0 || usage.byte_size > 0 => warn!(
                component_id = %self.component_id,
                buffer_dirs = ?self.buffer_dirs,
                new_buffer_dirs = ?self.new_buffer_dirs,
                buffered_events = usage.event_count,
                buffered_bytes = usage.byte_size,
                message = "Replacement sink does not use the previous disk buffer. If reload succeeds, its buffered bytes will be left unreferenced.",
            ),
            Some(usage) => warn!(
                component_id = %self.component_id,
                buffer_dirs = ?self.buffer_dirs,
                new_buffer_dirs = ?self.new_buffer_dirs,
                buffered_events = usage.event_count,
                buffered_bytes = usage.byte_size,
                message = "Replacement sink does not use the previous disk buffer. No buffered bytes were observed, but additional writes may still be in flight until the old input is detached.",
            ),
            None => warn!(
                component_id = %self.component_id,
                buffer_dirs = ?self.buffer_dirs,
                new_buffer_dirs = ?self.new_buffer_dirs,
                usage_unavailable = true,
                message = "Replacement sink does not use the previous disk buffer. A disk buffer writer was busy writing or waiting for free space, so the buffer's usage could not be read. If reload succeeds, any buffered bytes will be left unreferenced.",
            ),
        }
        counter!(
            CounterName::TopologyDiskBufferLifecycleEventsTotal,
            "event" => "replacement_unreferenced",
        )
        .increment(1);
    }
}

/// How a reload stopped a removed sink that was still draining a disk buffer.
#[derive(Debug)]
pub(crate) enum DiskBufferDrainStop {
    /// The sink stopped and its acknowledgements were persisted.
    Graceful,
    /// The sink, or the acknowledgements it was waiting for, did not finish before the deadline.
    TimedOut,
    /// The sink stopped, but its acknowledgements could not be persisted.
    Failed(std::io::Error),
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct TopologyDiskBufferDrainStopped<'a> {
    pub component_id: &'a ComponentKey,
    pub buffer_dirs: &'a [PathBuf],
    pub stop: DiskBufferDrainStop,
}

impl InternalEvent for TopologyDiskBufferDrainStopped<'_> {
    fn emit(self) {
        let event = match self.stop {
            DiskBufferDrainStop::Graceful => {
                info!(
                    component_id = %self.component_id,
                    buffer_dirs = ?self.buffer_dirs,
                    message = "Stopped removed sink that was draining a disk buffer that a new sink uses.",
                );
                "drain_stopped"
            }
            DiskBufferDrainStop::TimedOut => {
                warn!(
                    component_id = %self.component_id,
                    buffer_dirs = ?self.buffer_dirs,
                    message = "Removed sink draining a disk buffer that a new sink uses did not stop within the graceful shutdown limit. Stopped it forcefully; events it had not finished will be redelivered.",
                );
                "drain_aborted"
            }
            DiskBufferDrainStop::Failed(error) => {
                warn!(
                    component_id = %self.component_id,
                    buffer_dirs = ?self.buffer_dirs,
                    %error,
                    message = "Failed to persist acknowledgements of removed sink that was draining a disk buffer that a new sink uses. Acknowledged events may be redelivered.",
                );
                "drain_stop_failed"
            }
        };
        counter!(
            CounterName::TopologyDiskBufferLifecycleEventsTotal,
            "event" => event,
        )
        .increment(1);
    }
}

#[derive(Debug, NamedInternalEvent)]
pub(crate) struct TopologyDiskBufferUnreferenced<'a> {
    pub buffer_id: &'a Path,
    pub buffer_dir: &'a Path,
}

impl InternalEvent for TopologyDiskBufferUnreferenced<'_> {
    fn emit(self) {
        warn!(
            buffer_id = self.buffer_id.to_string_lossy().as_ref(),
            buffer_dir = self.buffer_dir.to_string_lossy().as_ref(),
            message = "Found disk buffer not referenced by the current configuration. It may still be draining through a detached sink instance. If not, any buffered bytes it holds are not being processed.",
        );
        counter!(
            CounterName::TopologyDiskBufferLifecycleEventsTotal,
            "event" => "unreferenced",
        )
        .increment(1);
    }
}
