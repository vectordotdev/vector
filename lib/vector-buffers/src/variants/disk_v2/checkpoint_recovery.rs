//! Startup recovery for reconciling `disk_v2` data files with the durable ledger checkpoint.
//!
//! Normal reads operate from the in-memory reader state in `reader.rs`. This module handles the
//! narrower startup path where the on-disk files may be ahead of, behind, or partially inconsistent
//! with the last flushed ledger state after a crash.
//!
//! The ledger tells us two important things: the last record acknowledged by the reader and the
//! writer's next record ID. It also stores the data-file ID for each side, but those file IDs can be
//! slightly behind the record IDs because rotating a file and flushing the ledger are separate
//! operations. During startup, writer validation and reconciliation advance a stale writer record
//! ID over complete, valid records found on disk. That preserves records which may already have been
//! acknowledged before the ledger was flushed.
//!
//! Recovery starts with the files between the reader and writer file IDs. It skips files that the
//! reader record ID proves are fully acknowledged. Files strictly between the effective reader and
//! writer boundaries are entirely unread, so their full size can be counted without inspecting each
//! record. Only the boundary files need a record-by-record scan. If the reader and writer point to
//! the same file, that one scan applies both bounds.
//!
//! During a boundary scan:
//!
//! - The reader checkpoint tells us which record bytes have already been acknowledged and must not
//!   be included in the recovered buffer size.
//! - The reconciled writer checkpoint tells us where usable data ends. A record that starts at or
//!   crosses that checkpoint is outside the recovered window, so the file is truncated before it.
//! - An incomplete frame at the end of a file is treated as a torn write and is also truncated.
//! - A complete length-delimited frame with a corrupt checksum or undecodable payload is preserved
//!   unless the surrounding record IDs prove it was written after the checkpoint. Its bytes stay in
//!   the recovered buffer size so the normal reader can encounter, drop, and account for it.
//! - A complete corrupt frame is excluded from the recovered size when the surrounding IDs instead
//!   prove that the reader had already acknowledged it.
//!
//! This code does not guess a new checkpoint or move the writer. When the persisted reader file
//! checkpoint is exactly one file ahead of the writer while unread records remain in the writer's
//! current file, recovery validates that the durable record checkpoint is an exact record boundary
//! in that file and rewinds the durable reader file checkpoint to it. Otherwise it only trims data
//! that is provably beyond the durable writer checkpoint and calculates the unread byte count used
//! to initialize buffer occupancy; an unlocatable or ambiguous record checkpoint fails explicitly.

use std::{
    io::{self, ErrorKind},
    path::Path,
};

use crc32fast::Hasher;
use tracing::{debug, error, warn};

use super::{
    Filesystem,
    common::{MAX_FILE_ID, data_file_id_in_range, parse_data_file_id},
    io::AsyncFile,
    reader::{BufferReader, ReadToken, ReaderError, RecordReader, decode_record_payload},
    record::{
        RecordStatus, SuffixScanOutcome, suffix_contains_complete_valid_record,
        try_as_record_archive, validate_record_archive,
    },
};
use crate::Bufferable;

struct CheckpointRecord {
    id: u64,
    bytes: u64,
    events: Option<u64>,
    next_id: Option<u64>,
    last_id: Option<u64>,
}

impl CheckpointRecord {
    /// Preserves the validated record span when its payload cannot provide event-count metadata.
    fn undecodable(id: u64, bytes: u64) -> Self {
        Self {
            id,
            bytes,
            events: None,
            next_id: None,
            last_id: None,
        }
    }

    /// Returns the last record ID covered by the reader checkpoint classification.
    fn checkpoint_last_id(&self) -> u64 {
        // Reader checkpoints advance only after an entire record is acknowledged. If the payload
        // cannot provide its event count, its starting ID is therefore enough to classify its
        // validated byte span as either acknowledged or unread.
        self.last_id.unwrap_or(self.id)
    }
}

#[derive(Default)]
struct CheckpointBoundaryScanResult {
    logical_file_size: u64,
    acknowledged_prefix_bytes: u64,
    first_known_record_id: Option<u64>,
    has_leading_corrupt_records: bool,
    last_checkpoint_record_id: Option<u64>,
    last_checkpoint_record_next_id: Option<u64>,
    has_trailing_corrupt_records: bool,
    reader_checkpoint_overlap: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
struct CheckpointBoundaryFile<'a> {
    id: u16,
    path: &'a Path,
}

struct CheckpointBoundaryScan<'a> {
    file: CheckpointBoundaryFile<'a>,
    acknowledged_through_record_id: Option<u64>,
    writer_next_record_id: Option<u64>,
    result: CheckpointBoundaryScanResult,
}

enum DataFileClassification {
    Missing,
    Empty,
    KnownLastRecord { last_record_id: u64 },
    NeedsBoundaryScan,
}

#[derive(Clone, Copy)]
struct FirstKnownRecordInfo {
    id: u64,
    has_leading_corrupt_records: bool,
}

#[derive(Clone, Copy)]
struct CheckpointReaderBoundary {
    file_id: u16,
    /// Positive persisted/physical evidence that every complete frame in this file starts after
    /// the durable reader record checkpoint.
    starts_after_checkpoint: bool,
}

#[derive(Clone, Copy)]
enum WindowBoundaryEvidence {
    /// No decoded boundary has established where the durable record checkpoint lies in the
    /// remaining file window.
    Unknown,
    /// A complete corrupt-only file could not be classified without record IDs. The first such
    /// file is retained so later decoded records can prove whether it was acknowledged or fail
    /// closed if the boundary remains ambiguous.
    CorruptOnlyPending { file_id: u16 },
    /// A decoded file ended exactly at the durable record checkpoint. Every complete frame in a
    /// later file therefore has a higher record ID and is unread.
    ExactCheckpointBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconciledCheckpointWindow {
    pub(super) unread_buffer_size: u64,
    /// True when the reader starts in a file with no acknowledged prefix after the durable
    /// checkpoint; every frame in that file is unread.
    pub(super) reader_starts_after_checkpoint: bool,
}

enum CheckpointRecordRead {
    Record(ReadToken),
    EndOfFile,
    Truncate { offset: u64 },
}

impl CheckpointBoundaryScanResult {
    fn current_offset(&self) -> u64 {
        self.logical_file_size
    }

    /// Advances the logical file boundary and, when applicable, the acknowledged prefix boundary.
    fn include_record(&mut self, record: &CheckpointRecord, is_acknowledged_prefix: bool) {
        let record_end_offset = self.logical_file_size + record.bytes;
        if is_acknowledged_prefix {
            self.acknowledged_prefix_bytes = record_end_offset;
        }
        self.logical_file_size = record_end_offset;
        if self.first_known_record_id.is_none() {
            self.first_known_record_id = Some(record.id);
        }
        self.last_checkpoint_record_id = Some(record.checkpoint_last_id());
        self.last_checkpoint_record_next_id = record.next_id;
        self.has_trailing_corrupt_records = false;
    }

    /// Includes a complete corrupt record whose physical byte span is still part of the file.
    fn include_corrupt_record(&mut self, record_bytes: u64) {
        self.logical_file_size += record_bytes;
        if self.first_known_record_id.is_none() {
            self.has_leading_corrupt_records = true;
        }
        self.has_trailing_corrupt_records = true;
    }

    /// Returns whether the validated prefix proves that the next frame starts at or beyond the
    /// durable writer checkpoint.
    fn corrupt_record_is_provably_post_checkpoint(&self, writer_next_record_id: u64) -> bool {
        writer_next_record_id == 1
            || self.last_checkpoint_record_next_id == Some(writer_next_record_id)
    }

    /// Extends the acknowledged prefix through corrupt records that the durable reader checkpoint
    /// proves were already traversed.
    fn reconcile_corrupt_acknowledged_prefix(
        &mut self,
        skip_through_record_id: u64,
        next_record_id: Option<u64>,
    ) {
        if !self.has_trailing_corrupt_records {
            return;
        }

        let checkpoint_is_after_last_valid_record = self
            .last_checkpoint_record_id
            .is_some_and(|last_record_id| last_record_id < skip_through_record_id);
        // A corrupt prefix has no preceding valid record to establish its starting ID. If the next
        // valid record begins immediately after the durable reader checkpoint, however, contiguity
        // proves that every complete frame before it belongs to the acknowledged prefix.
        let next_valid_record_starts_after_checkpoint = self.last_checkpoint_record_id.is_none()
            && skip_through_record_id
                .checked_add(1)
                .is_some_and(|next_expected_id| next_record_id == Some(next_expected_id));
        let checkpoint_is_at_or_after_next_valid_record =
            next_record_id.is_some_and(|record_id| record_id <= skip_through_record_id);

        if checkpoint_is_after_last_valid_record
            || next_valid_record_starts_after_checkpoint
            || checkpoint_is_at_or_after_next_valid_record
        {
            self.acknowledged_prefix_bytes = self.logical_file_size;
        }
    }

    fn include_reader_record(&mut self, record: &CheckpointRecord, skip_through_record_id: u64) {
        self.reconcile_corrupt_acknowledged_prefix(skip_through_record_id, Some(record.id));
        if let Some(overlap) = record
            .last_id
            .filter(|last_record_id| {
                record.id <= skip_through_record_id && skip_through_record_id < *last_record_id
            })
            .map(|last_record_id| (record.id, last_record_id))
        {
            self.reader_checkpoint_overlap = Some(overlap);
        }
        self.include_record(
            record,
            record.checkpoint_last_id() <= skip_through_record_id,
        );
    }

    /// Returns the checkpoint-live bytes after excluding the acknowledged prefix.
    fn unread_bytes(&mut self, skip_through_record_id: u64) -> u64 {
        self.reconcile_corrupt_acknowledged_prefix(skip_through_record_id, None);
        debug_assert!(self.logical_file_size >= self.acknowledged_prefix_bytes);
        self.logical_file_size - self.acknowledged_prefix_bytes
    }
}

impl<'a> CheckpointBoundaryScan<'a> {
    fn reader(file: CheckpointBoundaryFile<'a>, acknowledged_through_record_id: u64) -> Self {
        Self::new(file, Some(acknowledged_through_record_id), None)
    }

