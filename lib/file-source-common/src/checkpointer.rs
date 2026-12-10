use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, BufReader},
    sync::Mutex,
};
use tracing::{error, info, warn};

use super::{FilePosition, fingerprinter::FileFingerprint};

const TMP_FILE_NAME: &str = "checkpoints.new.json";
pub const CHECKPOINT_FILE_NAME: &str = "checkpoints.json";
const EXPIRATION_GRACE_DURATION: chrono::Duration = chrono::Duration::seconds(60);

/// This enum represents the file format of checkpoints persisted to disk. Right
/// now there is only one variant, but any incompatible changes will require and
/// additional variant to be added here and handled anywhere that we transit
/// this format.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "version", rename_all = "snake_case")]
enum State {
    #[serde(rename = "1")]
    V1 { checkpoints: BTreeSet<Checkpoint> },
}

/// A simple JSON-friendly struct of the fingerprint/position pair, since
/// fingerprints as objects cannot be keys in a plain JSON map.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
struct Checkpoint {
    fingerprint: FileFingerprint,
    position: FilePosition,
    modified: DateTime<Utc>,
}

pub struct Checkpointer {
    tmp_file_path: PathBuf,
    stable_file_path: PathBuf,
    checkpoints: Arc<CheckpointsView>,
    last: Mutex<Option<State>>,
}

/// Identifies *which* watcher a checkpoint belongs to.
///
/// A fingerprint names content, not a reader: the same value can be held by one watcher, retired by
/// a rewrite, then held by a different file whose first lines happen to hash the same. An
/// acknowledgement carries the fingerprint captured when its line was *read*, so without a second
/// term there is no way to tell a live reader's progress from a previous owner's late arrival --
/// and accepting the latter resumes a reader past content it never emitted.
///
/// Runtime-only, and deliberately not persisted: after a restart there are no acknowledgements in
/// flight, so a loaded checkpoint has no owner until a watcher registers for it.
pub type OwnerGeneration = u64;

/// The checkpoint owned by one reader. A fingerprint identifies persisted content; the
/// generation identifies the reader, and its initial position must belong to that reader.
#[derive(Debug, Clone, Copy)]
pub struct ReaderCheckpoint {
    pub fingerprint: FileFingerprint,
    pub generation: OwnerGeneration,
    pub position: FilePosition,
}

/// Where a newly watched file starts reading, as selected by [`CheckpointsView::get_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPosition {
    pub position: FilePosition,
    /// What may be persisted: the records between here and `position` were read but not
    /// acknowledged.
    pub acknowledged: FilePosition,
    /// Whether `acknowledged` may be persisted before a new acknowledgement.
    pub durable: bool,
    /// Whether it is a live reader's progress, so a gzip copy is decoded up to it rather than
    /// treated as already processed.
    pub resume_gzip: bool,
    /// The live reader the position comes from. It may expire before the new one is registered.
    pub resumed_from: Option<OwnerGeneration>,
}

/// Progress of an independently owned reader. An incomplete fingerprint is not a key borrowed
/// from another file: it stays absent until discovery can identify this reader's content.
#[allow(
    clippy::struct_excessive_bools,
    reason = "Checkpoint lifecycle flags are independent of gzip skip state."
)]
#[derive(Debug)]
struct GenerationCheckpoint {
    fingerprint: Option<FileFingerprint>,
    provisional_fingerprint: Option<FileFingerprint>,
    acknowledged: FilePosition,
    /// Whether this generation acknowledged a record itself, unlike durability inherited on reset.
    has_acknowledgement: bool,
    /// End of the last record with a terminal status, delivered or not; only gates expiry.
    finalized: FilePosition,
    /// Whether this generation represents progress that should survive a restart.
    durable: bool,
    /// Whether this reader deliberately skipped its gzip backlog.
    gzip_skipped: bool,
    /// A copy handoff replaced this generation for runtime resume lookups.
    superseded_by_copy: bool,
    /// Readers that continue from this one, each with the position it took over at.
    resumed_by: Vec<(OwnerGeneration, FilePosition)>,
    read_position: FilePosition,
    acknowledgement_target: FilePosition,
    completed_at: Option<DateTime<Utc>>,
    modified: DateTime<Utc>,
}

/// Generations whose progress a newly watched file may resume from. A reader superseded by its
/// copy only counts once no other live generation holds the fingerprint.
fn runtime_readers_for<'a>(
    fng: FileFingerprint,
    readers: &'a HashMap<OwnerGeneration, GenerationCheckpoint>,
    index: &'a HashMap<FileFingerprint, HashSet<OwnerGeneration>>,
) -> impl Iterator<Item = (OwnerGeneration, &'a GenerationCheckpoint)> {
    let has_live_reader = index
        .get(&fng)
        .into_iter()
        .flatten()
        .filter_map(|generation| readers.get(generation))
        .any(|reader| !reader.superseded_by_copy);

    index
        .get(&fng)
        .into_iter()
        .flatten()
        .filter_map(|generation| Some((*generation, readers.get(generation)?)))
        .filter(move |(_, reader)| !has_live_reader || !reader.superseded_by_copy)
}

/// A superseded reader's read position can end inside a record; resume at its emitted boundary.
fn runtime_position(reader: &GenerationCheckpoint) -> FilePosition {
    if reader.superseded_by_copy {
        reader
            .read_position
            .min(reader.acknowledgement_target)
            .max(reader.acknowledged)
    } else {
        reader.read_position.max(reader.acknowledged)
    }
}

/// Apply a record's terminal status to its reader and to every reader that continues from it.
fn advance_reader(
    readers: &mut HashMap<OwnerGeneration, GenerationCheckpoint>,
    generation: OwnerGeneration,
    position: FilePosition,
    delivered: bool,
) {
    // Not recursive: repeated copy handoffs can link any number of readers.
    let mut pending = vec![(generation, position)];
    while let Some((generation, position)) = pending.pop() {
        let Some(reader) = readers.get_mut(&generation) else {
            continue;
        };
        reader.finalized = reader.finalized.max(position);
        if delivered {
            reader.acknowledged = reader.acknowledged.max(position);
            reader.durable = true;
            reader.modified = Utc::now();
        }
        pending.extend(
            reader
                .resumed_by
                .iter()
                .map(|&(successor, start)| (successor, position.min(start))),
        );
    }
}

/// Link a reader to the one it continues from, and inherit what that one has acknowledged.
fn link_reader(
    readers: &mut HashMap<OwnerGeneration, GenerationCheckpoint>,
    previous: OwnerGeneration,
    generation: OwnerGeneration,
) {
    let Some(start) = readers.get(&generation).map(|reader| reader.read_position) else {
        return;
    };
    let Some(previous) = readers.get_mut(&previous) else {
        return;
    };
    previous.resumed_by.push((generation, start));
    let (acknowledged, finalized) = (previous.acknowledged, previous.finalized);
    let (target, durable) = (previous.acknowledgement_target, previous.durable);
    if let Some(reader) = readers.get_mut(&generation) {
        reader.acknowledged = acknowledged.min(start);
        reader.finalized = finalized.min(start);
        reader.acknowledgement_target = target.min(start);
        reader.durable |= durable;
    }
}

