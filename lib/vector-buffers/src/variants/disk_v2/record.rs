use std::{mem, ptr::addr_of};

use bytecheck::{CheckBytes, ErrorBox, StructCheckError};
use crc32fast::Hasher;
use rkyv::{
    AlignedVec, Archive, Archived, Serialize,
    boxed::ArchivedBox,
    with::{CopyOptimize, RefAsBox},
};

use super::{
    common::align16,
    ser::{DeserializeError, try_as_archive},
};

pub const RECORD_HEADER_LEN: usize = align16(mem::size_of::<ArchivedRecord<'_>>() + 8);

/// Result of checking if a buffer contained a valid record.
pub enum RecordStatus {
    /// The record was able to be read from the buffer, and the checksum is valid.
    ///
    /// Contains the ID for the given record, as well as the metadata.
    Valid { id: u64 },
    /// The record was able to be read from the buffer, but the checksum was not valid.
    Corrupted { calculated: u32, actual: u32 },
    /// The record was not able to be read from the buffer due to an error during deserialization.
    FailedDeserialization(DeserializeError),
}

/// Record container.
///
/// [`Record`] encapsulates the encoded form of a record written into the buffer.  It is a simple wrapper that
/// carries only the necessary metadata: the record checksum, and a record ID used internally for
/// properly tracking the state of the reader and writer.
///
/// # Warning
///
/// - Do not add fields to this struct.
/// - Do not remove fields from this struct.
/// - Do not change the type of fields in this struct.
/// - Do not change the order of fields this struct.
///
/// Doing so will change the serialized representation.  This will break things.
///
/// Do not do any of the listed things unless you _absolutely_ know what you're doing. :)
#[derive(Archive, Serialize, Debug)]
// Switch back to the derived implementation of CheckBytes once the upstream ICE issue is fixed.
//
// Upstream issue: https://github.com/rkyv/rkyv/issues/221
//#[archive_attr(derive(CheckBytes))]
pub struct Record<'a> {
    /// The checksum of the record.
    ///
    /// The checksum is CRC32C(BE(id) + BE(metadata) + payload), where BE(x) returns a byte slice of
    /// the given integer in big endian format.
    pub(super) checksum: u32,

    /// The record ID.
    ///
    /// This is monotonic across records.
    id: u64,

    /// The record metadata.
    ///
    /// Based on `Encodable::Metadata`.
    pub(super) metadata: u32,

    /// The record payload.
    ///
    /// This is the encoded form of the actual record itself.
    #[with(CopyOptimize, RefAsBox)]
    payload: &'a [u8],
}

// Manual implementation of CheckBytes required as the derived version currently causes an internal
// compiler error.
//
// Upstream issue: https://github.com/rkyv/rkyv/issues/221
impl<'a, C: ?Sized> CheckBytes<C> for ArchivedRecord<'a>
where
    rkyv::with::With<&'a [u8], RefAsBox>: Archive<Archived = ArchivedBox<[u8]>>,
    ArchivedBox<[u8]>: CheckBytes<C>,
{
    type Error = StructCheckError;
    unsafe fn check_bytes<'b>(
        value: *const Self,
        context: &mut C,
    ) -> Result<&'b Self, Self::Error> {
        // SAFETY: The `CheckBytes` contract guarantees that `value` is aligned and points to enough
        // bytes for `Self`; each field is validated before the final reference is created.
        unsafe {
            Archived::<u32>::check_bytes(addr_of!((*value).checksum), context)
                .unwrap_or_else(|error| match error {});
            Archived::<u64>::check_bytes(addr_of!((*value).id), context)
                .unwrap_or_else(|error| match error {});
            Archived::<u32>::check_bytes(addr_of!((*value).metadata), context)
                .unwrap_or_else(|error| match error {});
            ArchivedBox::<[u8]>::check_bytes(addr_of!((*value).payload), context).map_err(|e| {
                StructCheckError {
                    field_name: "payload",
                    inner: ErrorBox::new(e),
                }
            })?;
            Ok(&*value)
        }
    }
}

impl<'a> Record<'a> {
    /// Creates a [`Record`] from the ID and payload, and calculates the checksum.
    pub fn with_checksum(id: u64, metadata: u32, payload: &'a [u8], checksummer: &Hasher) -> Self {
        let checksum = generate_checksum(checksummer, id, metadata, payload);
        Self {
            checksum,
            id,
            metadata,
            payload,
        }
    }
}

impl ArchivedRecord<'_> {
    /// Gets the metadata of this record.
    pub fn metadata(&self) -> u32 {
        self.metadata
    }

    /// Gets the payload of this record.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Verifies if the stored checksum of this record matches the record itself.
    pub fn verify_checksum(&self, checksummer: &Hasher) -> RecordStatus {
        let calculated = generate_checksum(checksummer, self.id, self.metadata, &self.payload);
        if self.checksum == calculated {
            RecordStatus::Valid { id: self.id }
        } else {
            RecordStatus::Corrupted {
                calculated,
                actual: self.checksum,
            }
        }
    }
}

fn generate_checksum(checksummer: &Hasher, id: u64, metadata: u32, payload: &[u8]) -> u32 {
    let mut checksummer = checksummer.clone();
    checksummer.reset();

    checksummer.update(&id.to_be_bytes()[..]);
    checksummer.update(&metadata.to_be_bytes()[..]);
    checksummer.update(payload);
    checksummer.finalize()
}