    fn writer(file: CheckpointBoundaryFile<'a>, writer_next_record_id: u64) -> Self {
        Self::new(file, None, Some(writer_next_record_id))
    }

    fn reader_writer(
        file: CheckpointBoundaryFile<'a>,
        acknowledged_through_record_id: u64,
        writer_next_record_id: u64,
    ) -> Self {
        Self::new(
            file,
            Some(acknowledged_through_record_id),
            Some(writer_next_record_id),
        )
    }

    fn new(
        file: CheckpointBoundaryFile<'a>,
        acknowledged_through_record_id: Option<u64>,
        writer_next_record_id: Option<u64>,
    ) -> Self {
        Self {
            file,
            acknowledged_through_record_id,
            writer_next_record_id,
            result: CheckpointBoundaryScanResult::default(),
        }
    }

    fn current_offset(&self) -> u64 {
        self.result.current_offset()
    }

    fn corrupt_record_is_provably_post_checkpoint(&self) -> bool {
        self.writer_next_record_id
            .is_some_and(|writer_next_record_id| {
                self.result
                    .corrupt_record_is_provably_post_checkpoint(writer_next_record_id)
            })
    }

    fn include_corrupt_record(&mut self, record_bytes: u64) {
        self.result.include_corrupt_record(record_bytes);
    }

    fn include_record(&mut self, record: &CheckpointRecord) {
        if let Some(acknowledged_through_record_id) = self.acknowledged_through_record_id {
            self.result
                .include_reader_record(record, acknowledged_through_record_id);
        } else {
            self.result.include_record(record, false);
        }
    }

    fn reader_checkpoint_overlap(&self) -> Option<(u64, u64)> {
        self.result.reader_checkpoint_overlap
    }

    fn first_known_record_id(&self) -> Option<u64> {
        self.result.first_known_record_id
    }

    fn has_leading_corrupt_records(&self) -> bool {
        self.result.has_leading_corrupt_records
    }

    fn ends_exactly_at_checkpoint(&self, checkpoint: u64) -> bool {
        self.result.last_checkpoint_record_id == Some(checkpoint)
            && checkpoint
                .checked_add(1)
                .is_some_and(|next_id| self.result.last_checkpoint_record_next_id == Some(next_id))
    }

    fn recovered_bytes(mut self) -> u64 {
        if let Some(acknowledged_through_record_id) = self.acknowledged_through_record_id {
            self.result.unread_bytes(acknowledged_through_record_id)
        } else {
            self.result.logical_file_size
        }
    }