/// Hands out the generation numbers. Process-wide, so two watchers never share one.
static NEXT_OWNER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Claim a generation for a watcher about to be installed on a fingerprint.
pub fn next_owner_generation() -> OwnerGeneration {
    NEXT_OWNER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A thread-safe handle for reading and writing checkpoints in-memory across
/// multiple threads.
#[derive(Debug, Default)]
pub struct CheckpointsView {
    readers: RwLock<HashMap<OwnerGeneration, GenerationCheckpoint>>,
    // Always lock readers first. The index is updated under its write lock, so readers and
    // snapshots cannot observe a partially published ownership transition.
    reader_fingerprints: RwLock<HashMap<FileFingerprint, HashSet<OwnerGeneration>>>,
    /// Unclaimed positions loaded from disk; never writable by acknowledgements.
    loaded: DashMap<FileFingerprint, Checkpoint>,
}

impl CheckpointsView {
    /// Acknowledge only the reader captured when the record was emitted. Unknown generations
    /// are expired or invalidated; they must never fall back to fingerprint ownership.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn acknowledge_reader(&self, generation: OwnerGeneration, position: FilePosition) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        if let Some(reader) = readers.get_mut(&generation) {
            reader.has_acknowledgement = true;
        }
        advance_reader(&mut readers, generation, position, true);
    }

    /// Mark a terminal non-delivered record without advancing the persisted offset.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn finalize_reader(&self, generation: OwnerGeneration, position: FilePosition) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        advance_reader(&mut readers, generation, position, false);
    }

    /// Continue from a reader whose records may still be awaiting acknowledgement. `generation`
    /// was just registered where it starts reading, and only what `previous` has acknowledged may
    /// be persisted for it. Later statuses of those records reach both readers.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn resume_reader(&self, previous: OwnerGeneration, generation: OwnerGeneration) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        link_reader(&mut readers, previous, generation);
    }

    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    #[must_use]
    pub fn get(&self, fng: FileFingerprint) -> Option<FilePosition> {
        let readers = self.readers.read().expect("reader checkpoints poisoned");
        let index = self
            .reader_fingerprints
            .read()
            .expect("reader index poisoned");
        let loaded = self.loaded.get(&fng).map(|entry| entry.position);
        runtime_readers_for(fng, &readers, &index)
            .map(|(_, reader)| runtime_position(reader))
            .chain(loaded)
            .min()
    }

    /// Select where a newly watched file with this fingerprint starts reading. Checkpoints loaded
    /// from disk count only with `include_loaded`; live readers' progress always does.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    #[must_use]
    pub fn get_start(&self, fng: FileFingerprint, include_loaded: bool) -> Option<StartPosition> {
        let readers = self.readers.read().expect("reader checkpoints poisoned");
        let index = self
            .reader_fingerprints
            .read()
            .expect("reader index poisoned");
        let mut live: Vec<_> = runtime_readers_for(fng, &readers, &index).collect();
        // Of equal positions, resume the one with the least acknowledged.
        live.sort_unstable_by_key(|(_, reader)| (runtime_position(reader), reader.acknowledged));
        let live = live.into_iter().map(|(generation, reader)| StartPosition {
            position: runtime_position(reader),
            acknowledged: reader.acknowledged,
            durable: reader.durable,
            resume_gzip: !reader.gzip_skipped,
            resumed_from: Some(generation),
        });
        let loaded = self
            .loaded
            .get(&fng)
            .filter(|_| include_loaded)
            .map(|entry| StartPosition {
                position: entry.position,
                acknowledged: entry.position,
                durable: true,
                resume_gzip: false,
                resumed_from: None,
            });
        // The lowest position wins; equal positions combine their flags.
        live.chain(loaded).reduce(|selected, candidate| {
            match candidate.position.cmp(&selected.position) {
                std::cmp::Ordering::Less => candidate,
                std::cmp::Ordering::Equal => StartPosition {
                    durable: selected.durable || candidate.durable,
                    resume_gzip: selected.resume_gzip || candidate.resume_gzip,
                    ..selected
                },
                std::cmp::Ordering::Greater => selected,
            }
        })
    }

    /// Record whether this live reader intentionally skipped a gzip backlog.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn set_reader_gzip_read_skipped(&self, generation: OwnerGeneration, skipped: bool) {
        if let Some(reader) = self
            .readers
            .write()
            .expect("reader checkpoints poisoned")
            .get_mut(&generation)
        {
            reader.gzip_skipped = skipped;
        }
    }

    /// Return the current progress for one reader, without including other generations that share
    /// its fingerprint. Where a reader was merely opened is not progress: until it emits a record,
    /// it has none beyond its checkpoint, however much of the file it was told to skip.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn get_reader_position(&self, generation: OwnerGeneration) -> Option<FilePosition> {
        self.readers
            .read()
            .expect("reader checkpoints poisoned")
            .get(&generation)
            .map(|reader| {
                if reader.acknowledgement_target > reader.acknowledged {
                    reader.read_position.max(reader.acknowledged)
                } else if reader.durable {
                    reader.acknowledged
                } else {
                    0
                }
            })
    }

    /// Return the last position that is safe to persist, excluding a rotation drain that is still
    /// waiting for acknowledgements. This is used before repointing the old watcher.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn get_acknowledged(&self, fng: FileFingerprint) -> Option<FilePosition> {
        let readers = self.readers.read().expect("reader checkpoints poisoned");
        let index = self
            .reader_fingerprints
            .read()
            .expect("reader index poisoned");
        index
            .get(&fng)
            .into_iter()
            .flatten()
            .filter_map(|generation| readers.get(generation))
            .map(|reader| reader.acknowledged)
            .chain(self.loaded.get(&fng).map(|entry| entry.position))
            .min()
    }

    // Call only while holding the readers write lock; all index readers acquire readers first.
    fn index_reader(
        &self,
        generation: OwnerGeneration,
        old: Option<FileFingerprint>,
        new: Option<FileFingerprint>,
    ) {
        if old == new {
            return;
        }
        let mut index = self
            .reader_fingerprints
            .write()
            .expect("reader index poisoned");
        if let Some(old) = old
            && let Some(generations) = index.get_mut(&old)
        {
            generations.remove(&generation);
            if generations.is_empty() {
                index.remove(&old);
            }
        }
        if let Some(new) = new {
            index.entry(new).or_default().insert(generation);
        }
    }

    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn register_reader(
        &self,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
    ) {
        self.register_reader_with_durability(fingerprint, generation, position, false, false);
    }

    /// Register a reader that resumes from a selected checkpoint, including a zero checkpoint.
    pub fn register_reader_from_checkpoint(
        &self,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
    ) {
        self.register_reader_with_durability(fingerprint, generation, position, true, false);
    }

    /// Register a reader opened where [`Self::get_start`] selected. The reader it resumes may have
    /// expired since; `start` still tells what that one had acknowledged.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn register_reader_at_start(
        &self,
        fingerprint: FileFingerprint,
        generation: OwnerGeneration,
        start: StartPosition,
    ) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        self.insert_reader(
            &mut readers,
            Some(fingerprint),
            generation,
            start.position,
            start.durable,
            false,
        );
        if let Some(reader) = readers.get_mut(&generation) {
            reader.acknowledged = start.acknowledged;
        }
        if let Some(previous) = start.resumed_from {
            link_reader(&mut readers, previous, generation);
        }
    }

    /// Register a reset generation, preserving a stored checkpoint if its previous owner is gone.
    pub fn register_reader_for_reset(
        &self,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
    ) {
        self.register_reader_with_durability(fingerprint, generation, position, false, true);
    }

    fn register_reader_with_durability(
        &self,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
        durable: bool,
        durable_if_loaded: bool,
    ) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        self.insert_reader(
            &mut readers,
            fingerprint,
            generation,
            position,
            durable,
            durable_if_loaded,
        );
    }

    fn insert_reader(
        &self,
        readers: &mut HashMap<OwnerGeneration, GenerationCheckpoint>,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
        durable: bool,
        durable_if_loaded: bool,
    ) {
        // Consume any bootstrap entry in the same transaction as publishing the generation;
        // otherwise snapshots keep taking the minimum with the stale on-disk position forever.
        let loaded_checkpoint =
            fingerprint.is_some_and(|fingerprint| self.loaded.remove(&fingerprint).is_some());
        let previous = readers.insert(
            generation,
            GenerationCheckpoint {
                fingerprint,
                provisional_fingerprint: None,
                acknowledged: position,
                has_acknowledgement: false,
                finalized: position,
                durable: durable || (durable_if_loaded && loaded_checkpoint),
                gzip_skipped: false,
                superseded_by_copy: false,
                resumed_by: Vec::new(),
                read_position: position,
                acknowledgement_target: position,
                completed_at: None,
                modified: Utc::now(),
            },
        );
        self.index_reader(
            generation,
            previous.and_then(|reader| reader.fingerprint),
            fingerprint,
        );
    }

    /// Publish both sides of a rotation in one snapshot transaction. An incomplete replacement
    /// reserves the former key at zero until its actual fingerprint is known.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn replace_reader(
        &self,
        previous: ReaderCheckpoint,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        emitted_position: FilePosition,
    ) {
        self.replace_reader_at_position(previous, fingerprint, generation, 0, emitted_position);
    }

    /// Publish a replacement reader that starts at a given position.
    ///
    /// This is used when a copied path has the same fingerprint as the reader it replaces. The
    /// previous reader's saved position applies to the copied prefix too. Records before it may
    /// still be awaiting acknowledgement: see [`Self::resume_reader`].
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn replace_reader_at_position(
        &self,
        previous: ReaderCheckpoint,
        fingerprint: Option<FileFingerprint>,
        generation: OwnerGeneration,
        position: FilePosition,
        emitted_position: FilePosition,
    ) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let previous_durable = readers
            .get(&previous.generation)
            .is_some_and(|reader| reader.durable);
        if let Some(reader) = readers.get_mut(&previous.generation) {
            reader.read_position = previous.position;
            reader.acknowledgement_target = emitted_position;
        }
        let loaded_checkpoint =
            fingerprint.is_some_and(|fingerprint| self.loaded.remove(&fingerprint).is_some());
        let replaced = readers.insert(
            generation,
            GenerationCheckpoint {
                fingerprint,
                provisional_fingerprint: fingerprint.is_none().then_some(previous.fingerprint),
                acknowledged: position,
                has_acknowledgement: false,
                finalized: position,
                durable: loaded_checkpoint
                    || (previous_durable
                        && fingerprint
                            .is_none_or(|fingerprint| fingerprint == previous.fingerprint)),
                gzip_skipped: false,
                superseded_by_copy: false,
                resumed_by: Vec::new(),
                read_position: position,
                acknowledgement_target: position,
                completed_at: None,
                modified: Utc::now(),
            },
        );
        self.index_reader(
            generation,
            replaced.and_then(|reader| reader.fingerprint),
            fingerprint,
        );
    }

    /// Bind a completed fingerprint without changing the reader's identity or invalidating lines
    /// already travelling downstream with that generation and its former provisional key.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn bind_reader(&self, generation: OwnerGeneration, fingerprint: FileFingerprint) -> bool {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let Some(reader) = readers.get_mut(&generation) else {
            return false;
        };
        let old = reader.fingerprint;
        let provisional = reader.provisional_fingerprint;
        let binding_changed = old != Some(fingerprint) || reader.provisional_fingerprint.is_some();
        let loaded_checkpoint = self.loaded.remove(&fingerprint).is_some();
        if binding_changed {
            reader.fingerprint = Some(fingerprint);
            reader.provisional_fingerprint = None;
            reader.durable = loaded_checkpoint
                || reader.has_acknowledgement
                || (reader.durable
                    && (old == Some(fingerprint) || provisional == Some(fingerprint)));
            reader.modified = Utc::now();
            self.index_reader(generation, old, Some(fingerprint));
        } else if loaded_checkpoint {
            reader.durable = true;
        }
        true
    }

    /// The complete fingerprint of the content this reader is bound to.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn reader_fingerprint(&self, generation: OwnerGeneration) -> Option<FileFingerprint> {
        self.readers
            .read()
            .expect("reader checkpoints poisoned")
            .get(&generation)
            .and_then(|reader| reader.fingerprint)
    }

    /// A short replacement may finish its fingerprint only after becoming an archive.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn reader_needs_fingerprint(&self, generation: OwnerGeneration) -> bool {
        self.readers
            .read()
            .expect("reader checkpoints poisoned")
            .get(&generation)
            .is_some_and(|reader| reader.fingerprint.is_none())
    }

    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn finish_reader(&self, generation: OwnerGeneration, read_position: FilePosition) {
        if let Some(reader) = self
            .readers
            .write()
            .expect("reader checkpoints poisoned")
            .get_mut(&generation)
        {
            reader.read_position = read_position;
            reader.completed_at = Some(Utc::now());
        }
    }

    /// Drop a displaced reader at once when no acknowledgement is pending: kept until expiry, its
    /// position would still constrain the persisted minimum of the fingerprint it shared.
    /// Otherwise finish it like [`Self::finish_reader`].
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn discard_reader(&self, generation: OwnerGeneration, read_position: FilePosition) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let Some(reader) = readers.get_mut(&generation) else {
            return;
        };
        if reader.finalized < reader.acknowledgement_target {
            reader.read_position = read_position;
            reader.completed_at = Some(Utc::now());
        } else if let Some(reader) = readers.remove(&generation) {
            self.index_reader(generation, reader.fingerprint, None);
        }
    }

    /// Exclude a reader replaced by its copy from resume lookups: its read position can end inside
    /// a record the copy has since completed. Its acknowledgements still constrain `get_state`.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn supersede_reader(&self, generation: OwnerGeneration) {
        if let Some(reader) = self
            .readers
            .write()
            .expect("reader checkpoints poisoned")
            .get_mut(&generation)
        {
            reader.superseded_by_copy = true;
        }
    }

    /// Track consumed bytes and the last emitted record separately: discarded oversized lines
    /// advance the reader but can never produce a downstream acknowledgement.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn record_read(
        &self,
        generation: OwnerGeneration,
        position: FilePosition,
        emitted_position: Option<FilePosition>,
    ) {
        if let Some(reader) = self
            .readers
            .write()
            .expect("reader checkpoints poisoned")
            .get_mut(&generation)
        {
            reader.read_position = position;
            if let Some(emitted_position) = emitted_position {
                reader.acknowledgement_target = reader.acknowledgement_target.max(emitted_position);
            }
        }
    }

    /// Include final fragments emitted outside the regular read loop, for example during removal.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn record_emitted(
        &self,
        positions: impl IntoIterator<Item = (OwnerGeneration, FilePosition)>,
    ) {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        for (generation, position) in positions {
            if let Some(reader) = readers.get_mut(&generation) {
                reader.acknowledgement_target = reader.acknowledgement_target.max(position);
            }
        }
    }

    /// Rewrites invalidate the old content, unlike rotation, which retains an opened inode.
    pub fn restart_reader(
        &self,
        fingerprint: FileFingerprint,
        old: OwnerGeneration,
        new: OwnerGeneration,
    ) -> bool {
        self.restart_reader_as(Some(fingerprint), old, new)
    }

    /// Restart a rewritten reader while retaining its previous generation for a possible archive.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn restart_reader_preserving_previous_checkpoint(
        &self,
        new_fingerprint: FileFingerprint,
        old: OwnerGeneration,
        new: OwnerGeneration,
    ) -> bool {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let Some(previous) = readers.get_mut(&old) else {
            return false;
        };
        let loaded_checkpoint = self.loaded.remove(&new_fingerprint).is_some();
        // Only a reset of the same content overrides stored progress; new content starts fresh.
        let durable = loaded_checkpoint
            || (previous.durable && previous.fingerprint == Some(new_fingerprint));
        previous.read_position = previous.read_position.min(previous.acknowledgement_target);
        previous.provisional_fingerprint = None;
        previous.completed_at = Some(Utc::now());
        let replaced = readers.insert(
            new,
            GenerationCheckpoint {
                fingerprint: Some(new_fingerprint),
                provisional_fingerprint: None,
                acknowledged: 0,
                has_acknowledgement: false,
                finalized: 0,
                durable,
                gzip_skipped: false,
                superseded_by_copy: false,
                resumed_by: Vec::new(),
                read_position: 0,
                acknowledgement_target: 0,
                completed_at: None,
                modified: Utc::now(),
            },
        );
        self.index_reader(
            new,
            replaced.and_then(|reader| reader.fingerprint),
            Some(new_fingerprint),
        );
        true
    }

    /// Restart an incompletely fingerprinted rewrite while retaining its previous generation for
    /// a possible archive.
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn restart_reader_preserving_previous_checkpoint_without_fingerprint(
        &self,
        old: OwnerGeneration,
        new: OwnerGeneration,
    ) -> bool {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let Some(previous) = readers.get_mut(&old) else {
            return false;
        };
        let durable = previous.durable;
        let provisional_fingerprint = previous.fingerprint.or(previous.provisional_fingerprint);
        previous.read_position = previous.read_position.min(previous.acknowledgement_target);
        previous.provisional_fingerprint = None;
        previous.completed_at = Some(Utc::now());
        let replaced = readers.insert(
            new,
            GenerationCheckpoint {
                fingerprint: None,
                provisional_fingerprint,
                acknowledged: 0,
                has_acknowledgement: false,
                finalized: 0,
                durable,
                gzip_skipped: false,
                superseded_by_copy: false,
                resumed_by: Vec::new(),
                read_position: 0,
                acknowledgement_target: 0,
                completed_at: None,
                modified: Utc::now(),
            },
        );
        self.index_reader(new, replaced.and_then(|reader| reader.fingerprint), None);
        true
    }

    /// Restart a reader whose rewritten content does not yet have a confirmed fingerprint.
    ///
    /// The previous generation must still be completed and unindexed: leaving it live under its
    /// old fingerprint would make the stale checkpoint look like it belongs to the new content.
    pub fn restart_reader_without_fingerprint(
        &self,
        old: OwnerGeneration,
        new: OwnerGeneration,
    ) -> bool {
        self.restart_reader_as(None, old, new)
    }

    fn restart_reader_as(
        &self,
        fingerprint: Option<FileFingerprint>,
        old: OwnerGeneration,
        new: OwnerGeneration,
    ) -> bool {
        let mut readers = self.readers.write().expect("reader checkpoints poisoned");
        let Some(previous) = readers.get_mut(&old) else {
            return false;
        };
        let loaded_checkpoint =
            fingerprint.is_some_and(|fingerprint| self.loaded.remove(&fingerprint).is_some());
        // Only a reset of the same content overrides stored progress; new content starts fresh.
        let durable = loaded_checkpoint
            || (previous.durable
                && fingerprint.is_none_or(|fingerprint| previous.fingerprint == Some(fingerprint)));
        self.index_reader(old, previous.fingerprint, None);
        previous.fingerprint = None;
        previous.provisional_fingerprint = None;
        previous.completed_at = Some(Utc::now());
        let replaced = readers.insert(
            new,
            GenerationCheckpoint {
                fingerprint,
                provisional_fingerprint: None,
                acknowledged: 0,
                has_acknowledgement: false,
                finalized: 0,
                durable,
                gzip_skipped: false,
                superseded_by_copy: false,
                resumed_by: Vec::new(),
                read_position: 0,
                acknowledgement_target: 0,
                completed_at: None,
                modified: Utc::now(),
            },
        );
        self.index_reader(
            new,
            replaced.and_then(|reader| reader.fingerprint),
            fingerprint,
        );
        true
    }

    pub fn remove_expired(&self) {
        self.remove_expired_before(Utc::now());
    }

    /// [`Self::remove_expired`] against a given instant, so a test need not wait out the window.
    #[doc(hidden)]
    pub fn remove_expired_before(&self, now: DateTime<Utc>) {
        self.readers
            .write()
            .expect("reader checkpoints poisoned")
            .retain(|generation, reader| {
                let keep = reader.finalized < reader.acknowledgement_target
                    || reader
                        .completed_at
                        .is_none_or(|completed| now - completed < EXPIRATION_GRACE_DURATION);
                if !keep {
                    self.index_reader(*generation, reader.fingerprint, None);
                }
                keep
            });
    }

    fn load(&self, checkpoint: &Checkpoint) {
        let _readers = self.readers.write().expect("reader checkpoints poisoned");
        self.loaded
            .insert(checkpoint.fingerprint, checkpoint.clone());
    }

    fn set_state(&self, state: State, ignore_before: Option<DateTime<Utc>>) {
        match state {
            State::V1 { checkpoints } => {
                for checkpoint in checkpoints {
                    if let Some(ignore_before) = ignore_before
                        && checkpoint.modified < ignore_before
                    {
                        continue;
                    }
                    self.load(&checkpoint);
                }
            }
        }
    }

    fn get_state(&self) -> State {
        let readers = self.readers.read().expect("reader checkpoints poisoned");
        let durable_fingerprints: HashSet<_> = readers
            .values()
            .filter(|reader| reader.durable)
            .filter_map(|reader| reader.fingerprint.or(reader.provisional_fingerprint))
            .chain(self.loaded.iter().map(|entry| entry.value().fingerprint))
            .collect();
        let mut merged = BTreeMap::<FileFingerprint, Checkpoint>::new();
        for reader in readers.values() {
            if let Some(fingerprint) = reader.fingerprint.or(reader.provisional_fingerprint) {
                if !durable_fingerprints.contains(&fingerprint) {
                    continue;
                }
                let acknowledged = if reader.fingerprint.is_some() {
                    reader.acknowledged
                } else {
                    0
                };
                let checkpoint = merged.entry(fingerprint).or_insert(Checkpoint {
                    fingerprint,
                    position: acknowledged,
                    modified: reader.modified,
                });
                checkpoint.position = checkpoint.position.min(acknowledged);
                checkpoint.modified = checkpoint.modified.max(reader.modified);
            }
        }
        for entry in &self.loaded {
            let loaded = entry.value();
            let checkpoint = merged
                .entry(loaded.fingerprint)
                .or_insert_with(|| loaded.clone());
            checkpoint.position = checkpoint.position.min(loaded.position);
        }
        State::V1 {
            checkpoints: merged.into_values().collect(),
        }
    }
}