/// Result of checking a recovery suffix for a complete valid record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SuffixScanOutcome {
    /// A complete, checksum-valid frame was found at or after the scan start.
    Found,
    /// The entire suffix was scanned without finding a complete valid frame.
    NotFound,
    /// The bounded scan work budget was exhausted before the suffix could be classified.
    BudgetExhausted,
}

/// Minimum total candidate payload bytes copied while scanning a recovery suffix.
///
/// The budget scales with the suffix buffer length (allowing at least one candidate as large as
/// the file) while bounding repeated overlapping copies. Exhausting the budget must make recovery
/// fail closed instead of treating the suffix as safe to discard.
const MIN_SUFFIX_SCAN_COPY_BUDGET: usize = 1024 * 1024;

/// Maximum number of candidate frames validated during one suffix scan.
const MAX_SUFFIX_SCAN_CANDIDATES: usize = 64 * 1024;

/// Maximum number of delimiter positions examined during one suffix scan.
///
/// This is the default maximum data-file size, so a complete default-sized file can still be
/// scanned; larger buffers fail closed if no valid suffix is established within the budget.
const MAX_SUFFIX_SCAN_OFFSETS: usize = 128 * 1024 * 1024;

fn suffix_scan_copy_budget(buf_len: usize) -> usize {
    buf_len.saturating_mul(2).max(MIN_SUFFIX_SCAN_COPY_BUDGET)
}

/// Checks whether any complete, checksum-valid frame starts at or after `start`.
///
/// Recovery uses this only to refuse an irreversible truncation when an incomplete frame might be
/// hiding a later intact record. It is deliberately conservative and bounded: candidate payload
/// copies and validations are capped so adversarial length words cannot cause quadratic work.
pub(super) fn suffix_contains_complete_valid_record(buf: &[u8], start: usize) -> SuffixScanOutcome {
    if start >= buf.len() {
        return SuffixScanOutcome::NotFound;
    }

    let copy_budget = suffix_scan_copy_budget(buf.len());
    let mut copied_bytes = 0usize;
    let mut candidate_checks = 0usize;
    let mut offsets_examined = 0usize;
    let mut aligned = AlignedVec::new();
    let mut offset = start;
    while offset + 8 <= buf.len() {
        if offsets_examined >= MAX_SUFFIX_SCAN_OFFSETS {
            return SuffixScanOutcome::BudgetExhausted;
        }
        offsets_examined += 1;
        let length = u64::from_be_bytes(
            buf[offset..offset + 8]
                .try_into()
                .expect("slice is exactly eight bytes"),
        );
        let Ok(record_len) = usize::try_from(length) else {
            offset += 1;
            continue;
        };
        let Some(payload_start) = offset.checked_add(8) else {
            break;
        };
        let Some(payload_end) = payload_start.checked_add(record_len) else {
            offset += 1;
            continue;
        };

        if record_len > 0 && payload_end <= buf.len() {
            if candidate_checks >= MAX_SUFFIX_SCAN_CANDIDATES {
                return SuffixScanOutcome::BudgetExhausted;
            }
            let Some(next_copied) = copied_bytes.checked_add(record_len) else {
                return SuffixScanOutcome::BudgetExhausted;
            };
            if next_copied > copy_budget {
                return SuffixScanOutcome::BudgetExhausted;
            }
            copied_bytes = next_copied;
            candidate_checks += 1;

            aligned.clear();
            aligned.extend_from_slice(&buf[payload_start..payload_end]);
            if matches!(
                validate_record_archive(aligned.as_slice(), &Hasher::new()),
                RecordStatus::Valid { .. }
            ) {
                return SuffixScanOutcome::Found;
            }
        }

        offset += 1;
    }

    SuffixScanOutcome::NotFound
}

/// Checks whether the given buffer contains a valid [`Record`] archive.
///
/// The record archive is assumed to have been serialized as the very last item in `buf`, and
/// it is also assumed that the provided `buf` has an alignment of 8 bytes.
///
/// If a record archive was able to be read from the buffer, then the status will indicate whether
/// or not the checksum in the record matched the recalculated checksum.  Otherwise, the
/// deserialization error encountered will be provided, which describes the error in a more verbose,
/// debugging-oriented fashion.
#[cfg_attr(test, instrument(skip_all, level = "trace"))]
pub fn validate_record_archive(buf: &[u8], checksummer: &Hasher) -> RecordStatus {
    match try_as_record_archive(buf) {
        Ok(archive) => archive.verify_checksum(checksummer),
        Err(e) => RecordStatus::FailedDeserialization(e),
    }
}

/// Attempts to deserialize an archived record from the given buffer.
///
/// The record archive is assumed to have been serialized as the very last item in `buf`, and
/// it is also assumed that the provided `buf` has an alignment of 16 bytes.
///
/// If a record archive was able to be read from the buffer, then a reference to its archived form
/// will be returned.  Otherwise, the deserialization error encountered will be provided, which describes the error in a more verbose,
/// debugging-oriented fashion.
#[cfg_attr(test, instrument(skip_all, level = "trace"))]
pub fn try_as_record_archive(buf: &[u8]) -> Result<&ArchivedRecord<'_>, DeserializeError> {
    try_as_archive::<Record<'_>>(buf)
}