    /// Returns recovered unread bytes and the acknowledged-prefix byte count for the boundary.
    fn recovered_bytes_with_acknowledged_prefix(mut self) -> (u64, u64) {
        let unread_bytes =
            if let Some(acknowledged_through_record_id) = self.acknowledged_through_record_id {
                self.result.unread_bytes(acknowledged_through_record_id)
            } else {
                self.result.logical_file_size
            };
        (unread_bytes, self.result.acknowledged_prefix_bytes)
    }
}

impl<T, FS> BufferReader<T, FS>
where
    T: Bufferable,
    FS: Filesystem,
    FS::File: Unpin,
{
    /// Reconciles the checkpointed data-file window, returning its authoritative unread byte
    /// count and whether the reader starts in a file with no acknowledged prefix after the durable
    /// checkpoint.
    #[allow(
        clippy::too_many_lines,
        reason = "A single reconciliation pass must coordinate reader-ahead validation, same-file startup boundary selection, truncation, and unread accounting."
    )]
    pub(super) async fn reconcile_checkpoint_window(
        &self,
        writer_file_size_before_validation: Option<u64>,
    ) -> Result<ReconciledCheckpointWindow, ReaderError<T>> {
        let reader_file_id = self.ledger().get_current_reader_file_id();
        let writer_file_id = self.ledger().get_current_writer_file_id();
        let reader_last_record_id = self.ledger().state().get_last_reader_record_id();
        let writer_next_record_id = self.ledger().state().get_next_writer_record_id();
        let checkpoint_data_file_ids = self
            .checkpoint_data_file_ids(reader_file_id, writer_file_id)
            .await?;
        // The ledger's reader file ID is only the durable file checkpoint. It can lag behind the
        // durable record checkpoint when the reader acknowledged records in later files but crashed
        // before flushing the advanced file ID, so re-evaluate the effective reader boundary from
        // `reader_last_record_id`.
        let reader_boundary = self
            .find_checkpoint_reader_file_id(
                &checkpoint_data_file_ids,
                writer_file_id,
                reader_last_record_id,
            )
            .await?;
        let effective_reader_file_id = reader_boundary.file_id;
        let effective_reader_starts_after_checkpoint = reader_boundary.starts_after_checkpoint;
        let mut unread_buffer_size = 0;
        let mut reader_starts_after_checkpoint = false;
        let mut reader_file_acknowledged_prefix_bytes = None;
        let mut writer_file_acknowledged_prefix_bytes = None;
        let mut reader_boundary_first_known_record_id = None;
        let effective_reader_position = checkpoint_data_file_ids
            .iter()
            .position(|&data_file_id| data_file_id == effective_reader_file_id)
            .expect("effective reader file ID must be in the checkpoint window");
        let is_reader_ahead_recovery = reader_file_id == self.ledger().get_next_writer_file_id()
            && effective_reader_file_id == writer_file_id;
        let reader_ahead_expects_unread_records = is_reader_ahead_recovery
            && reader_last_record_id.saturating_add(1) < writer_next_record_id;
        let writer_data_file_path = self.ledger().get_data_file_path(writer_file_id);
        let writer_file_had_data_before_validation =
            writer_file_size_before_validation.is_some_and(|size| size > 0);

        // Do not let the normal missing-boundary handling silently treat required bytes as lost
        // when the reader is one file ahead and the durable record checkpoint proves unread records
        // should exist in the writer's current file. Writer validation may create a missing current
        // file, so use the size captured before validation rather than the post-validation file.
        if reader_ahead_expects_unread_records && !writer_file_had_data_before_validation {
            return Err(self.unrecoverable_checkpoint_error(
                writer_file_id,
                &writer_data_file_path,
                reader_last_record_id,
                "required writer data file is missing",
            ));
        }

        for &data_file_id in &checkpoint_data_file_ids[effective_reader_position..] {
            let data_file_path = self.ledger().get_data_file_path(data_file_id);
            let boundary_file = CheckpointBoundaryFile {
                id: data_file_id,
                path: &data_file_path,
            };
            unread_buffer_size += if effective_reader_file_id == writer_file_id {
                let scan = CheckpointBoundaryScan::reader_writer(
                    boundary_file,
                    reader_last_record_id,
                    writer_next_record_id,
                );
                let scan = self.reconcile_checkpoint_boundary_data_file(scan).await?;
                reader_boundary_first_known_record_id = scan.first_known_record_id();
                let (unread_bytes, acknowledged_prefix_bytes) =
                    scan.recovered_bytes_with_acknowledged_prefix();
                writer_file_acknowledged_prefix_bytes = Some(acknowledged_prefix_bytes);
                unread_bytes
            } else if data_file_id == effective_reader_file_id {
                let scan = CheckpointBoundaryScan::reader(boundary_file, reader_last_record_id);
                let scan = self.reconcile_checkpoint_boundary_data_file(scan).await?;
                reader_boundary_first_known_record_id = scan.first_known_record_id();
                let (unread_bytes, acknowledged_prefix_bytes) =
                    scan.recovered_bytes_with_acknowledged_prefix();
                reader_file_acknowledged_prefix_bytes = Some(acknowledged_prefix_bytes);
                unread_bytes
            } else if data_file_id == writer_file_id {
                let scan = CheckpointBoundaryScan::writer(boundary_file, writer_next_record_id);
                let scan = self.reconcile_checkpoint_boundary_data_file(scan).await?;
                scan.recovered_bytes()
            } else if let Some(data_file_size) = self.data_file_size(&data_file_path).await? {
                // Middle files sit strictly inside the effective checkpointed live window, so every
                // byte in them is unread and checkpoint-live. They do not need boundary record
                // scanning.
                data_file_size
            } else {
                error!(
                    data_file_id,
                    "Missing checkpointed middle data file; treating records as lost."
                );
                0
            };
        }

        // Writer validation can truncate a torn tail that existed in the original nonempty writer
        // file. If durable record IDs still prove unread records should remain, but reconciliation
        // now finds no unread bytes, do not treat this as an empty reader-ahead window: writer
        // alignment would silently advance past missing unread data.
        if reader_ahead_expects_unread_records
            && writer_file_had_data_before_validation
            && unread_buffer_size == 0
        {
            return Err(self.unrecoverable_checkpoint_error(
                writer_file_id,
                &writer_data_file_path,
                reader_last_record_id,
                "required writer data file contained no recoverable unread records after writer validation",
            ));
        }

        // A reader file checkpoint one file ahead of the writer is only valid when the writer's
        // current file has no unread records left (the empty reader-ahead case handled by the
        // writer alignment). When unread records remain, the durable record checkpoint is the
        // source of truth: verify it is an exact record boundary in the writer's current file,
        // then persist the rewound reader file checkpoint before the normal seek resumes at that
        // record. This preserves every unread record instead of waiting for a file the initialized
        // writer will not create until rollover.
        let acknowledged_prefix_bytes = if effective_reader_file_id == writer_file_id {
            writer_file_acknowledged_prefix_bytes
        } else {
            reader_file_acknowledged_prefix_bytes
        };
        if is_reader_ahead_recovery && unread_buffer_size > 0 {
            reader_starts_after_checkpoint = self
                .validate_reader_ahead_checkpoint(
                    writer_file_id,
                    &writer_data_file_path,
                    reader_last_record_id,
                    &checkpoint_data_file_ids,
                    effective_reader_position,
                )
                .await?;
            self.ledger()
                .rewind_reader_file_checkpoint(effective_reader_file_id)
                .map_err(|source| ReaderError::Io { source })?;
            debug!(
                reader_file_id,
                writer_file_id,
                reader_last_record_id,
                unread_buffer_size,
                reader_starts_after_checkpoint,
                "Rewound reader file checkpoint to the file containing the durable record checkpoint."
            );
        } else {
            // A zero acknowledged-prefix byte count is only positive evidence that every frame is
            // unread when we know the checkpoint precedes this file (zero record checkpoint), an
            // earlier decoded file ended exactly at the checkpoint, or at least one decoded record
            // ID proves the file's first known record is after the checkpoint. If every frame is
            // corrupt, no record ID could be recovered: that absence of evidence must not be
            // mistaken for proof. The sole exception is when reader and writer are the same file
            // and no later file can resolve the prefix; preserve every frame for normal dropped-
            // read accounting rather than silently discarding it. No valid record can be
            // redelivered or wrap acknowledgements in that corrupt-only case.
            let same_file_corrupt_only_writer_tail =
                reader_file_id == writer_file_id && effective_reader_file_id == writer_file_id;
            let has_positive_start_evidence = reader_last_record_id == 0
                || reader_boundary_first_known_record_id.is_some()
                || effective_reader_starts_after_checkpoint
                || same_file_corrupt_only_writer_tail;

            if unread_buffer_size > 0
                && acknowledged_prefix_bytes == Some(0)
                && !has_positive_start_evidence
            {
                let data_file_path = self.ledger().get_data_file_path(effective_reader_file_id);
                return Err(self.unrecoverable_checkpoint_error(
                    effective_reader_file_id,
                    &data_file_path,
                    reader_last_record_id,
                    "reader boundary file contains only unclassifiable records and has no positive record-boundary evidence that it starts after the durable checkpoint",
                ));
            }

            if reader_file_id == effective_reader_file_id
                && unread_buffer_size > 0
                && acknowledged_prefix_bytes == Some(0)
            {
                reader_starts_after_checkpoint = true;
                debug!(
                    reader_file_id,
                    writer_file_id,
                    reader_last_record_id,
                    reader_boundary_first_known_record_id,
                    effective_reader_starts_after_checkpoint,
                    unread_buffer_size,
                    same_file_corrupt_only_writer_tail,
                    "Reader file starts after the durable checkpoint; skipping startup replay."
                );
            }
        }

        Ok(ReconciledCheckpointWindow {
            unread_buffer_size,
            reader_starts_after_checkpoint,
        })
    }

    fn unrecoverable_checkpoint_error(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
        reason: impl Into<String>,
    ) -> ReaderError<T> {
        ReaderError::UnrecoverableReaderCheckpoint {
            reader_file_id: self.ledger().get_current_reader_file_id(),
            writer_file_id: self.ledger().get_current_writer_file_id(),
            reader_last_record_id,
            writer_next_record_id: self.ledger().state().get_next_writer_record_id(),
            data_file_id,
            data_file_path: data_file_path.display().to_string(),
            reason: reason.into(),
        }
    }

    /// Validates a zero record checkpoint against the first retained record.
    async fn validate_zero_checkpoint_boundary(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
    ) -> Result<(), ReaderError<T>> {
        let boundary_file = CheckpointBoundaryFile {
            id: data_file_id,
            path: data_file_path,
        };
        let Some(data_file) = self
            .open_checkpoint_boundary_data_file(boundary_file)
            .await?
        else {
            return Err(self.unrecoverable_checkpoint_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                "required data file is missing",
            ));
        };
        let mut record_reader = RecordReader::<FS::File, T>::new(data_file);
        match record_reader.try_next_record(true).await {
            Ok(Some(token)) if token.record_id() == 1 => Ok(()),
            Ok(Some(token)) => {
                let first_record_id = token.record_id();
                Err(self.unrecoverable_checkpoint_error(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    format!(
                        "first retained record is {first_record_id}, but a zero record checkpoint requires record 1"
                    ),
                ))
            }
            Ok(None) => Err(self.unrecoverable_checkpoint_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                "retained data file contains no records",
            )),
            Err(error) => Err(self.unrecoverable_checkpoint_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                format!("could not scan the retained data file for its first record: {error}"),
            )),
        }
    }

    /// Validates the reader-ahead boundary, including a full wrapped window whose checkpoint is
    /// exactly at the end of the immediately preceding file.
    async fn validate_reader_ahead_checkpoint(
        &self,
        writer_file_id: u16,
        writer_data_file_path: &Path,
        reader_last_record_id: u64,
        checkpoint_data_file_ids: &[u16],
        effective_reader_position: usize,
    ) -> Result<bool, ReaderError<T>> {
        // A gap in file IDs must not be hidden by an older file: only the immediately preceding
        // file can be a wrapped-window checkpoint boundary.
        let expected_previous_file_id = if writer_file_id == 0 {
            MAX_FILE_ID - 1
        } else {
            writer_file_id - 1
        };
        let previous_file_id = effective_reader_position
            .checked_sub(1)
            .map(|position| checkpoint_data_file_ids[position])
            .filter(|&data_file_id| data_file_id == expected_previous_file_id);
        let previous_data_file_path =
            previous_file_id.map(|data_file_id| self.ledger().get_data_file_path(data_file_id));
        let previous_boundary = previous_file_id
            .zip(previous_data_file_path.as_ref())
            .map(|(id, path)| CheckpointBoundaryFile { id, path });

        self.validate_reader_checkpoint_boundary(
            writer_file_id,
            writer_data_file_path,
            reader_last_record_id,
            previous_boundary,
        )
        .await
    }

    /// Verifies that the durable reader record checkpoint is an exact boundary in the writer file
    /// or, for a wrapped checkpoint window, exactly at the end of the immediately preceding file.
    /// Returns `true` when the exact boundary was established in the preceding file.
    async fn validate_reader_checkpoint_boundary(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
        previous_file: Option<CheckpointBoundaryFile<'_>>,
    ) -> Result<bool, ReaderError<T>> {
        if reader_last_record_id == 0 {
            self.validate_zero_checkpoint_boundary(
                data_file_id,
                data_file_path,
                reader_last_record_id,
            )
            .await?;
            return Ok(false);
        }

        if let Some(previous_file) = previous_file {
            let previous_is_fully_before_checkpoint = matches!(
                self.classify_checkpoint_data_file(previous_file.id, previous_file.path)
                    .await?,
                DataFileClassification::KnownLastRecord { last_record_id }
                    if last_record_id < reader_last_record_id
            );
            if !previous_is_fully_before_checkpoint
                && self
                    .scan_reader_checkpoint_boundary(
                        previous_file.id,
                        previous_file.path,
                        reader_last_record_id,
                        true,
                    )
                    .await?
            {
                return Ok(true);
            }
        }

        if self
            .scan_reader_checkpoint_boundary(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                false,
            )
            .await?
        {
            return Ok(false);
        }

        if let Some(previous_file) = previous_file {
            return Err(self.unrecoverable_checkpoint_error(
                previous_file.id,
                previous_file.path,
                reader_last_record_id,
                "reader record checkpoint is not at the end of the preceding retained data file and was not found in the writer data file",
            ));
        }

        Err(self.unrecoverable_checkpoint_error(
            data_file_id,
            data_file_path,
            reader_last_record_id,
            "reader record checkpoint is not present before the end of the retained data file",
        ))
    }

    /// Scans one file for the exact reader record boundary.
    ///
    /// When `require_eof` is true, the checkpoint must be the final record and no complete or
    /// partial frame may follow it. Complete corrupt frames before the checkpoint are traversed
    /// using their known consumed span; torn frames or errors without a known span remain fatal.
    #[allow(
        clippy::too_many_lines,
        reason = "A single-pass scanner must handle each frame state and checkpoint error explicitly."
    )]
    async fn scan_reader_checkpoint_boundary(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
        require_eof: bool,
    ) -> Result<bool, ReaderError<T>> {
        let boundary_file = CheckpointBoundaryFile {
            id: data_file_id,
            path: data_file_path,
        };
        let Some(data_file) = self
            .open_checkpoint_boundary_data_file(boundary_file)
            .await?
        else {
            return Err(self.unrecoverable_checkpoint_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                "required data file is missing",
            ));
        };
        let mut record_reader = RecordReader::<FS::File, T>::new(data_file);
        let mut checkpoint_found = false;

        loop {
            let token = match record_reader.try_next_record(true).await {
                Ok(Some(token)) => token,
                Ok(None) => return Ok(checkpoint_found),
                Err(error) if error.consumed_record_bytes().is_some() => {
                    if checkpoint_found {
                        return Err(self.unrecoverable_checkpoint_error(
                            data_file_id,
                            data_file_path,
                            reader_last_record_id,
                            format!(
                                "complete corrupt frame follows the reader record checkpoint: {error}"
                            ),
                        ));
                    }
                    warn!(
                        data_file_id,
                        error = %error,
                        "Traversing complete corrupt frame before the reader record checkpoint."
                    );
                    continue;
                }
                Err(error) => {
                    return Err(self.unrecoverable_checkpoint_error(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        format!("could not scan the retained data file for the record checkpoint: {error}"),
                    ));
                }
            };

            if checkpoint_found {
                return Err(self.unrecoverable_checkpoint_error(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    "records follow the reader record checkpoint in the retained data file",
                ));
            }

            let record_id = token.record_id();
            let record = match record_reader.read_record(token) {
                Ok(record) => record,
                Err(error) => {
                    return Err(self.unrecoverable_checkpoint_error(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        format!(
                            "record checkpoint payload at record {record_id} could not be decoded: {error}"
                        ),
                    ));
                }
            };
            let record_events =
                u64::try_from(record.event_count()).expect("event count should never exceed u64");
            if record_events == 0 {
                return Err(self.unrecoverable_checkpoint_error(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    format!("record {record_id} has zero events"),
                ));
            }
            let last_record_id_in_record = record_id + record_events - 1;

            if last_record_id_in_record == reader_last_record_id {
                checkpoint_found = true;
                if !require_eof {
                    return Ok(true);
                }
            } else if record_id <= reader_last_record_id
                && reader_last_record_id < last_record_id_in_record
            {
                return Err(self.unrecoverable_checkpoint_error(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    format!(
                        "reader record checkpoint falls inside record {record_id}..={last_record_id_in_record}"
                    ),
                ));
            } else if record_id > reader_last_record_id {
                return Err(self.unrecoverable_checkpoint_error(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    format!(
                        "reader record checkpoint precedes the first record ({record_id}) in the retained data file; the required earlier data file is missing or not checkpointed"
                    ),
                ));
            }
        }
    }

    /// Lists the checkpoint-window files in reader-to-writer order.
    ///
    /// File IDs alone cannot distinguish a completely full, wrapped window from the temporary
    /// state where the reader is exactly one file ahead of the writer after abandoning a bad file.
    /// Iterating only IDs that exist avoids probing every possible file ID in the latter case while
    /// retaining every file in a genuinely full window. The writer boundary is always included so
    /// a missing boundary file still receives normal recovery handling.
    async fn checkpoint_data_file_ids(
        &self,
        reader_file_id: u16,
        writer_file_id: u16,
    ) -> Result<Vec<u16>, ReaderError<T>> {
        let mut data_file_ids = self
            .ledger()
            .filesystem()
            .list_files(&self.ledger().config().data_dir)
            .await
            .map_err(|source| ReaderError::Io { source })?
            .into_iter()
            .filter_map(|data_file_path| parse_data_file_id(&data_file_path))
            .filter(|&data_file_id| {
                data_file_id_in_range(data_file_id, reader_file_id, writer_file_id)
            })
            .collect::<Vec<_>>();

        data_file_ids.sort_unstable_by_key(|&data_file_id| {
            let start = u32::from(reader_file_id);
            (u32::from(data_file_id) + u32::from(MAX_FILE_ID) - start) % u32::from(MAX_FILE_ID)
        });
        data_file_ids.dedup();

        if data_file_ids.last() != Some(&writer_file_id) {
            data_file_ids.push(writer_file_id);
        }

        Ok(data_file_ids)
    }

    /// Finds the first checkpointed file that may contain records the reader has not acknowledged.
    #[allow(
        clippy::too_many_lines,
        reason = "Classifying the live checkpoint window requires explicit transitions between unknown, corrupt-only-pending, and exact-checkpoint-boundary evidence while handling corrupt, missing, empty, torn, and multi-file boundaries."
    )]
    async fn find_checkpoint_reader_file_id(
        &self,
        checkpoint_data_file_ids: &[u16],
        writer_file_id: u16,
        reader_last_record_id: u64,
    ) -> Result<CheckpointReaderBoundary, ReaderError<T>> {
        // File IDs bound the checkpointed live window, but the reader file ID may lag the
        // record-level checkpoint when file completion was not flushed before shutdown. Walk from
        // the durable reader file toward the writer and stop at the first file that may still
        // contain unread data.
        //
        // Three evidence states are carried across files:
        // - Unknown: no decoded file has yet established where the checkpoint lies.
        // - CorruptOnlyPending: a complete corrupt-only file cannot be classified without record
        //   IDs. Later decoded IDs prove it acknowledged (`first_id <= checkpoint + 1`) or expose
        //   an ambiguous boundary that must fail closed.
        // - ExactCheckpointBoundary: a decoded file ended exactly at the durable record
        //   checkpoint, so every complete frame in every later file is unread. This evidence is
        //   retained across empty/missing/torn files and contradicted by later lower IDs.
        let mut evidence = WindowBoundaryEvidence::Unknown;
        let mut exact_effective_file_id = None;
        let checkpoint_next_record_id = reader_last_record_id.checked_add(1);
        let is_at_or_before_checkpoint_next =
            |record_id: u64| checkpoint_next_record_id.is_some_and(|next_id| record_id <= next_id);

        for &data_file_id in checkpoint_data_file_ids {
            let data_file_path = self.ledger().get_data_file_path(data_file_id);
            if exact_effective_file_id.is_some() {
                // Exact boundary evidence makes every later file unread, but contradictory
                // decoded record IDs or corrupt prefixes still invalidate that evidence. Validate
                // the rest of the window before returning the first unread file.
                self.validate_file_after_exact_boundary(
                    data_file_id,
                    &data_file_path,
                    reader_last_record_id,
                )
                .await?;
                continue;
            }
            if data_file_id == writer_file_id {
                // The writer file is the final file in the durable checkpoint window. Even if all
                // of its records are already acknowledged, the caller must scan it as a boundary
                // file so any post-checkpoint tail can be truncated.
                match evidence {
                    WindowBoundaryEvidence::Unknown => {
                        return Ok(CheckpointReaderBoundary {
                            file_id: writer_file_id,
                            starts_after_checkpoint: reader_last_record_id == 0,
                        });
                    }
                    WindowBoundaryEvidence::CorruptOnlyPending {
                        file_id: unresolved_file_id,
                    } => {
                        let writer_first_record = self
                            .first_known_record_in_data_file(&data_file_path)
                            .await?;
                        if writer_first_record
                            .is_some_and(|record| is_at_or_before_checkpoint_next(record.id))
                        {
                            return Ok(CheckpointReaderBoundary {
                                file_id: writer_file_id,
                                starts_after_checkpoint: reader_last_record_id == 0,
                            });
                        }
                        return Err(self.unclassified_corrupt_predecessor_error(
                            unresolved_file_id,
                            reader_last_record_id,
                            writer_file_id,
                            writer_first_record.map(|record| record.id),
                        ));
                    }
                    WindowBoundaryEvidence::ExactCheckpointBoundary => {
                        self.validate_file_after_exact_boundary(
                            data_file_id,
                            &data_file_path,
                            reader_last_record_id,
                        )
                        .await?;
                        return Ok(CheckpointReaderBoundary {
                            file_id: writer_file_id,
                            starts_after_checkpoint: true,
                        });
                    }
                }
            }

            match self
                .classify_checkpoint_data_file(data_file_id, &data_file_path)
                .await?
            {
                DataFileClassification::Missing | DataFileClassification::Empty => {}
                DataFileClassification::KnownLastRecord { last_record_id }
                    if last_record_id <= reader_last_record_id =>
                {
                    if matches!(evidence, WindowBoundaryEvidence::ExactCheckpointBoundary) {
                        return Err(self.contradictory_checkpoint_boundary_error(
                            data_file_id,
                            &data_file_path,
                            reader_last_record_id,
                            format!(
                                "file ends with decoded record {last_record_id}, which is not after the previously established exact checkpoint boundary"
                            ),
                        ));
                    }
                    // This file and every earlier unresolved corrupt-only file precede the
                    // acknowledged record range.
                    evidence = if last_record_id == reader_last_record_id {
                        WindowBoundaryEvidence::ExactCheckpointBoundary
                    } else {
                        WindowBoundaryEvidence::Unknown
                    };
                    debug!(
                        data_file_id,
                        reader_last_record_id,
                        last_record_id,
                        "Data file is fully acknowledged; excluding it from recovered buffer size."
                    );
                }
                DataFileClassification::KnownLastRecord { .. } => match evidence {
                    WindowBoundaryEvidence::ExactCheckpointBoundary => {
                        let first_record = self
                            .first_known_record_in_data_file(&data_file_path)
                            .await?;
                        let Some(first_record) = first_record else {
                            return Err(self.contradictory_checkpoint_boundary_error(
                                data_file_id,
                                &data_file_path,
                                reader_last_record_id,
                                "final decoded record exists but no first decoded record boundary could be recovered after the exact checkpoint boundary",
                            ));
                        };
                        self.validate_exact_boundary_record(
                            data_file_id,
                            &data_file_path,
                            reader_last_record_id,
                            first_record,
                        )?;
                        exact_effective_file_id = Some(data_file_id);
                    }
                    WindowBoundaryEvidence::CorruptOnlyPending {
                        file_id: unresolved_file_id,
                    } => {
                        let first_record = self
                            .first_known_record_in_data_file(&data_file_path)
                            .await?;
                        if !first_record
                            .is_some_and(|record| is_at_or_before_checkpoint_next(record.id))
                        {
                            return Err(self.unclassified_corrupt_predecessor_error(
                                unresolved_file_id,
                                reader_last_record_id,
                                data_file_id,
                                first_record.map(|record| record.id),
                            ));
                        }
                        return Ok(CheckpointReaderBoundary {
                            file_id: data_file_id,
                            starts_after_checkpoint: false,
                        });
                    }
                    WindowBoundaryEvidence::Unknown => {
                        return Ok(CheckpointReaderBoundary {
                            file_id: data_file_id,
                            starts_after_checkpoint: false,
                        });
                    }
                },
                DataFileClassification::NeedsBoundaryScan => {
                    let boundary_file = CheckpointBoundaryFile {
                        id: data_file_id,
                        path: &data_file_path,
                    };
                    let scan = CheckpointBoundaryScan::reader(boundary_file, reader_last_record_id);
                    let scan = self.reconcile_checkpoint_boundary_data_file(scan).await?;
                    let first_known_record_id = scan.first_known_record_id();
                    let first_record = first_known_record_id.map(|id| FirstKnownRecordInfo {
                        id,
                        has_leading_corrupt_records: scan.has_leading_corrupt_records(),
                    });
                    let ends_exactly_at_checkpoint =
                        scan.ends_exactly_at_checkpoint(reader_last_record_id);
                    let (unread_bytes, acknowledged_prefix_bytes) =
                        scan.recovered_bytes_with_acknowledged_prefix();

                    if unread_bytes == 0 {
                        match evidence {
                            WindowBoundaryEvidence::ExactCheckpointBoundary => {
                                if let Some(record) = first_record {
                                    self.validate_exact_boundary_record(
                                        data_file_id,
                                        &data_file_path,
                                        reader_last_record_id,
                                        record,
                                    )?;
                                    return Err(self.contradictory_checkpoint_boundary_error(
                                        data_file_id,
                                        &data_file_path,
                                        reader_last_record_id,
                                        "file contains decoded records after the exact checkpoint boundary but none of its bytes are unread",
                                    ));
                                }
                                if acknowledged_prefix_bytes > 0 {
                                    return Err(self.contradictory_checkpoint_boundary_error(
                                        data_file_id,
                                        &data_file_path,
                                        reader_last_record_id,
                                        format!(
                                            "file after the exact checkpoint boundary contains {acknowledged_prefix_bytes} acknowledged-prefix bytes"
                                        ),
                                    ));
                                }
                                // Torn-only bytes after an exact boundary were trimmed; retain the
                                // established boundary.
                            }
                            WindowBoundaryEvidence::CorruptOnlyPending { .. } => {
                                if first_record.is_some() {
                                    evidence = if ends_exactly_at_checkpoint {
                                        WindowBoundaryEvidence::ExactCheckpointBoundary
                                    } else {
                                        WindowBoundaryEvidence::Unknown
                                    };
                                }
                            }
                            WindowBoundaryEvidence::Unknown => {
                                if ends_exactly_at_checkpoint {
                                    evidence = WindowBoundaryEvidence::ExactCheckpointBoundary;
                                }
                            }
                        }
                        continue;
                    }

                    match evidence {
                        WindowBoundaryEvidence::ExactCheckpointBoundary => {
                            if let Some(record) = first_record {
                                self.validate_exact_boundary_record(
                                    data_file_id,
                                    &data_file_path,
                                    reader_last_record_id,
                                    record,
                                )?;
                            }
                            if acknowledged_prefix_bytes > 0 {
                                return Err(self.contradictory_checkpoint_boundary_error(
                                    data_file_id,
                                    &data_file_path,
                                    reader_last_record_id,
                                    format!(
                                        "file after the exact checkpoint boundary contains {acknowledged_prefix_bytes} acknowledged-prefix bytes"
                                    ),
                                ));
                            }
                            exact_effective_file_id = Some(data_file_id);
                        }
                        WindowBoundaryEvidence::CorruptOnlyPending {
                            file_id: unresolved_file_id,
                        } => {
                            if let Some(record) = first_record {
                                if is_at_or_before_checkpoint_next(record.id) {
                                    return Ok(CheckpointReaderBoundary {
                                        file_id: data_file_id,
                                        starts_after_checkpoint: false,
                                    });
                                }
                                return Err(self.unclassified_corrupt_predecessor_error(
                                    unresolved_file_id,
                                    reader_last_record_id,
                                    data_file_id,
                                    Some(record.id),
                                ));
                            }
                            // Another corrupt-only file keeps the first unresolved file pending.
                        }
                        WindowBoundaryEvidence::Unknown => match first_record {
                            Some(_) => {
                                return Ok(CheckpointReaderBoundary {
                                    file_id: data_file_id,
                                    starts_after_checkpoint: false,
                                });
                            }
                            None if reader_last_record_id == 0 => {
                                // Nothing has been acknowledged, so a corrupt-only file at the
                                // start of the window is unambiguously entirely unread.
                                return Ok(CheckpointReaderBoundary {
                                    file_id: data_file_id,
                                    starts_after_checkpoint: true,
                                });
                            }
                            None => {
                                evidence = WindowBoundaryEvidence::CorruptOnlyPending {
                                    file_id: data_file_id,
                                };
                            }
                        },
                    }
                }
            }
        }

        Ok(CheckpointReaderBoundary {
            file_id: exact_effective_file_id.unwrap_or(writer_file_id),
            starts_after_checkpoint: exact_effective_file_id.is_some(),
        })
    }

    async fn validate_file_after_exact_boundary(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
    ) -> Result<(), ReaderError<T>> {
        match self
            .classify_checkpoint_data_file(data_file_id, data_file_path)
            .await?
        {
            DataFileClassification::Missing | DataFileClassification::Empty => Ok(()),
            DataFileClassification::KnownLastRecord { last_record_id } => {
                if last_record_id <= reader_last_record_id {
                    return Err(self.contradictory_checkpoint_boundary_error(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        format!(
                            "file ends with decoded record {last_record_id}, which is not after the previously established exact checkpoint boundary"
                        ),
                    ));
                }
                let Some(first_record) =
                    self.first_known_record_in_data_file(data_file_path).await?
                else {
                    return Err(self.contradictory_checkpoint_boundary_error(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        "final decoded record exists but no first decoded record boundary could be recovered after the exact checkpoint boundary",
                    ));
                };
                self.validate_exact_boundary_record(
                    data_file_id,
                    data_file_path,
                    reader_last_record_id,
                    first_record,
                )
            }
            DataFileClassification::NeedsBoundaryScan => {
                let boundary_file = CheckpointBoundaryFile {
                    id: data_file_id,
                    path: data_file_path,
                };
                let scan = CheckpointBoundaryScan::reader(boundary_file, reader_last_record_id);
                let scan = self.reconcile_checkpoint_boundary_data_file(scan).await?;
                let first_record = scan.first_known_record_id().map(|id| FirstKnownRecordInfo {
                    id,
                    has_leading_corrupt_records: scan.has_leading_corrupt_records(),
                });
                let (_unread_bytes, acknowledged_prefix_bytes) =
                    scan.recovered_bytes_with_acknowledged_prefix();
                if let Some(record) = first_record {
                    self.validate_exact_boundary_record(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        record,
                    )?;
                }
                if acknowledged_prefix_bytes > 0 {
                    return Err(self.contradictory_checkpoint_boundary_error(
                        data_file_id,
                        data_file_path,
                        reader_last_record_id,
                        format!(
                            "file after the exact checkpoint boundary contains {acknowledged_prefix_bytes} acknowledged-prefix bytes"
                        ),
                    ));
                }
                Ok(())
            }
        }
    }

    fn validate_exact_boundary_record(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
        record: FirstKnownRecordInfo,
    ) -> Result<(), ReaderError<T>> {
        if record.id <= reader_last_record_id {
            return Err(self.contradictory_checkpoint_boundary_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                format!(
                    "file begins with decoded record {} after the previously established exact checkpoint boundary",
                    record.id
                ),
            ));
        }
        if record.has_leading_corrupt_records
            && reader_last_record_id
                .checked_add(1)
                .is_some_and(|next_id| record.id == next_id)
        {
            return Err(self.contradictory_checkpoint_boundary_error(
                data_file_id,
                data_file_path,
                reader_last_record_id,
                format!(
                    "file has a complete corrupt prefix before decoded record {}, which cannot follow the exact checkpoint boundary",
                    record.id
                ),
            ));
        }
        Ok(())
    }

    fn unclassified_corrupt_predecessor_error(
        &self,
        unresolved_file_id: u16,
        reader_last_record_id: u64,
        later_file_id: u16,
        later_first_record_id: Option<u64>,
    ) -> ReaderError<T> {
        let unresolved_path = self.ledger().get_data_file_path(unresolved_file_id);
        let reason = match later_first_record_id {
            Some(first_record_id) => format!(
                "corrupt-only predecessor data file has no decoded record boundary and later data file {later_file_id} begins with record {first_record_id}, beyond the durable reader checkpoint; refusing to guess its acknowledged prefix"
            ),
            None => format!(
                "corrupt-only predecessor data file has no decoded record boundary and later data file {later_file_id} provides no decoded first record to classify it"
            ),
        };
        self.unrecoverable_checkpoint_error(
            unresolved_file_id,
            &unresolved_path,
            reader_last_record_id,
            reason,
        )
    }

    fn contradictory_checkpoint_boundary_error(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
        reader_last_record_id: u64,
        detail: impl Into<String>,
    ) -> ReaderError<T> {
        self.unrecoverable_checkpoint_error(
            data_file_id,
            data_file_path,
            reader_last_record_id,
            format!(
                "previously established exact checkpoint boundary at record {reader_last_record_id} conflicts with later data: {}",
                detail.into()
            ),
        )
    }

    /// Reads until the first structurally valid record token to recover its record ID and whether
    /// any complete corrupt frames preceded it, without mutating the data file.
    async fn first_known_record_in_data_file(
        &self,
        data_file_path: &Path,
    ) -> Result<Option<FirstKnownRecordInfo>, ReaderError<T>> {
        let data_file = match self
            .ledger()
            .filesystem()
            .open_file_readable(data_file_path)
            .await
        {
            Ok(data_file) => data_file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(ReaderError::Io { source }),
        };
        let mut record_reader = RecordReader::<FS::File, T>::new(data_file);
        let mut has_leading_corrupt_records = false;
        loop {
            match record_reader.try_next_record(true).await {
                Ok(Some(token)) => {
                    return Ok(Some(FirstKnownRecordInfo {
                        id: token.record_id(),
                        has_leading_corrupt_records,
                    }));
                }
                Ok(None) => return Ok(None),
                Err(error) if error.consumed_record_bytes().is_some() => {
                    has_leading_corrupt_records = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Uses the final record to cheaply determine whether a file is fully acknowledged or needs
    /// scanning.
    async fn classify_checkpoint_data_file(
        &self,
        data_file_id: u16,
        data_file_path: &Path,
    ) -> Result<DataFileClassification, ReaderError<T>> {
        let data_file_mmap = match self
            .ledger()
            .filesystem()
            .open_mmap_readable(data_file_path)
            .await
        {
            Ok(data_file_mmap) => data_file_mmap,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                error!(
                    data_file_id,
                    "Missing checkpointed data file before unread boundary; treating records as lost."
                );
                return Ok(DataFileClassification::Missing);
            }
            Err(e) => return Err(ReaderError::Io { source: e }),
        };

        if data_file_mmap.as_ref().is_empty() {
            return Ok(DataFileClassification::Empty);
        }

        match validate_record_archive(data_file_mmap.as_ref(), &Hasher::new()) {
            RecordStatus::Valid { id: last_record_id } => {
                let record = try_as_record_archive(data_file_mmap.as_ref())
                    .expect("record was already validated");
                let item = match decode_record_payload::<T>(record) {
                    Ok(item) => item,
                    Err(error) => {
                        warn!(
                            data_file_id,
                            %error,
                            "Final checkpoint record could not be decoded; scanning file boundary."
                        );
                        return Ok(DataFileClassification::NeedsBoundaryScan);
                    }
                };
                let record_events =
                    u64::try_from(item.event_count()).expect("event count should never exceed u64");
                if record_events == 0 {
                    warn!(
                        data_file_id,
                        last_record_id,
                        "Final checkpoint record has zero events; scanning file boundary."
                    );
                    return Ok(DataFileClassification::NeedsBoundaryScan);
                }
                Ok(DataFileClassification::KnownLastRecord {
                    last_record_id: last_record_id + record_events - 1,
                })
            }
            RecordStatus::Corrupted { .. } => {
                warn!(
                    data_file_id,
                    "Final checkpoint record has an invalid checksum; scanning file boundary."
                );
                Ok(DataFileClassification::NeedsBoundaryScan)
            }
            RecordStatus::FailedDeserialization(error) => {
                warn!(
                    data_file_id,
                    ?error,
                    "Final checkpoint record could not be deserialized; scanning file boundary."
                );
                Ok(DataFileClassification::NeedsBoundaryScan)
            }
        }
    }

    /// Scans a checkpoint boundary, applying whichever reader and writer bounds it carries.
    async fn reconcile_checkpoint_boundary_data_file<'a>(
        &self,
        mut scan: CheckpointBoundaryScan<'a>,
    ) -> Result<CheckpointBoundaryScan<'a>, ReaderError<T>> {
        let Some(data_file) = self.open_checkpoint_boundary_data_file(scan.file).await? else {
            return Ok(scan);
        };

        let mut record_reader = RecordReader::<FS::File, T>::new(data_file);

        let truncate_at = loop {
            let token = match self
                .try_next_checkpoint_record(&mut record_reader, &mut scan)
                .await?
            {
                CheckpointRecordRead::Record(token) => token,
                CheckpointRecordRead::EndOfFile => break None,
                CheckpointRecordRead::Truncate { offset } => break Some(offset),
            };
            let record_id = token.record_id();
            if let Some(offset) = Self::post_checkpoint_truncation_offset(&scan, record_id) {
                break Some(offset);
            }

            let record = Self::decode_checkpoint_record(&mut record_reader, token, &scan);
            if let Some(offset) = Self::checkpoint_crossing_truncation_offset(&scan, &record) {
                break Some(offset);
            }

            scan.include_record(&record);
        };

        // A reader checkpoint must identify an exact physical-record boundary. If it falls inside
        // a multi-event record, neither replay nor startup bypass can position the reader safely.
        if let (Some((record_id, last_record_id)), Some(reader_last_record_id)) = (
            scan.reader_checkpoint_overlap(),
            scan.acknowledged_through_record_id,
        ) {
            return Err(self.unrecoverable_checkpoint_error(
                scan.file.id,
                scan.file.path,
                reader_last_record_id,
                format!(
                    "reader record checkpoint falls inside record {record_id}..={last_record_id}"
                ),
            ));
        }

        // Windows does not permit truncating a file while the scan's read handle remains open.
        drop(record_reader);
        if let Some(offset) = truncate_at {
            self.truncate_data_file(scan.file.path, offset)
                .await
                .map_err(|source| ReaderError::Io { source })?;
        }

        Ok(scan)
    }

    /// Opens a boundary file while treating a missing checkpointed file as lost rather than fatal.
    async fn open_checkpoint_boundary_data_file(
        &self,
        file: CheckpointBoundaryFile<'_>,
    ) -> Result<Option<FS::File>, ReaderError<T>> {
        match self
            .ledger()
            .filesystem()
            .open_file_readable(file.path)
            .await
        {
            Ok(data_file) => Ok(Some(data_file)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                error!(
                    data_file_id = file.id,
                    "Missing checkpointed boundary data file; treating records as lost."
                );
                Ok(None)
            }
            Err(e) => Err(ReaderError::Io { source: e }),
        }
    }

    /// Reads the next checkpoint record, preserving complete corrupt frames while truncating torn
    /// tails at the last complete record boundary.
    async fn try_next_checkpoint_record(
        &self,
        record_reader: &mut RecordReader<FS::File, T>,
        scan: &mut CheckpointBoundaryScan<'_>,
    ) -> Result<CheckpointRecordRead, ReaderError<T>> {
        loop {
            match record_reader.try_next_record(true).await {
                Ok(Some(token)) => return Ok(CheckpointRecordRead::Record(token)),
                Ok(None) => return Ok(CheckpointRecordRead::EndOfFile),
                Err(e) => {
                    if let Some(record_bytes) = e.consumed_record_bytes() {
                        if scan.corrupt_record_is_provably_post_checkpoint() {
                            let record_start_offset = scan.current_offset();
                            self.ensure_truncation_suffix_safe(
                                scan,
                                record_start_offset,
                                "corrupt record",
                            )
                            .await?;
                            warn!(
                                data_file_id = scan.file.id,
                                truncate_at = record_start_offset,
                                record_bytes,
                                error = %e,
                                "Corrupt record is beyond writer checkpoint; truncating file."
                            );
                            return Ok(CheckpointRecordRead::Truncate {
                                offset: record_start_offset,
                            });
                        }

                        warn!(
                            data_file_id = scan.file.id,
                            record_start_offset = scan.current_offset(),
                            record_bytes,
                            error = %e,
                            "Preserving complete corrupt checkpoint record."
                        );
                        scan.include_corrupt_record(record_bytes);
                        continue;
                    }

                    if e.is_bad_read() {
                        let record_start_offset = scan.current_offset();
                        self.ensure_truncation_suffix_safe(
                            scan,
                            record_start_offset,
                            "incomplete record",
                        )
                        .await?;
                        warn!(
                            data_file_id = scan.file.id,
                            truncate_at = record_start_offset,
                            error = %e,
                            "Torn checkpoint tail; truncating file."
                        );
                        return Ok(CheckpointRecordRead::Truncate {
                            offset: record_start_offset,
                        });
                    }

                    return Err(e);
                }
            }
        }
    }

    /// Extracts checkpoint metadata while retaining validated byte spans for undecodable payloads.
    fn decode_checkpoint_record(
        record_reader: &mut RecordReader<FS::File, T>,
        token: ReadToken,
        scan: &CheckpointBoundaryScan<'_>,
    ) -> CheckpointRecord {
        let id = token.record_id();
        let bytes = token.record_bytes() as u64;
        let record = match record_reader.read_record(token) {
            Ok(record) => record,
            Err(error) => {
                warn!(
                    data_file_id = scan.file.id,
                    record_id = id,
                    record_bytes = bytes,
                    %error,
                    "Checkpoint record payload is undecodable; counting its bytes."
                );
                return CheckpointRecord::undecodable(id, bytes);
            }
        };
        let events: u64 = record
            .event_count()
            .try_into()
            .expect("Event count for a record cannot exceed 2^64 events.");
        if events == 0 {
            warn!(
                data_file_id = scan.file.id,
                record_id = id,
                record_bytes = bytes,
                "Checkpoint record payload is empty; counting its bytes."
            );
            return CheckpointRecord::undecodable(id, bytes);
        }

        let next_id = id + events;
        let last_id = next_id - 1;

        CheckpointRecord {
            id,
            bytes,
            events: Some(events),
            next_id: Some(next_id),
            last_id: Some(last_id),
        }
    }

    /// Returns the truncation boundary before a record outside the durable writer checkpoint.
    fn post_checkpoint_truncation_offset(
        scan: &CheckpointBoundaryScan<'_>,
        record_id: u64,
    ) -> Option<u64> {
        let writer_next_record_id = scan.writer_next_record_id?;
        if record_id < writer_next_record_id {
            return None;
        }

        let truncate_at = scan.current_offset();
        debug!(
            data_file_id = scan.file.id,
            writer_next_record_id,
            record_id,
            truncate_at,
            "Record starts beyond writer checkpoint; truncating file."
        );
        Some(truncate_at)
    }

    /// Returns the truncation boundary before a record that straddles the writer checkpoint.
    fn checkpoint_crossing_truncation_offset(
        scan: &CheckpointBoundaryScan<'_>,
        record: &CheckpointRecord,
    ) -> Option<u64> {
        let writer_next_record_id = scan.writer_next_record_id?;
        let next_id = record.next_id?;
        if next_id <= writer_next_record_id {
            return None;
        }

        let truncate_at = scan.current_offset();
        warn!(
            data_file_id = scan.file.id,
            writer_next_record_id,
            record_id = record.id,
            record_events = record
                .events
                .expect("a record with a next ID must have an event count"),
            truncate_at,
            "Record crosses writer checkpoint; truncating file."
        );
        Some(truncate_at)
    }

    /// Ensures truncating at `record_start_offset` cannot discard a complete valid later frame
    /// and that the bounded suffix scan completed its classification.
    async fn ensure_truncation_suffix_safe(
        &self,
        scan: &CheckpointBoundaryScan<'_>,
        record_start_offset: u64,
        record_description: &str,
    ) -> Result<(), ReaderError<T>> {
        let outcome = self
            .record_suffix_scan_outcome(scan.file.path, record_start_offset)
            .await?;
        match outcome {
            SuffixScanOutcome::NotFound => Ok(()),
            SuffixScanOutcome::Found => Err(self.unrecoverable_checkpoint_error(
                scan.file.id,
                scan.file.path,
                self.ledger().state().get_last_reader_record_id(),
                format!(
                    "{record_description} at offset {record_start_offset} is followed by a complete valid record; refusing to truncate the file"
                ),
            )),
            SuffixScanOutcome::BudgetExhausted => Err(self.unrecoverable_checkpoint_error(
                scan.file.id,
                scan.file.path,
                self.ledger().state().get_last_reader_record_id(),
                format!(
                    "suffix scan work budget exhausted while checking {record_description} at offset {record_start_offset}; refusing to truncate the file"
                ),
            )),
        }
    }

    /// Classifies the suffix at or after a candidate truncation offset with the shared bounded
    /// valid-record scan.
    async fn record_suffix_scan_outcome(
        &self,
        data_file_path: &Path,
        record_start_offset: u64,
    ) -> Result<SuffixScanOutcome, ReaderError<T>> {
        let data_file_mmap = self
            .ledger()
            .filesystem()
            .open_mmap_readable(data_file_path)
            .await
            .map_err(|source| ReaderError::Io { source })?;
        let Ok(start) = usize::try_from(record_start_offset) else {
            return Ok(SuffixScanOutcome::BudgetExhausted);
        };
        Ok(suffix_contains_complete_valid_record(
            data_file_mmap.as_ref(),
            start,
        ))
    }

    /// Returns the current writer file size before writer validation can create it.
    pub(super) async fn writer_data_file_size(&self) -> Result<Option<u64>, ReaderError<T>> {
        let data_file_path = self.ledger().get_current_writer_data_file_path();
        self.data_file_size(&data_file_path).await
    }

    /// Returns the physical file size, or `None` when the checkpointed file is missing.
    async fn data_file_size(&self, data_file_path: &Path) -> Result<Option<u64>, ReaderError<T>> {
        match self
            .ledger()
            .filesystem()
            .open_file_readable(data_file_path)
            .await
        {
            Ok(data_file) => data_file
                .metadata()
                .await
                .map(|metadata| Some(metadata.len()))
                .map_err(|source| ReaderError::Io { source }),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(ReaderError::Io { source: e }),
        }
    }

    /// Durably truncates a data file so recovery and later appends observe the same physical EOF.
    async fn truncate_data_file(&self, data_file_path: &Path, size: u64) -> io::Result<()> {
        self.ledger()
            .filesystem()
            .truncate_file(data_file_path, size)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use tokio::io::AsyncWriteExt;
    use vector_common::finalizer::OrderedFinalizer;

    use crate::{
        Bufferable,
        buffer_usage_data::BufferUsageHandle,
        test::{MultiEventRecord, SizedRecord, UndecodableRecord, with_temp_dir},
        variants::disk_v2::{
            DiskBufferConfigBuilder, Ledger, ProductionFilesystem, common::MAX_FILE_ID,
            writer::RecordWriter,
        },
    };

    use super::*;

    struct RecoveryFixture<T>
    where
        T: Bufferable,
    {
        reader: BufferReader<T, ProductionFilesystem>,
        ledger: Arc<Ledger<ProductionFilesystem>>,
    }

    impl<T> RecoveryFixture<T>
    where
        T: Bufferable,
    {
        async fn new(data_dir: &Path) -> Self {
            let config = DiskBufferConfigBuilder::from_path(data_dir)
                .build()
                .expect("creating buffer config should not fail");
            let ledger = Ledger::load_or_create(config, BufferUsageHandle::noop())
                .await
                .expect("ledger should not fail to load/create");
            let ledger = Arc::new(ledger);
            let (finalizer, _finalizer_stream) = OrderedFinalizer::new(None);
            let reader = BufferReader::new(Arc::clone(&ledger), finalizer);

            Self { reader, ledger }
        }

        async fn recover_unread_bytes(&self) -> u64 {
            let writer_file_size = self
                .reader
                .writer_data_file_size()
                .await
                .expect("writer file size should be readable");
            self.reader
                .reconcile_checkpoint_window(writer_file_size)
                .await
                .expect("recovery should not fail")
                .unread_buffer_size
        }

        fn set_checkpoint(
            &self,
            reader_file_id: u16,
            writer_file_id: u16,
            reader_last_record_id: u64,
            writer_next_record_id: u64,
        ) {
            self.set_reader_file_id(reader_file_id);
            self.set_writer_file_id(writer_file_id);

            let current_reader_last_record_id = self.ledger.state().get_last_reader_record_id();
            assert!(
                current_reader_last_record_id <= reader_last_record_id,
                "test fixture cannot move reader checkpoint record ID backward"
            );
            self.ledger.state().increment_last_reader_record_id(
                reader_last_record_id - current_reader_last_record_id,
            );

            let current_writer_next_record_id = self.ledger.state().get_next_writer_record_id();
            assert!(
                current_writer_next_record_id <= writer_next_record_id,
                "test fixture cannot move writer checkpoint record ID backward"
            );
            self.ledger.state().increment_next_writer_record_id(
                writer_next_record_id - current_writer_next_record_id,
            );
        }

        fn set_reader_file_id(&self, target_file_id: u16) {
            while self.ledger.get_current_reader_file_id() != target_file_id {
                self.ledger.increment_acked_reader_file_id();
            }
            self.ledger.publish_cleanup_reader_file_id_for_test();
        }

        fn set_writer_file_id(&self, target_file_id: u16) {
            while self.ledger.get_current_writer_file_id() != target_file_id {
                self.ledger.state().increment_writer_file_id();
            }
        }

        async fn write_record_values<I>(&self, data_file_id: u16, records: I) -> Vec<u64>
        where
            I: IntoIterator<Item = (u64, T)>,
        {
            let data_file_path = self.ledger.get_data_file_path(data_file_id);
            let data_file = self
                .ledger
                .filesystem()
                .open_file_writable_atomic(&data_file_path)
                .await
                .expect("data file should be created");
            let mut writer = RecordWriter::new(
                data_file,
                0,
                self.ledger.config().write_buffer_size,
                self.ledger.config().max_data_file_size,
                self.ledger.config().max_record_size,
            );
            let mut record_bytes = Vec::new();

            for (record_id, record) in records {
                let (bytes_written, flush_result) = writer
                    .write_record(record_id, record)
                    .await
                    .expect("record write should not fail");
                assert_eq!(None, flush_result);
                record_bytes
                    .push(u64::try_from(bytes_written).expect("record size should fit into u64"));
            }

            writer.flush().await.expect("flush should not fail");
            writer.sync_all().await.expect("sync should not fail");

            record_bytes
        }

        async fn append_data_file_bytes(&self, data_file_id: u16, bytes: &[u8]) {
            let data_file_path = self.ledger.get_data_file_path(data_file_id);
            let mut data_file = self
                .ledger
                .filesystem()
                .open_file_writable(&data_file_path)
                .await
                .expect("data file should open");
            data_file
                .write_all(bytes)
                .await
                .expect("data file append should not fail");
            data_file.sync_all().await.expect("sync should not fail");
        }

        async fn create_empty_data_file(&self, data_file_id: u16) {
            let data_file_path = self.ledger.get_data_file_path(data_file_id);
            let data_file = self
                .ledger
                .filesystem()
                .open_file_writable_atomic(&data_file_path)
                .await
                .expect("data file should be created");
            data_file.sync_all().await.expect("sync should not fail");
        }

        async fn data_file_size(&self, data_file_id: u16) -> u64 {
            let data_file_path = self.ledger.get_data_file_path(data_file_id);
            self.ledger
                .filesystem()
                .open_file_readable(&data_file_path)
                .await
                .expect("data file should open")
                .metadata()
                .await
                .expect("metadata should load")
                .len()
        }

        async fn data_file_exists(&self, data_file_id: u16) -> bool {
            let data_file_path = self.ledger.get_data_file_path(data_file_id);
            tokio::fs::try_exists(data_file_path)
                .await
                .expect("checking data file existence should not fail")
        }
    }

    impl RecoveryFixture<SizedRecord> {
        async fn write_sized_records(&self, data_file_id: u16, records: &[(u64, u32)]) -> Vec<u64> {
            self.write_record_values(
                data_file_id,
                records
                    .iter()
                    .map(|&(record_id, payload_size)| (record_id, SizedRecord::new(payload_size))),
            )
            .await
        }
    }

    impl RecoveryFixture<MultiEventRecord> {
        async fn write_multi_event_records(
            &self,
            data_file_id: u16,
            records: &[(u64, u32)],
        ) -> Vec<u64> {
            self.write_record_values(
                data_file_id,
                records.iter().map(|&(record_id, event_count)| {
                    (record_id, MultiEventRecord::new(event_count))
                }),
            )
            .await
        }
    }

    #[tokio::test]
    async fn same_file_window_counts_undecodable_record_bytes() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<UndecodableRecord>::new(&data_dir).await;
                let record_bytes = fixture
                    .write_record_values(0, [(1, UndecodableRecord)])
                    .await;
                fixture.set_checkpoint(0, 0, 0, 2);

                assert_eq!(record_bytes[0], fixture.recover_unread_bytes().await);
                assert_eq!(record_bytes[0], fixture.data_file_size(0).await);

                fixture.set_checkpoint(0, 0, 1, 2);
                assert_eq!(0, fixture.recover_unread_bytes().await);
                assert_eq!(record_bytes[0], fixture.data_file_size(0).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn same_file_window_counts_only_unread_checkpointed_records() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                let record_bytes = fixture
                    .write_sized_records(0, &[(1, 64), (2, 65), (3, 66), (4, 67)])
                    .await;

                fixture.set_checkpoint(0, 0, 1, 4);

                let expected_unread_bytes = record_bytes[1] + record_bytes[2];
                let expected_file_size = record_bytes[0] + expected_unread_bytes;

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(expected_file_size, fixture.data_file_size(0).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn reader_boundary_file_excludes_acknowledged_prefix() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                let reader_record_bytes = fixture
                    .write_sized_records(0, &[(1, 64), (2, 65), (3, 66)])
                    .await;
                fixture.create_empty_data_file(1).await;

                fixture.set_checkpoint(0, 1, 1, 4);

                let expected_unread_bytes = reader_record_bytes[1] + reader_record_bytes[2];

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(
                    reader_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(0).await
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn writer_boundary_file_excludes_post_checkpoint_tail() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                fixture.create_empty_data_file(0).await;
                let writer_record_bytes = fixture
                    .write_sized_records(1, &[(4, 64), (5, 65), (6, 66)])
                    .await;

                fixture.set_checkpoint(0, 1, 3, 6);

                let expected_unread_bytes = writer_record_bytes[0] + writer_record_bytes[1];

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(expected_unread_bytes, fixture.data_file_size(1).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn writer_boundary_file_truncates_record_crossing_checkpoint() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<MultiEventRecord>::new(&data_dir).await;
                fixture.create_empty_data_file(0).await;
                let writer_record_bytes = fixture
                    .write_multi_event_records(1, &[(1, 1), (2, 3), (5, 1)])
                    .await;

                fixture.set_checkpoint(0, 1, 0, 4);

                let expected_unread_bytes = writer_record_bytes[0];

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(expected_unread_bytes, fixture.data_file_size(1).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn torn_tail_is_truncated_to_last_valid_record_boundary() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                let record_bytes = fixture.write_sized_records(0, &[(1, 64), (2, 65)]).await;
                let expected_file_size = record_bytes.iter().sum::<u64>();
                fixture.append_data_file_bytes(0, &[0x01, 0x02, 0x03]).await;
                assert_eq!(expected_file_size + 3, fixture.data_file_size(0).await);

                fixture.set_checkpoint(0, 0, 0, 3);

                assert_eq!(expected_file_size, fixture.recover_unread_bytes().await);
                assert_eq!(expected_file_size, fixture.data_file_size(0).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn middle_data_file_uses_full_file_size() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                fixture.create_empty_data_file(0).await;
                let middle_record_bytes = fixture
                    .write_sized_records(1, &[(4, 64), (5, 65), (6, 66)])
                    .await;
                fixture.create_empty_data_file(2).await;

                fixture.set_checkpoint(0, 2, 3, 7);

                let expected_unread_bytes = middle_record_bytes.iter().sum::<u64>();

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(expected_unread_bytes, fixture.data_file_size(1).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn full_wrapped_checkpoint_window_counts_every_data_file() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                let mut expected_unread_bytes = 0;
                for data_file_id in 0..MAX_FILE_ID {
                    let record_id = u64::from(data_file_id) + 1;
                    expected_unread_bytes += fixture
                        .write_sized_records(data_file_id, &[(record_id, 64)])
                        .await[0];
                }

                // reader == next(writer) is ambiguous: unlike the empty reader-ahead recovery
                // state, every file ID exists here and all of their records are unread.
                fixture.set_checkpoint(0, MAX_FILE_ID - 1, 0, u64::from(MAX_FILE_ID) + 1);

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn missing_boundary_data_files_contribute_no_bytes() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;

                fixture.set_checkpoint(0, 0, 0, 1);
                assert_eq!(0, fixture.recover_unread_bytes().await);
                assert!(!fixture.data_file_exists(0).await);

                fixture.set_checkpoint(0, 1, 0, 1);
                assert_eq!(0, fixture.recover_unread_bytes().await);
                assert!(!fixture.data_file_exists(0).await);
                assert!(!fixture.data_file_exists(1).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn missing_middle_data_file_contributes_no_bytes() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                fixture.create_empty_data_file(0).await;
                fixture.create_empty_data_file(2).await;

                fixture.set_checkpoint(0, 2, 3, 7);

                assert_eq!(0, fixture.recover_unread_bytes().await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn missing_middle_data_files_do_not_prevent_recovery() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::new(&data_dir).await;
                let reader_record_bytes = fixture.write_sized_records(0, &[(1, 64), (2, 65)]).await;
                let first_existing_middle_record_bytes =
                    fixture.write_sized_records(2, &[(5, 66), (6, 67)]).await;
                let second_existing_middle_record_bytes =
                    fixture.write_sized_records(4, &[(9, 68), (10, 69)]).await;
                let writer_record_bytes = fixture
                    .write_sized_records(5, &[(11, 70), (12, 71), (13, 72)])
                    .await;

                assert!(!fixture.data_file_exists(1).await);
                assert!(!fixture.data_file_exists(3).await);

                fixture.set_checkpoint(0, 5, 1, 13);

                let expected_unread_bytes = reader_record_bytes[1]
                    + first_existing_middle_record_bytes.iter().sum::<u64>()
                    + second_existing_middle_record_bytes.iter().sum::<u64>()
                    + writer_record_bytes[0]
                    + writer_record_bytes[1];
                let expected_writer_file_size = writer_record_bytes[0] + writer_record_bytes[1];

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert!(!fixture.data_file_exists(1).await);
                assert!(!fixture.data_file_exists(3).await);
                assert_eq!(
                    first_existing_middle_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(2).await
                );
                assert_eq!(
                    second_existing_middle_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(4).await
                );
                assert_eq!(expected_writer_file_size, fixture.data_file_size(5).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn stale_data_file_cleanup_deletes_files_outside_checkpoint_window() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                for data_file_id in 0..MAX_FILE_ID {
                    fixture.create_empty_data_file(data_file_id).await;
                }

                fixture.set_checkpoint(2, 4, 3, 7);

                assert_eq!(
                    3,
                    fixture
                        .ledger
                        .cleanup_stale_data_files()
                        .await
                        .expect("cleanup should not fail")
                );
                assert!(!fixture.data_file_exists(0).await);
                assert!(!fixture.data_file_exists(1).await);
                assert!(fixture.data_file_exists(2).await);
                assert!(fixture.data_file_exists(3).await);
                assert!(fixture.data_file_exists(4).await);
                assert!(!fixture.data_file_exists(5).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn stale_data_file_cleanup_uses_last_published_reader_checkpoint() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                for data_file_id in 0..MAX_FILE_ID {
                    fixture.create_empty_data_file(data_file_id).await;
                }

                fixture.set_checkpoint(1, 4, 3, 7);

                fixture.ledger.increment_acked_reader_file_id();
                fixture.ledger.increment_acked_reader_file_id();

                assert_eq!(
                    2,
                    fixture
                        .ledger
                        .cleanup_stale_data_files()
                        .await
                        .expect("cleanup should not fail")
                );
                assert!(!fixture.data_file_exists(0).await);
                assert!(fixture.data_file_exists(1).await);
                assert!(fixture.data_file_exists(2).await);
                assert!(fixture.data_file_exists(3).await);
                assert!(fixture.data_file_exists(4).await);
                assert!(!fixture.data_file_exists(5).await);

                fixture.ledger.publish_cleanup_reader_file_id_for_test();

                assert_eq!(
                    2,
                    fixture
                        .ledger
                        .cleanup_stale_data_files()
                        .await
                        .expect("cleanup should not fail")
                );
                assert!(!fixture.data_file_exists(1).await);
                assert!(!fixture.data_file_exists(2).await);
                assert!(fixture.data_file_exists(3).await);
                assert!(fixture.data_file_exists(4).await);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn recovery_should_not_count_fully_acknowledged_middle_files() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                let acknowledged_reader_record_bytes =
                    fixture.write_sized_records(0, &[(1, 64), (2, 65)]).await;
                let acknowledged_middle_record_bytes =
                    fixture.write_sized_records(1, &[(3, 66), (4, 67)]).await;
                let unread_middle_record_bytes =
                    fixture.write_sized_records(2, &[(5, 68), (6, 69)]).await;
                let writer_record_bytes = fixture.write_sized_records(3, &[(7, 70), (8, 71)]).await;

                fixture.set_checkpoint(0, 3, 4, 9);

                let expected_unread_bytes = unread_middle_record_bytes.iter().sum::<u64>()
                    + writer_record_bytes.iter().sum::<u64>();

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(
                    acknowledged_reader_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(0).await
                );
                assert_eq!(
                    acknowledged_middle_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(1).await
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn recovery_skips_torn_fully_acknowledged_files_before_unread_start() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                let acknowledged_reader_record_bytes =
                    fixture.write_sized_records(0, &[(1, 64), (2, 65)]).await;
                fixture.append_data_file_bytes(0, &[0x01, 0x02, 0x03]).await;
                let acknowledged_middle_record_bytes =
                    fixture.write_sized_records(1, &[(3, 66), (4, 67)]).await;
                let unread_middle_record_bytes =
                    fixture.write_sized_records(2, &[(5, 68), (6, 69)]).await;
                let writer_record_bytes = fixture.write_sized_records(3, &[(7, 70), (8, 71)]).await;

                fixture.set_checkpoint(0, 3, 4, 9);

                let expected_unread_bytes = unread_middle_record_bytes.iter().sum::<u64>()
                    + writer_record_bytes.iter().sum::<u64>();

                assert_eq!(expected_unread_bytes, fixture.recover_unread_bytes().await);
                assert_eq!(
                    acknowledged_reader_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(0).await
                );
                assert_eq!(
                    acknowledged_middle_record_bytes.iter().sum::<u64>(),
                    fixture.data_file_size(1).await
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn predecessor_final_record_later_than_checkpoint_is_not_skipped() {
        with_temp_dir(|dir| {
            let data_dir = dir.to_path_buf();

            async move {
                let fixture = RecoveryFixture::<SizedRecord>::new(&data_dir).await;
                fixture
                    .write_sized_records(5, &[(5, 64), (6, 65), (7, 66)])
                    .await;
                fixture.write_sized_records(0, &[(8, 64)]).await;

                let previous_path = fixture.ledger.get_data_file_path(5);
                let writer_path = fixture.ledger.get_data_file_path(0);
                let previous = Some(CheckpointBoundaryFile {
                    id: 5,
                    path: &previous_path,
                });

                let error = fixture
                    .reader
                    .validate_reader_checkpoint_boundary(0, &writer_path, 6, previous)
                    .await
                    .expect_err(
                        "a predecessor final record later than the checkpoint must not skip exact validation",
                    );
                let message = error.to_string();
                assert!(
                    message.contains(
                        "records follow the reader record checkpoint in the retained data file"
                    ),
                    "{message}"
                );
                assert!(
                    !message.contains("precedes the first record"),
                    "the predecessor scan must not have been skipped: {message}"
                );
            }
        })
        .await;
    }
}