impl Checkpointer {
    #[must_use]
    pub fn new(data_dir: &Path) -> Checkpointer {
        let tmp_file_path = data_dir.join(TMP_FILE_NAME);
        let stable_file_path = data_dir.join(CHECKPOINT_FILE_NAME);

        Checkpointer {
            tmp_file_path,
            stable_file_path,
            checkpoints: Arc::new(CheckpointsView::default()),
            last: Mutex::new(None),
        }
    }

    pub fn view(&self) -> Arc<CheckpointsView> {
        Arc::clone(&self.checkpoints)
    }

    #[cfg(test)]
    pub fn update_checkpoint(&mut self, fng: FileFingerprint, pos: FilePosition) {
        self.checkpoints.load(&Checkpoint {
            fingerprint: fng,
            position: pos,
            modified: Utc::now(),
        });
    }

    #[cfg(test)]
    pub fn get_checkpoint(&self, fng: FileFingerprint) -> Option<FilePosition> {
        self.checkpoints.get(fng)
    }

    /// Persist the current checkpoints state to disk, making our best effort to
    /// do so in an atomic way that allow for recovering the previous state in
    /// the event of a crash.
    ///
    /// # Errors
    ///
    /// Returns an error if serializing, writing, syncing, or renaming the
    /// checkpoint file fails, or if the blocking write task fails to complete.
    pub async fn write_checkpoints(&self) -> Result<usize, io::Error> {
        // First drop any checkpoints for files that were removed more than 60
        // seconds ago. This keeps our working set as small as possible and
        // makes sure we don't spend time and IO writing checkpoints that don't
        // matter anymore.
        self.checkpoints.remove_expired();

        let current = self.checkpoints.get_state();
        let State::V1 { checkpoints } = &current;
        let checkpoint_count = checkpoints.len();

        // Fetch last written state.
        let mut last = self.last.lock().await;
        if last.as_ref() != Some(&current) {
            // Write the new checkpoints to a tmp file and flush it fully to
            // disk. If vector dies anywhere during this section, the existing
            // stable file will still be in its current valid state and we'll be
            // able to recover.
            let tmp_file_path = self.tmp_file_path.clone();

            // spawn_blocking shouldn't be needed: https://github.com/vectordotdev/vector/issues/23743
            let current = tokio::task::spawn_blocking(move || -> Result<State, io::Error> {
                let mut f = std::io::BufWriter::new(std::fs::File::create(tmp_file_path)?);
                serde_json::to_writer(&mut f, &current)?;
                f.into_inner()?.sync_all()?;
                Ok(current)
            })
            .await
            .map_err(io::Error::other)??;

            // Once the temp file is fully flushed, rename the tmp file to replace
            // the previous stable file. This is an atomic operation on POSIX
            // systems (and the stdlib claims to provide equivalent behavior on
            // Windows), which should prevent scenarios where we don't have at least
            // one full valid file to recover from.
            fs::rename(&self.tmp_file_path, &self.stable_file_path).await?;

            *last = Some(current);
        }

        Ok(checkpoint_count)
    }

    /// Read persisted checkpoints from disk, preferring the new JSON file
    /// format but falling back to the legacy system when those files are found
    /// instead.
    pub async fn read_checkpoints(&mut self, ignore_before: Option<DateTime<Utc>>) {
        // First try reading from the tmp file location. If this works, it means
        // that the previous process was interrupted in the process of
        // checkpointing and the tmp file should contain more recent data that
        // should be preferred.
        match self.read_checkpoints_file(&self.tmp_file_path).await {
            Ok(state) => {
                warn!(message = "Recovered checkpoint data from interrupted process.");
                self.checkpoints.set_state(state, ignore_before);

                // Try to move this tmp file to the stable location so we don't
                // immediately overwrite it when we next persist checkpoints.
                if let Err(error) = fs::rename(&self.tmp_file_path, &self.stable_file_path).await {
                    warn!(message = "Error persisting recovered checkpoint file.", %error);
                }
                return;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // This is expected, so no warning needed
            }
            Err(error) => {
                error!(message = "Unable to recover checkpoint data from interrupted process.", %error);
            }
        }

        // Next, attempt to read checkpoints from the stable file location. This
        // is the expected location, so warn more aggressively if something goes
        // wrong.
        match self.read_checkpoints_file(&self.stable_file_path).await {
            Ok(state) => {
                info!(message = "Loaded checkpoint data.");
                self.checkpoints.set_state(state, ignore_before);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // This is expected, so no warning needed
            }
            Err(error) => {
                warn!(message = "Unable to load checkpoint data.", %error);
            }
        }
    }

    async fn read_checkpoints_file(&self, path: &Path) -> Result<State, io::Error> {
        // Possible optimization: mmap the file into a slice and pass it into serde_json instead of
        // calling read_to_end. Need to investigate if this would work with tokio::fs::File

        let mut reader = BufReader::new(File::open(path).await?);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).await?;

        serde_json::from_slice(&output[..])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

#[cfg(test)]
mod test {
    use chrono::{Duration, Utc};
    use similar_asserts::assert_eq;
    use tempfile::tempdir;
    use tokio::fs;

    use super::{
        CHECKPOINT_FILE_NAME, Checkpoint, Checkpointer, CheckpointsView, FileFingerprint,
        FilePosition, OwnerGeneration, ReaderCheckpoint, StartPosition, State, TMP_FILE_NAME,
        next_owner_generation,
    };

    #[test]
    fn an_unread_displaced_generation_does_not_pin_checkpoints_forever() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let displaced = next_owner_generation();
        let selected = next_owner_generation();
        view.register_reader(Some(key), displaced, 0);
        view.finish_reader(displaced, 0);
        view.register_reader(Some(key), selected, 0);
        view.record_read(selected, 100, Some(100));
        view.acknowledge_reader(selected, 100);
        view.remove_expired_before(Utc::now() + Duration::seconds(61));
        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 100);
        view.acknowledge_reader(displaced, 200);
        assert_eq!(view.get_acknowledged(key), Some(100));
    }

    #[test]
    fn fingerprint_transitions_consume_loaded_positions() {
        for transition in 0..3 {
            let view = CheckpointsView::default();
            let old = FileFingerprint::FirstLinesChecksum(1);
            let new = FileFingerprint::FirstLinesChecksum(2);
            let first = next_owner_generation();
            let second = next_owner_generation();
            view.load(&Checkpoint {
                fingerprint: new,
                position: 5,
                modified: Utc::now(),
            });
            view.register_reader(Some(old), first, 0);
            let generation = match transition {
                0 => {
                    assert!(view.bind_reader(first, new));
                    first
                }
                1 => {
                    assert!(view.restart_reader(new, first, second));
                    second
                }
                _ => {
                    view.replace_reader(
                        ReaderCheckpoint {
                            fingerprint: old,
                            generation: first,
                            position: 0,
                        },
                        Some(new),
                        second,
                        0,
                    );
                    second
                }
            };
            view.acknowledge_reader(generation, 20);
            assert_eq!(view.get_acknowledged(new), Some(20));
            let State::V1 { checkpoints } = view.get_state();
            assert_eq!(
                checkpoints
                    .iter()
                    .find(|entry| entry.fingerprint == new)
                    .unwrap()
                    .position,
                20
            );
        }
    }

    #[test]
    fn stale_acknowledgements_and_death_do_not_affect_a_rewrite() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let first = next_owner_generation();
        let second = next_owner_generation();
        view.register_reader(Some(key), first, 100);
        assert!(view.restart_reader(key, first, second));
        view.acknowledge_reader(first, 200);
        view.finish_reader(first, 200);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert_eq!(view.get_acknowledged(key), Some(0));
        view.acknowledge_reader(first, 300);
        view.acknowledge_reader(second, 10);
        assert_eq!(view.get_acknowledged(key), Some(10));
    }

    #[test]
    fn rewriting_a_rekeyed_reader_retains_the_original_archive_checkpoint() {
        let view = CheckpointsView::default();
        let old_key = FileFingerprint::FirstLinesChecksum(1);
        let new_key = FileFingerprint::FirstLinesChecksum(2);
        let old = next_owner_generation();
        let new = next_owner_generation();
        view.register_reader(Some(old_key), old, 100);
        view.record_read(old, 150, Some(150));

        assert!(view.restart_reader_preserving_previous_checkpoint(new_key, old, new));

        assert_eq!(view.get(old_key), Some(150));
        assert_eq!(view.get(new_key), Some(0));
    }

    #[test]
    fn preserving_restart_persists_zero_without_lowering_the_archive_checkpoint() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let old = next_owner_generation();
        let new = next_owner_generation();
        view.register_reader_from_checkpoint(Some(key), old, 100);

        assert!(view.restart_reader_preserving_previous_checkpoint_without_fingerprint(old, new));

        assert_eq!(view.get(key), Some(100));
        let State::V1 { checkpoints } = view.get_state();
        let checkpoint = checkpoints
            .iter()
            .find(|checkpoint| checkpoint.fingerprint == key)
            .expect("the provisional generation must reserve the old fingerprint");
        assert_eq!(checkpoint.position, 0);
    }

    #[test]
    fn inherited_reset_durability_stays_with_its_fingerprint() {
        let old_key = FileFingerprint::FirstLinesChecksum(1);
        let new_key = FileFingerprint::FirstLinesChecksum(2);
        let persisted_position = |view: &CheckpointsView, key| {
            let State::V1 { checkpoints } = view.get_state();
            checkpoints
                .iter()
                .find(|checkpoint| checkpoint.fingerprint == key)
                .map(|checkpoint| checkpoint.position)
        };

        let view = CheckpointsView::default();
        let old = next_owner_generation();
        let provisional = next_owner_generation();
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(
            view.restart_reader_preserving_previous_checkpoint_without_fingerprint(
                old,
                provisional
            )
        );
        assert!(view.bind_reader(provisional, new_key));
        assert_eq!(persisted_position(&view, new_key), None);

        let view = CheckpointsView::default();
        let old = next_owner_generation();
        let provisional = next_owner_generation();
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(
            view.restart_reader_preserving_previous_checkpoint_without_fingerprint(
                old,
                provisional
            )
        );
        view.acknowledge_reader(provisional, 10);
        assert!(view.bind_reader(provisional, new_key));
        assert_eq!(persisted_position(&view, new_key), Some(10));

        let view = CheckpointsView::default();
        let old = next_owner_generation();
        let provisional = next_owner_generation();
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(
            view.restart_reader_preserving_previous_checkpoint_without_fingerprint(
                old,
                provisional
            )
        );
        assert!(view.bind_reader(provisional, old_key));
        assert_eq!(persisted_position(&view, old_key), Some(0));

        let view = CheckpointsView::default();
        let old = next_owner_generation();
        let provisional = next_owner_generation();
        view.register_reader(Some(old_key), old, 0);
        assert!(
            view.restart_reader_preserving_previous_checkpoint_without_fingerprint(
                old,
                provisional
            )
        );
        view.load(&Checkpoint {
            fingerprint: new_key,
            position: 30,
            modified: Utc::now(),
        });
        assert!(view.bind_reader(provisional, new_key));
        assert_eq!(persisted_position(&view, new_key), Some(0));
    }

    #[test]
    fn restart_persists_a_reset_only_for_the_same_content() {
        let persisted = |view: &CheckpointsView, key| {
            let State::V1 { checkpoints } = view.get_state();
            checkpoints
                .iter()
                .find(|checkpoint| checkpoint.fingerprint == key)
                .map(|checkpoint| checkpoint.position)
        };
        let old_key = FileFingerprint::FirstLinesChecksum(1);
        let new_key = FileFingerprint::FirstLinesChecksum(2);

        let view = CheckpointsView::default();
        let (old, new) = (next_owner_generation(), next_owner_generation());
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(view.restart_reader(old_key, old, new));
        assert_eq!(persisted(&view, old_key), Some(0));

        let view = CheckpointsView::default();
        let (old, new) = (next_owner_generation(), next_owner_generation());
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(view.restart_reader(new_key, old, new));
        assert_eq!(persisted(&view, new_key), None);

        let view = CheckpointsView::default();
        let (old, new) = (next_owner_generation(), next_owner_generation());
        view.register_reader_from_checkpoint(Some(old_key), old, 100);
        assert!(view.restart_reader_preserving_previous_checkpoint(new_key, old, new));
        assert_eq!(persisted(&view, old_key), Some(100));
        assert_eq!(persisted(&view, new_key), None);
    }

    #[test]
    fn restarting_without_a_fingerprint_completes_the_previous_generation() {
        let view = CheckpointsView::default();
        let stale = FileFingerprint::FirstLinesChecksum(1);
        let old = next_owner_generation();
        let new = next_owner_generation();
        view.register_reader(Some(stale), old, 100);

        assert!(view.restart_reader_without_fingerprint(old, new));

        let readers = view.readers.read().unwrap();
        let previous = readers.get(&old).unwrap();
        assert!(previous.completed_at.is_some());
        assert_eq!(previous.fingerprint, None);
        assert_eq!(previous.provisional_fingerprint, None);
        drop(readers);
        assert_eq!(view.get(stale), None, "the stale fingerprint is unindexed");
        assert!(view.reader_needs_fingerprint(new));

        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert!(
            !view.readers.read().unwrap().contains_key(&old),
            "the completed generation must be eligible for normal checkpoint expiry"
        );
        assert!(view.reader_needs_fingerprint(new));
    }

    #[test]
    fn retained_generations_keep_independent_acknowledgements() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let replacement_key = FileFingerprint::FirstLinesChecksum(2);
        let first = next_owner_generation();
        let second = next_owner_generation();
        let third = next_owner_generation();
        view.register_reader(Some(key), first, 100);
        view.record_read(first, 200, Some(200));
        view.register_reader(None, second, 0);
        view.record_read(second, 40, Some(40));
        view.register_reader(Some(replacement_key), third, 0);
        view.finish_reader(first, 200);
        view.finish_reader(second, 40);

        // The middle inode rotated before its fingerprint was available. Its acknowledgements
        // still name the provisional key, but must never advance either neighbouring reader.
        view.acknowledge_reader(second, 40);
        view.acknowledge_reader(third, 20);
        view.acknowledge_reader(first, 150);
        assert_eq!(view.get_acknowledged(key), Some(150));
        assert_eq!(view.get_acknowledged(replacement_key), Some(20));
        assert!(view.bind_reader(second, replacement_key));
        assert_eq!(view.get_acknowledged(replacement_key), Some(20));

        let after_expiry = Utc::now() + Duration::hours(1);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get_acknowledged(key), Some(150));
        view.acknowledge_reader(first, 200);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get_acknowledged(key), None);
        assert_eq!(view.get_acknowledged(replacement_key), Some(20));
    }

    #[test]
    fn three_pending_generations_keep_independent_durable_positions() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let generations = [
            next_owner_generation(),
            next_owner_generation(),
            next_owner_generation(),
        ];
        view.register_reader_from_checkpoint(Some(key), generations[0], 0);
        for (index, generation) in generations.into_iter().enumerate() {
            if index > 0 {
                view.replace_reader(
                    ReaderCheckpoint {
                        fingerprint: key,
                        generation: generations[index - 1],
                        position: 100,
                    },
                    Some(key),
                    generation,
                    100,
                );
            }
            view.record_read(generation, 100, Some(100));
            view.finish_reader(generation, 100);
        }
        let persisted_position = || {
            let State::V1 { checkpoints } = view.get_state();
            assert_eq!(checkpoints.len(), 1);
            checkpoints.first().unwrap().position
        };
        view.acknowledge_reader(generations[2], 100);
        assert_eq!(persisted_position(), 0);
        view.acknowledge_reader(generations[0], 100);
        assert_eq!(persisted_position(), 0);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert_eq!(persisted_position(), 0);
        view.acknowledge_reader(generations[1], 40);
        assert_eq!(persisted_position(), 40);
        view.acknowledge_reader(generations[1], 100);
        assert_eq!(persisted_position(), 100);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        view.acknowledge_reader(generations[0], 200);
        assert_eq!(view.get(key), None);
    }

    #[test]
    fn reader_index_tracks_rebinding_restart_and_expiry() {
        let view = CheckpointsView::default();
        let first_key = FileFingerprint::FirstLinesChecksum(1);
        let second_key = FileFingerprint::FirstLinesChecksum(2);
        let first = next_owner_generation();
        let second = next_owner_generation();
        let restarted = next_owner_generation();
        let assert_index = || {
            let readers = view.readers.read().unwrap();
            let index = view.reader_fingerprints.read().unwrap();
            let mut expected = std::collections::HashMap::<_, std::collections::HashSet<_>>::new();
            for (generation, reader) in readers.iter() {
                if let Some(fingerprint) = reader.fingerprint {
                    expected.entry(fingerprint).or_default().insert(*generation);
                }
            }
            assert_eq!(*index, expected);
        };
        view.register_reader(Some(first_key), first, 10);
        view.register_reader(None, second, 0);
        assert_index();
        assert!(view.bind_reader(second, first_key));
        assert_eq!(view.get(first_key), Some(0));
        assert_index();
        assert!(view.bind_reader(second, second_key));
        assert_eq!(view.get(first_key), Some(10));
        assert_index();
        assert!(view.restart_reader(second_key, second, restarted));
        assert_index();
        view.finish_reader(first, 10);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert_eq!(view.get(first_key), None);
        assert_eq!(view.get(second_key), Some(0));
        assert_index();
    }

    #[test]
    fn binding_an_identical_fingerprint_preserves_modified_timestamp() {
        let view = CheckpointsView::default();
        let fingerprint = FileFingerprint::FirstLinesChecksum(1);
        let generation = next_owner_generation();
        view.register_reader_from_checkpoint(Some(fingerprint), generation, 0);
        let modified = Utc::now() - Duration::days(1);
        view.readers
            .write()
            .unwrap()
            .get_mut(&generation)
            .unwrap()
            .modified = modified;

        assert!(view.bind_reader(generation, fingerprint));

        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.first().unwrap().modified, modified);
    }

    #[test]
    fn fresh_reader_is_persisted_after_its_first_acknowledgement() {
        let view = CheckpointsView::default();
        let fingerprint = FileFingerprint::FirstLinesChecksum(1);
        let generation = next_owner_generation();
        view.register_reader(Some(fingerprint), generation, 0);
        assert_eq!(
            view.get_start(fingerprint, true),
            Some(StartPosition {
                position: 0,
                acknowledged: 0,
                durable: false,
                resume_gzip: true,
                resumed_from: Some(generation),
            })
        );

        let State::V1 { checkpoints } = view.get_state();
        assert!(checkpoints.is_empty());

        view.acknowledge_reader(generation, 10);
        assert_eq!(
            view.get_start(fingerprint, true),
            Some(StartPosition {
                position: 10,
                acknowledged: 10,
                durable: true,
                resume_gzip: true,
                resumed_from: Some(generation),
            })
        );

        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 10);
    }

    #[test]
    fn resumed_reader_at_zero_is_persisted() {
        let view = CheckpointsView::default();
        let fingerprint = FileFingerprint::FirstLinesChecksum(1);
        view.load(&Checkpoint {
            fingerprint,
            position: 0,
            modified: Utc::now(),
        });
        assert_eq!(
            view.get_start(fingerprint, true),
            Some(StartPosition {
                position: 0,
                acknowledged: 0,
                durable: true,
                resume_gzip: false,
                resumed_from: None,
            })
        );
        view.register_reader_from_checkpoint(Some(fingerprint), next_owner_generation(), 0);

        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 0);
    }

    #[test]
    fn colliding_reader_snapshots_use_the_safe_position() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let first = next_owner_generation();
        let second = next_owner_generation();
        view.register_reader_from_checkpoint(Some(key), first, 100);
        view.register_reader_from_checkpoint(Some(key), second, 0);
        view.acknowledge_reader(first, 200);
        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 0);
        view.acknowledge_reader(second, 30);
        assert_eq!(view.get_acknowledged(key), Some(30));
    }

    #[test]
    fn late_acknowledgement_keeps_same_fingerprint_reset_reservation() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let old = next_owner_generation();
        let reset = next_owner_generation();
        view.register_reader(Some(key), old, 0);
        view.record_read(old, 100, Some(100));
        assert!(view.restart_reader_preserving_previous_checkpoint(key, old, reset));

        view.acknowledge_reader(old, 100);

        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 0);
    }

    #[test]
    fn a_registered_reader_consumes_its_loaded_checkpoint() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        view.load(&Checkpoint {
            fingerprint: key,
            position: 40,
            modified: Utc::now(),
        });
        let generation = next_owner_generation();
        let resumed = view.get(key).unwrap();
        view.register_reader_from_checkpoint(Some(key), generation, resumed);
        view.record_read(generation, 80, Some(80));
        view.acknowledge_reader(generation, 80);
        assert_eq!(view.get_acknowledged(key), Some(80));
        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 80);
        view.finish_reader(generation, 80);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert_eq!(
            view.get(key),
            None,
            "the bootstrap entry must not outlive its reader"
        );
    }

    #[test]
    fn discarded_bytes_do_not_require_an_acknowledgement() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let generation = next_owner_generation();
        view.register_reader(Some(key), generation, 0);
        view.record_read(generation, 10, Some(10));
        // A later batch contains only oversized records discarded by the reader.
        view.record_read(generation, 200, None);
        view.finish_reader(generation, 200);
        let after_expiry = Utc::now() + Duration::hours(1);
        view.remove_expired_before(after_expiry);
        assert_eq!(
            view.get(key),
            Some(200),
            "the emitted record is still pending"
        );
        view.acknowledge_reader(generation, 10);
        view.remove_expired_before(after_expiry);
        assert_eq!(
            view.get(key),
            None,
            "discarded bytes must not pin the reader forever"
        );
    }

    #[test]
    fn final_fragments_keep_a_reader_until_acknowledged() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let generation = next_owner_generation();
        view.register_reader(Some(key), generation, 0);
        view.record_read(generation, 10, None);
        view.record_emitted([(generation, 10)]);
        view.finish_reader(generation, 10);
        let after_expiry = Utc::now() + Duration::hours(1);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get_acknowledged(key), Some(0));
        view.acknowledge_reader(generation, 10);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get(key), None);
    }

    #[test]
    fn rejected_tail_expires_without_advancing_the_checkpoint() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let generation = next_owner_generation();
        view.register_reader(Some(key), generation, 0);
        view.record_read(generation, 10, Some(10));
        view.acknowledge_reader(generation, 10);
        view.record_read(generation, 20, Some(20));
        view.finish_reader(generation, 20);
        view.finalize_reader(generation, 20);

        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.first().unwrap().position, 10);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert!(!view.readers.read().unwrap().contains_key(&generation));
    }

    #[test]
    fn replacing_a_reader_does_not_wait_for_its_discarded_tail() {
        let view = CheckpointsView::default();
        let old = FileFingerprint::FirstLinesChecksum(1);
        let new = FileFingerprint::FirstLinesChecksum(2);
        let generation = next_owner_generation();
        view.register_reader(Some(old), generation, 0);
        view.replace_reader(
            ReaderCheckpoint {
                fingerprint: old,
                generation,
                position: 200,
            },
            Some(new),
            next_owner_generation(),
            10,
        );
        view.finish_reader(generation, 200);
        let after_expiry = Utc::now() + Duration::hours(1);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get_acknowledged(old), Some(0));
        view.acknowledge_reader(generation, 10);
        view.remove_expired_before(after_expiry);
        assert_eq!(view.get(old), None);
        assert_eq!(view.get_acknowledged(new), Some(0));
    }

    #[test]
    fn discarding_a_reader_keeps_it_only_for_pending_acknowledgements() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let idle = next_owner_generation();
        let pending = next_owner_generation();
        view.register_reader(Some(key), idle, 0);
        view.register_reader(Some(key), pending, 0);
        view.record_read(pending, 20, Some(20));

        view.discard_reader(idle, 0);
        view.discard_reader(pending, 20);

        assert_eq!(view.get_reader_position(idle), None);
        assert_eq!(view.get_reader_position(pending), Some(20));
    }

    #[test]
    fn a_start_lookup_can_exclude_loaded_checkpoints() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        view.load(&Checkpoint {
            fingerprint: key,
            position: 30,
            modified: Utc::now(),
        });
        assert_eq!(view.get_start(key, false), None);

        let generation = next_owner_generation();
        view.register_reader(Some(key), generation, 0);
        view.record_read(generation, 10, Some(10));
        assert_eq!(
            view.get_start(key, false).map(|start| start.position),
            Some(10)
        );
    }

    fn persisted(view: &CheckpointsView) -> Option<FilePosition> {
        let State::V1 { checkpoints } = view.get_state();
        checkpoints.first().map(|checkpoint| checkpoint.position)
    }

    /// A reader of `key` that emitted through `position` and was then closed.
    fn closed_reader(
        view: &CheckpointsView,
        key: FileFingerprint,
        acknowledged: FilePosition,
        position: FilePosition,
    ) -> OwnerGeneration {
        let generation = next_owner_generation();
        view.register_reader(Some(key), generation, 0);
        view.record_read(generation, position, Some(position));
        if acknowledged > 0 {
            view.acknowledge_reader(generation, acknowledged);
        }
        view.finish_reader(generation, position);
        generation
    }

    #[test]
    fn record_statuses_reach_every_reader_resumed_from_theirs() {
        for (delivered, expected) in [(true, Some(20)), (false, Some(10))] {
            let view = CheckpointsView::default();
            let key = FileFingerprint::FirstLinesChecksum(1);
            let after_expiry = Utc::now() + Duration::hours(1);
            let first = closed_reader(&view, key, 10, 20);
            let second = next_owner_generation();
            let third = next_owner_generation();
            view.register_reader(Some(key), second, 20);
            view.resume_reader(first, second);
            assert_eq!(view.get_reader_position(second), Some(20));
            view.finish_reader(second, 20);
            view.register_reader(Some(key), third, 20);
            view.resume_reader(second, third);

            view.remove_expired_before(after_expiry);
            assert!(
                view.readers.read().unwrap().contains_key(&second),
                "a reader must outlive the acknowledgements it passes on"
            );

            if delivered {
                view.acknowledge_reader(first, 20);
            } else {
                view.finalize_reader(first, 20);
            }
            view.remove_expired_before(after_expiry);
            let remaining: Vec<_> = view.readers.read().unwrap().keys().copied().collect();
            assert_eq!(remaining, [third], "delivered={delivered}");
            assert_eq!(persisted(&view), expected, "delivered={delivered}");
        }
    }

    #[test]
    fn a_long_chain_of_resumed_readers_does_not_exhaust_the_stack() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let first = closed_reader(&view, key, 10, 20);
        let mut last = first;
        for _ in 0..100_000 {
            let next = next_owner_generation();
            view.register_reader(Some(key), next, 20);
            view.resume_reader(last, next);
            last = next;
        }

        view.acknowledge_reader(first, 20);
        assert_eq!(persisted(&view), Some(20));
    }

    #[test]
    fn inherited_acknowledgements_stop_where_the_reader_resumed() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let draining = next_owner_generation();
        let resumed = next_owner_generation();
        view.register_reader(Some(key), draining, 0);
        view.record_read(draining, 20, Some(20));
        view.register_reader(Some(key), resumed, 20);
        view.resume_reader(draining, resumed);
        view.record_read(resumed, 40, Some(40));

        view.record_read(draining, 40, Some(40));
        view.acknowledge_reader(draining, 40);
        view.finish_reader(draining, 40);
        view.remove_expired_before(Utc::now() + Duration::hours(1));

        assert_eq!(persisted(&view), Some(20));
    }

    #[test]
    fn a_status_arriving_before_the_reader_resumes_is_inherited() {
        for delivered in [true, false] {
            let view = CheckpointsView::default();
            let key = FileFingerprint::FirstLinesChecksum(1);
            let after_expiry = Utc::now() + Duration::hours(1);
            let first = closed_reader(&view, key, 10, 20);
            if delivered {
                view.acknowledge_reader(first, 20);
            } else {
                view.finalize_reader(first, 20);
            }
            let second = next_owner_generation();
            view.register_reader(Some(key), second, 20);
            view.resume_reader(first, second);
            view.remove_expired_before(after_expiry);
            assert_eq!(persisted(&view), Some(if delivered { 20 } else { 10 }));

            view.finish_reader(second, 20);
            view.remove_expired_before(after_expiry);
            assert!(view.readers.read().unwrap().is_empty());
        }
    }

    /// The previous reader was opened past a backlog it never read, which its copy does read.
    #[test]
    fn a_skipped_backlog_is_not_inherited_as_progress() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let after_expiry = Utc::now() + Duration::hours(1);
        let skipped = next_owner_generation();
        view.register_reader(Some(key), skipped, 100);
        view.finish_reader(skipped, 100);
        let copy = next_owner_generation();
        view.register_reader(Some(key), copy, 0);
        view.resume_reader(skipped, copy);
        view.record_read(copy, 20, Some(20));
        view.finish_reader(copy, 20);

        view.remove_expired_before(after_expiry);
        view.acknowledge_reader(copy, 10);
        assert_eq!(persisted(&view), Some(10));
        view.acknowledge_reader(copy, 20);
        view.remove_expired_before(after_expiry);
        assert!(view.readers.read().unwrap().is_empty());
    }

    #[test]
    fn discarded_tail_does_not_keep_a_resumed_reader_from_expiring() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let first = closed_reader(&view, key, 0, 10);
        view.record_read(first, 20, None);
        let second = next_owner_generation();
        view.register_reader(Some(key), second, 20);
        view.resume_reader(first, second);
        view.finish_reader(second, 20);
        view.acknowledge_reader(first, 10);

        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert!(view.readers.read().unwrap().is_empty());
    }

    #[test]
    fn of_equal_positions_the_least_acknowledged_reader_is_resumed() {
        let view = CheckpointsView::default();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let readers: Vec<_> = (1..=16)
            .rev()
            .map(|acknowledged| closed_reader(&view, key, acknowledged, 20))
            .collect();

        assert_eq!(
            view.get_start(key, true),
            Some(StartPosition {
                position: 20,
                acknowledged: 1,
                durable: true,
                resume_gzip: true,
                resumed_from: readers.last().copied(),
            })
        );
    }

    #[test]
    fn copy_handoff_uses_successor_progress_for_runtime_lookups() {
        let view = CheckpointsView::default();
        let fingerprint = FileFingerprint::FirstLinesChecksum(1);
        let original = next_owner_generation();
        let copy = next_owner_generation();
        view.register_reader_from_checkpoint(Some(fingerprint), original, 0);
        view.record_read(original, 14, Some(10));

        view.replace_reader_at_position(
            ReaderCheckpoint {
                fingerprint,
                generation: original,
                position: 14,
            },
            Some(fingerprint),
            copy,
            10,
            10,
        );
        view.finish_reader(original, 14);
        view.supersede_reader(original);
        view.record_read(copy, 15, Some(15));
        view.acknowledge_reader(copy, 15);

        assert_eq!(view.get_reader_position(original), Some(14));
        assert_eq!(view.get_reader_position(copy), Some(15));
        assert_eq!(view.get(fingerprint), Some(15));
        assert_eq!(
            view.get_start(fingerprint, true),
            Some(StartPosition {
                position: 15,
                acknowledged: 15,
                durable: true,
                resume_gzip: true,
                resumed_from: Some(copy),
            })
        );
        assert_eq!(view.get_acknowledged(fingerprint), Some(0));
        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 0);
    }

    #[test]
    fn superseded_reader_falls_back_to_emitted_boundary_after_copy_expires() {
        let view = CheckpointsView::default();
        let fingerprint = FileFingerprint::FirstLinesChecksum(1);
        let original = next_owner_generation();
        let copy = next_owner_generation();
        view.register_reader_from_checkpoint(Some(fingerprint), original, 0);
        view.record_read(original, 14, Some(10));
        view.replace_reader_at_position(
            ReaderCheckpoint {
                fingerprint,
                generation: original,
                position: 14,
            },
            Some(fingerprint),
            copy,
            10,
            10,
        );
        view.finish_reader(original, 14);
        view.supersede_reader(original);
        view.record_read(copy, 15, Some(15));
        view.acknowledge_reader(copy, 15);

        assert_eq!(view.get(fingerprint), Some(15));
        assert_eq!(
            view.get_start(fingerprint, true)
                .map(|start| start.position),
            Some(15)
        );

        view.finish_reader(copy, 15);
        view.remove_expired_before(Utc::now() + Duration::hours(1));
        assert_eq!(view.get_reader_position(copy), None);
        assert_eq!(view.get_reader_position(original), Some(14));
        assert_eq!(view.get(fingerprint), Some(10));
        assert_eq!(
            view.get_start(fingerprint, true)
                .map(|start| start.position),
            Some(10),
            "resume at the last emitted boundary, not the mid-record read position"
        );
    }

    #[test]
    fn incomplete_replacement_reserves_its_provisional_checkpoint() {
        let view = CheckpointsView::default();
        let old = FileFingerprint::FirstLinesChecksum(1);
        let new = FileFingerprint::FirstLinesChecksum(2);
        let first = next_owner_generation();
        let second = next_owner_generation();
        view.register_reader(Some(old), first, 100);
        view.replace_reader(
            ReaderCheckpoint {
                fingerprint: old,
                generation: first,
                position: 200,
            },
            None,
            second,
            200,
        );
        view.acknowledge_reader(first, 150);
        view.acknowledge_reader(second, 10);
        let State::V1 { checkpoints } = view.get_state();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints.first().unwrap().position, 0);
        assert!(view.bind_reader(second, new));
        let State::V1 { checkpoints } = view.get_state();
        let positions: std::collections::BTreeMap<_, _> = checkpoints
            .into_iter()
            .map(|checkpoint| (checkpoint.fingerprint, checkpoint.position))
            .collect();
        assert_eq!(positions.get(&old), Some(&150));
        assert_eq!(positions.get(&new), Some(&10));
    }

    #[test]
    fn a_loaded_checkpoint_accepts_no_update_until_a_watcher_registers() {
        let data_dir = tempdir().unwrap();
        let chkptr = Checkpointer::new(data_dir.path());
        let view = chkptr.view();
        let fng = FileFingerprint::FirstLinesChecksum(7);

        view.load(&Checkpoint {
            fingerprint: fng,
            position: 500,
            modified: Utc::now(),
        });
        assert_eq!(view.get(fng), Some(500), "the loaded position is readable");

        view.acknowledge_reader(next_owner_generation(), 900);
        assert_eq!(
            view.get(fng),
            Some(500),
            "an unowned checkpoint must not be moved"
        );

        let generation = next_owner_generation();
        view.register_reader(Some(fng), generation, 500);
        view.acknowledge_reader(generation, 900);
        assert_eq!(
            view.get(fng),
            Some(900),
            "the registered owner moves it normally"
        );
    }

    #[test]
    fn test_checkpointer_basics() {
        let fingerprints = vec![
            FileFingerprint::DevInode(1, 2),
            FileFingerprint::FirstLinesChecksum(78910),
        ];
        for fingerprint in fingerprints {
            let position: FilePosition = 1234;
            let data_dir = tempdir().unwrap();
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.update_checkpoint(fingerprint, position);
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
        }
    }

    #[tokio::test]
    async fn test_checkpointer_ignore_before() {
        let now = Utc::now();
        let newer = (FileFingerprint::DevInode(1, 2), now - Duration::seconds(5));
        let oldish = (
            FileFingerprint::FirstLinesChecksum(78910),
            now - Duration::seconds(15),
        );
        let older = (FileFingerprint::DevInode(3, 4), now - Duration::seconds(20));
        let ignore_before = Some(now - Duration::seconds(12));

        let position: FilePosition = 1234;
        let data_dir = tempdir().unwrap();

        // load and persist the checkpoints
        {
            let chkptr = Checkpointer::new(data_dir.path());

            for (fingerprint, modified) in &[&newer, &oldish, &older] {
                chkptr.checkpoints.load(&Checkpoint {
                    fingerprint: *fingerprint,
                    position,
                    modified: *modified,
                });
                assert_eq!(chkptr.get_checkpoint(*fingerprint), Some(position));
                chkptr.write_checkpoints().await.unwrap();
            }
        }

        // read them back and assert old are removed
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.read_checkpoints(ignore_before).await;

            assert_eq!(chkptr.get_checkpoint(newer.0), Some(position));
            assert_eq!(chkptr.get_checkpoint(oldish.0), None);
            assert_eq!(chkptr.get_checkpoint(older.0), None);
        }
    }

    #[tokio::test]
    async fn test_checkpointer_restart() {
        let fingerprints = vec![
            FileFingerprint::DevInode(1, 2),
            FileFingerprint::FirstLinesChecksum(78910),
        ];
        for fingerprint in fingerprints {
            let position: FilePosition = 1234;
            let data_dir = tempdir().unwrap();
            {
                let mut chkptr = Checkpointer::new(data_dir.path());
                chkptr.update_checkpoint(fingerprint, position);
                assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
                chkptr.write_checkpoints().await.unwrap();
            }
            {
                let mut chkptr = Checkpointer::new(data_dir.path());
                assert_eq!(chkptr.get_checkpoint(fingerprint), None);
                chkptr.read_checkpoints(None).await;
                assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
            }
        }
    }

    #[tokio::test]
    async fn test_checkpointer_file_upgrades() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: FilePosition = 1234;

        let data_dir = tempdir().unwrap();

        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.update_checkpoint(fingerprint, position);
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));

            // Ensure that the new files were not written but the old style of files were
            assert!(!data_dir.path().join(TMP_FILE_NAME).exists());
            assert!(!data_dir.path().join(CHECKPOINT_FILE_NAME).exists());
            assert!(!data_dir.path().join("checkpoints").is_dir());

            chkptr.write_checkpoints().await.unwrap();

            assert!(!data_dir.path().join(TMP_FILE_NAME).exists());
            assert!(data_dir.path().join(CHECKPOINT_FILE_NAME).exists());
            assert!(!data_dir.path().join("checkpoints").is_dir());
        }

        // Read from those old files, ensure the checkpoints were loaded properly, and then write
        // them normally (i.e. in the new format)
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.read_checkpoints(None).await;
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
            chkptr.write_checkpoints().await.unwrap();
        }

        // Ensure that the stable file is present, the tmp file is not, and the legacy files have
        // been cleaned up
        assert!(!data_dir.path().join(TMP_FILE_NAME).exists());
        assert!(data_dir.path().join(CHECKPOINT_FILE_NAME).exists());
        assert!(!data_dir.path().join("checkpoints").is_dir());

        // Ensure one last time that we can reread from the new files and get the same result
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.read_checkpoints(None).await;
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
        }
    }

    #[tokio::test]
    async fn test_checkpointer_expiration() {
        let cases = vec![
            // (checkpoint, position, seconds since removed)
            (FileFingerprint::FirstLinesChecksum(123), 0, 30),
            (FileFingerprint::FirstLinesChecksum(456), 1, 60),
            (FileFingerprint::FirstLinesChecksum(789), 2, 90),
            (FileFingerprint::FirstLinesChecksum(101_112), 3, 120),
        ];

        let data_dir = tempdir().unwrap();
        let mut chkptr = Checkpointer::new(data_dir.path());

        for (fingerprint, position, removed) in cases.clone() {
            let generation = next_owner_generation();
            chkptr
                .checkpoints
                .register_reader(Some(fingerprint), generation, position);
            chkptr.checkpoints.finish_reader(generation, position);

            // slide these in manually so we don't have to sleep for a long time
            chkptr
                .checkpoints
                .readers
                .write()
                .unwrap()
                .get_mut(&generation)
                .unwrap()
                .completed_at = Some(Utc::now() - chrono::Duration::seconds(removed));

            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
        }

        // Update one that would otherwise be expired to ensure it sticks around
        chkptr.update_checkpoint(cases[2].0, 42);

        // Expiration is piggybacked on the persistence interval, so do a write to trigger it
        chkptr.write_checkpoints().await.unwrap();

        assert_eq!(chkptr.get_checkpoint(cases[0].0), Some(0));
        assert_eq!(chkptr.get_checkpoint(cases[1].0), None);
        assert_eq!(chkptr.get_checkpoint(cases[2].0), Some(42));
        assert_eq!(chkptr.get_checkpoint(cases[3].0), None);
    }

    #[tokio::test]
    async fn test_checkpointer_strategy_checksum_happy_path() {
        let data_dir = tempdir().unwrap();

        let mut fingerprinter = crate::Fingerprinter::new(
            crate::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 1,
            },
            1024,
            false,
        );

        let log_path = data_dir.path().join("test.log");
        let contents = "hello i am a test log line that is just long enough but not super long\n";
        fs::write(&log_path, contents)
            .await
            .expect("writing test data");

        let new = fingerprinter
            .fingerprint(&log_path)
            .await
            .expect("getting new checksum");

        assert!(matches!(new, FileFingerprint::FirstLinesChecksum(_)));

        let mut chkptr = Checkpointer::new(data_dir.path());
        chkptr.update_checkpoint(new, 1234);
        assert_eq!(Some(1234), chkptr.get_checkpoint(new));
    }

    // guards against accidental changes to the checkpoint serialization
    #[tokio::test]
    async fn test_checkpointer_serialization() {
        let fingerprints = vec![
            (
                FileFingerprint::DevInode(1, 2),
                r#"{"version":"1","checkpoints":[{"fingerprint":{"dev_inode":[1,2]},"position":1234}]}"#,
            ),
            (
                FileFingerprint::FirstLinesChecksum(78910),
                r#"{"version":"1","checkpoints":[{"fingerprint":{"first_lines_checksum":78910},"position":1234}]}"#,
            ),
        ];
        for (fingerprint, expected) in fingerprints {
            let expected: serde_json::Value = serde_json::from_str(expected).unwrap();

            let position: FilePosition = 1234;
            let data_dir = tempdir().unwrap();
            let mut chkptr = Checkpointer::new(data_dir.path());

            chkptr.update_checkpoint(fingerprint, position);
            chkptr.write_checkpoints().await.unwrap();

            let got: serde_json::Value = {
                let s = fs::read_to_string(data_dir.path().join(CHECKPOINT_FILE_NAME))
                    .await
                    .unwrap();
                let mut checkpoints: serde_json::Value = serde_json::from_str(&s).unwrap();
                for checkpoint in checkpoints["checkpoints"].as_array_mut().unwrap() {
                    checkpoint.as_object_mut().unwrap().remove("modified");
                }
                checkpoints
            };

            assert_eq!(expected, got);
        }
    }

    // guards against accidental changes to the checkpoint deserialization and tests deserializing
    // old checkpoint versions
    #[tokio::test]
    async fn test_checkpointer_deserialization() {
        let serialized_checkpoints = r#"
{
  "version": "1",
  "checkpoints": [
    {
      "fingerprint": { "dev_inode": [ 1, 2 ] },
      "position": 1234,
      "modified": "2021-07-12T18:19:11.769003Z"
    },
    {
      "fingerprint": { "first_line_checksum": 1234 },
      "position": 1234,
      "modified": "2021-07-12T18:19:11.769003Z"
    },
    {
      "fingerprint": { "first_lines_checksum": 78910 },
      "position": 1234,
      "modified": "2021-07-12T18:19:11.769003Z"
    }
  ]
}
        "#;
        let fingerprints = vec![
            FileFingerprint::DevInode(1, 2),
            FileFingerprint::FirstLinesChecksum(1234),
            FileFingerprint::FirstLinesChecksum(78910),
        ];

        let data_dir = tempdir().unwrap();

        let mut chkptr = Checkpointer::new(data_dir.path());

        fs::write(
            data_dir.path().join(CHECKPOINT_FILE_NAME),
            serialized_checkpoints,
        )
        .await
        .unwrap();

        chkptr.read_checkpoints(None).await;

        for fingerprint in fingerprints {
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(1234));
        }
    }

    #[tokio::test]
    async fn test_checkpointer_expiration_inode() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: FilePosition = 1234;
        let data_dir = tempdir().unwrap();
        let chkptr = Checkpointer::new(data_dir.path());

        let generation = next_owner_generation();
        chkptr
            .checkpoints
            .register_reader(Some(fingerprint), generation, position);
        assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));

        chkptr.checkpoints.finish_reader(generation, position);
        chkptr.checkpoints.remove_expired();
        assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));

        // Hack the timestamp to be in the past
        let past = Utc::now() - Duration::seconds(61);
        chkptr
            .checkpoints
            .readers
            .write()
            .unwrap()
            .get_mut(&generation)
            .unwrap()
            .completed_at = Some(past);

        chkptr.checkpoints.remove_expired();
        assert_eq!(chkptr.get_checkpoint(fingerprint), None);
    }

    #[tokio::test]
    async fn test_checkpointer_serialization_inode() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: FilePosition = 1234;
        let data_dir = tempdir().unwrap();
        let mut chkptr = Checkpointer::new(data_dir.path());

        chkptr.update_checkpoint(fingerprint, position);
        assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));

        chkptr.write_checkpoints().await.unwrap();
        assert!(data_dir.path().join(CHECKPOINT_FILE_NAME).exists());
        assert!(!data_dir.path().join(TMP_FILE_NAME).exists());
    }

    #[tokio::test]
    async fn test_checkpointer_deserialization_inode() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: u64 = 1234;
        let data_dir = tempdir().unwrap();

        // load and persist the checkpoints
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.update_checkpoint(fingerprint, position);
            chkptr.write_checkpoints().await.unwrap();
        }

        // read them back
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.read_checkpoints(None).await;
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));
        }
    }

    #[tokio::test]
    async fn test_checkpointer_restart_inode() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: u64 = 1234;
        let data_dir = tempdir().unwrap();

        // load and persist the checkpoints
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.update_checkpoint(fingerprint, position);
            chkptr.write_checkpoints().await.unwrap();
        }

        // simulate a crash by writing to the tmp file
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.update_checkpoint(fingerprint, position + 1);
            let current = chkptr.checkpoints.get_state();
            let f = std::io::BufWriter::new(std::fs::File::create(&chkptr.tmp_file_path).unwrap());
            serde_json::to_writer(f, &current).unwrap();
        }

        // read them back and assert we get the tmp file
        {
            let mut chkptr = Checkpointer::new(data_dir.path());
            chkptr.read_checkpoints(None).await;
            assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position + 1));
        }
    }

    #[test]
    fn test_checkpointer_file_upgrades_inode() {
        let fingerprint = FileFingerprint::DevInode(1, 2);
        let position: u64 = 1234;
        let data_dir = tempdir().unwrap();
        let chkptr = Checkpointer::new(data_dir.path());

        let generation = next_owner_generation();
        chkptr
            .checkpoints
            .register_reader(Some(fingerprint), generation, position);
        assert_eq!(chkptr.get_checkpoint(fingerprint), Some(position));

        let fingerprint2 = FileFingerprint::DevInode(3, 4);
        assert!(chkptr.checkpoints.bind_reader(generation, fingerprint2));
        assert_eq!(chkptr.get_checkpoint(fingerprint), None);
        assert_eq!(chkptr.get_checkpoint(fingerprint2), Some(position));
    }
}
