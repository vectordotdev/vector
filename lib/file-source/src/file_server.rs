use std::{
    cmp,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{self, Duration},
};

use crate::reader_registry::{ReaderRegistry, RetiredIdentityIndex};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use file_source_common::{
    FileFingerprint, FileSourceInternalEvents, Fingerprinter, OwnerGeneration, PrefixWanted,
    ReadFrom,
    checkpointer::{Checkpointer, CheckpointsView, ReaderCheckpoint, StartPosition},
};
use futures::{
    Future, Sink, SinkExt,
    future::{Either, select},
};
use futures_util::future::join_all;
use tokio::{
    fs::{self, remove_file},
    time::sleep,
};

use tokio_util::task::JoinMap;
use tracing::{debug, error, info, trace, warn};

use crate::{
    file_watcher::{FileWatcher, RawLineResult, identify_event_paths, identify_paths_in_tree},
    notify_watcher::{
        NotifyDiscovery, NotifyMessage, file_symlink_targets, matches_directory_symlink,
    },
    paths_provider::PathsProvider,
};

/// How long to briefly wait for more OS-level file events to arrive, after the first one, before
/// running a reconciliation pass -- so a burst of events (e.g. an editor doing several small
/// writes) collapses into one pass instead of one per event. Deliberately a small, fixed
/// constant rather than derived from user-facing config: `glob_minimum_cooldown`/
/// `reconcile_interval` control how *rarely* discovery runs, which is the opposite of what this
/// value is for. In particular, a user who sets a large `glob_minimum_cooldown`/
/// `reconcile_interval` specifically to make the (expensive) backstop reconciliation pass rare
/// under `FileDiscoveryMode::Notify` must not have that same value silently become the debounce
/// window and delay every single notify-driven discovery by that same large amount.
const NOTIFY_EVENT_DEBOUNCE: Duration = Duration::from_millis(50);

/// How often the background checkpoint-writer task persists checkpoints to disk. Kept independent
/// of `glob_minimum_cooldown`, which is documented as ignored under `Notify` mode -- otherwise a
/// large `glob_minimum_cooldown` would silently also throttle checkpoint persistence.
const CHECKPOINT_WRITE_INTERVAL: Duration = Duration::from_secs(1);

/// Minimum delay between retries after an idle-file removal fails. This prevents a persistent
/// filesystem error from turning the removal deadline into a zero-duration busy loop.
const IDLE_REMOVAL_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Minimum time between two full glob+fingerprint reconciliation passes (`discover`) triggered by
/// notify events. Without this, a file under sustained writes would trigger a full re-glob on
/// every `NOTIFY_EVENT_DEBOUNCE` window indefinitely. Doesn't delay reads of already-tracked
/// files (those run every main-loop iteration regardless), but does delay
/// `FileWatcher::mark_ready_to_read`'s nudge by up to this much, since that only happens inside
/// `discover`.
const MIN_NOTIFY_DISCOVERY_INTERVAL: Duration = Duration::from_millis(500);

/// Above this many distinct paths accumulated from notify events since the last reconciliation
/// pass, stop tracking them individually and treat the wakeup as "something changed".
const NOTIFY_WAKEUP_PATH_LIMIT: usize = 1024;

/// Keep rename candidates separately from ordinary change paths. A large write burst must not
/// discard the paths needed to recover an idle rotated file.
const NOTIFY_RENAME_PATH_LIMIT: usize = 1024;

/// Accumulates, between reconciliation passes, which specific paths (if known) notify events have
/// named -- so that `discover`'s "nudge this watcher past its read-pacing timers" step (see
/// `FileWatcher::mark_ready_to_read`) only touches watchers a concrete event actually named,
/// instead of every currently-tracked watcher on every single notify event regardless of which
/// path it was about. The latter is an O(N) cost (N = number of tracked files) per event, which
/// under a large `include` glob turns "one file got appended to" into "redundantly reconsider
/// every other file's read pacing too."
#[derive(Debug, Default)]
struct NotifyWakeup {
    state: NotifyWakeupState,
    /// Canonical forms of named event paths. This is populated once per notify batch so a
    /// watcher whose glob path contains a symlink can still be nudged without canonicalizing
    /// every tracked file on every discovery pass.
    canonical_paths: HashSet<PathBuf>,
    /// Raw paths awaiting their first canonicalization attempt. Keeping only this delta makes
    /// repeated notify events O(new paths) while still retrying paths that temporarily disappear
    /// during a rename.
    canonical_paths_pending: HashSet<PathBuf>,
    /// Paths whose first canonicalization attempt failed. These are retried once after the current
    /// notify debounce batch, rather than once for every event in that batch.
    canonical_paths_retry: HashSet<PathBuf>,
    #[cfg(test)]
    canonical_paths_resolution_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    canonical_paths_resolution_gate: Option<Arc<tokio::sync::Semaphore>>,
    #[cfg(test)]
    rename_lookup_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    rename_lookup_gate: Option<Arc<tokio::sync::Semaphore>>,
    rename_paths: HashSet<PathBuf>,
    rename_paths_incomplete: bool,
    #[cfg(test)]
    event_identity_scans: Option<Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    rename_tree_identity_scans: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

#[derive(Debug, Default)]
enum NotifyWakeupState {
    #[default]
    None,
    Paths(HashSet<PathBuf>),
    All,
}

impl NotifyWakeup {
    fn is_pending(&self) -> bool {
        !matches!(&self.state, NotifyWakeupState::None)
    }

    fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        // A pathless notify event is coarse by definition. Preserve that meaning even if a
        // named event arrives before the pending wakeup is reconciled.
        if paths.is_empty() {
            self.mark_all();
            return;
        }
        let mut newly_added = HashSet::new();

        match &mut self.state {
            NotifyWakeupState::All => {}
            NotifyWakeupState::None => {
                let set: HashSet<PathBuf> = paths.into_iter().collect();
                self.state = if set.len() > NOTIFY_WAKEUP_PATH_LIMIT {
                    NotifyWakeupState::All
                } else {
                    newly_added.extend(set.iter().cloned());
                    NotifyWakeupState::Paths(set)
                };
            }
            NotifyWakeupState::Paths(existing) => {
                for path in paths {
                    if existing.insert(path.clone()) {
                        newly_added.insert(path);
                    }
                }
                if existing.len() > NOTIFY_WAKEUP_PATH_LIMIT {
                    self.state = NotifyWakeupState::All;
                }
            }
        }

        if matches!(self.state, NotifyWakeupState::Paths(_)) {
            self.canonical_paths_pending.extend(newly_added);
        } else {
            self.canonical_paths.clear();
            self.canonical_paths_pending.clear();
            self.canonical_paths_retry.clear();
        }
    }

    /// Resolve named event paths without blocking the async file-server task. Notify callbacks
    /// run outside the runtime, so filesystem work must be offloaded before matching symlinked
    /// watcher paths during reconciliation.
    async fn resolve_canonical_paths(&mut self) {
        let paths: Vec<PathBuf> = match &self.state {
            NotifyWakeupState::Paths(_) => self.canonical_paths_pending.iter().cloned().collect(),
            NotifyWakeupState::None | NotifyWakeupState::All => return,
        };
        if paths.is_empty() {
            return;
        }

        #[cfg(test)]
        if let (Some(started), Some(gate)) = (
            &self.canonical_paths_resolution_started,
            &self.canonical_paths_resolution_gate,
        ) {
            started.notify_one();
            let _permit = gate.acquire().await.expect("test gate is not closed");
        }

        let canonical_paths = join_all(paths.iter().map(fs::canonicalize))
            .await
            .into_iter();
        for (path, canonical) in paths.into_iter().zip(canonical_paths) {
            self.canonical_paths_pending.remove(&path);
            if let Ok(canonical) = canonical {
                self.canonical_paths.insert(canonical);
                self.canonical_paths_retry.remove(&path);
            } else {
                self.canonical_paths_retry.insert(path);
            }
        }
        if self.canonical_paths.len() > NOTIFY_WAKEUP_PATH_LIMIT {
            self.mark_all();
        }
    }

    /// Retry unresolved paths once the current notify debounce batch is complete. A rename can make
    /// a missing path available again, and a canceled drain can leave paths in the pending set.
    async fn retry_canonical_paths(&mut self) {
        let paths: Vec<PathBuf> = match &self.state {
            NotifyWakeupState::Paths(_) => self
                .canonical_paths_retry
                .union(&self.canonical_paths_pending)
                .cloned()
                .collect(),
            NotifyWakeupState::None | NotifyWakeupState::All => return,
        };
        if paths.is_empty() {
            return;
        }

        let canonical_paths = join_all(paths.iter().map(fs::canonicalize))
            .await
            .into_iter();
        for (path, canonical) in paths.into_iter().zip(canonical_paths) {
            self.canonical_paths_pending.remove(&path);
            if let Ok(canonical) = canonical {
                self.canonical_paths.insert(canonical);
                self.canonical_paths_retry.remove(&path);
            } else {
                self.canonical_paths_retry.insert(path);
            }
        }
        if self.canonical_paths.len() > NOTIFY_WAKEUP_PATH_LIMIT {
            self.mark_all();
        }
    }

    fn add_removed_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        self.add_paths(paths.iter().cloned());
        self.add_rename_candidates(paths);
    }

    fn add_created_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        self.add_paths(paths.iter().cloned());
        self.add_rename_candidates(paths);
    }

    fn add_rename_candidates(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if self.rename_paths.len() < NOTIFY_RENAME_PATH_LIMIT
                || self.rename_paths.contains(&path)
            {
                self.rename_paths.insert(path);
            } else {
                self.rename_paths_incomplete = true;
            }
        }
    }

    fn mark_all(&mut self) {
        self.state = NotifyWakeupState::All;
        self.canonical_paths.clear();
        self.canonical_paths_pending.clear();
        self.canonical_paths_retry.clear();
    }

    fn take(&mut self) -> NotifyWakeup {
        std::mem::take(self)
    }

    /// Whether `path` should have its watcher nudged past its own read-pacing timers (see
    /// `FileWatcher::mark_ready_to_read`) for this reconciliation pass.
    fn names(&self, path: &Path, canonical_path: Option<&Path>) -> bool {
        match &self.state {
            NotifyWakeupState::None => false,
            NotifyWakeupState::All => true,
            NotifyWakeupState::Paths(paths) => {
                paths.contains(path)
                    || canonical_path.is_some_and(|path| self.canonical_paths.contains(path))
            }
        }
    }

    /// Return paths from an ordinary change event. These events are safe to process directly:
    /// create/remove/rename events retain `rename_paths` and use the full reconciliation path,
    /// while a plain modification only needs to fingerprint the files it named.
    fn targeted_change_paths(&self) -> Option<&HashSet<PathBuf>> {
        if !self.rename_paths.is_empty() {
            return None;
        }
        match &self.state {
            NotifyWakeupState::Paths(paths) if !paths.is_empty() => Some(paths),
            NotifyWakeupState::None | NotifyWakeupState::All | NotifyWakeupState::Paths(_) => None,
        }
    }

    fn has_specific_paths(&self) -> bool {
        matches!(&self.state, NotifyWakeupState::Paths(paths) if !paths.is_empty())
    }

    fn named_paths(&self) -> Option<&HashSet<PathBuf>> {
        (!self.rename_paths.is_empty()).then_some(&self.rename_paths)
    }

    fn requires_broad_rename_scan(&self) -> bool {
        self.rename_paths_incomplete
            // Raw rename paths are only candidates. Until one resolves to this watcher's inode,
            // the path may already be gone (RenameFrom/Remove), so a tree scan is still needed.
            || !self.rename_paths.is_empty()
            || matches!(
                &self.state,
                NotifyWakeupState::None | NotifyWakeupState::All
            )
            || matches!(&self.state, NotifyWakeupState::Paths(paths) if paths.is_empty())
    }

    fn rename_paths_incomplete(&self) -> bool {
        self.rename_paths_incomplete
    }
}

/// Whether a watcher that `discover`'s glob/fingerprint pass just marked unfindable should be
/// reaped (`set_dead`) on this cycle.
///
/// An `Active` watcher left unfindable keeps getting read (and, on EOF, marked dead) every cycle
/// regardless of `rotate_wait`, so `rotate_wait` only matters there as a grace period against a
/// premature `unwatch`; this function's `false` result for such a watcher (until `rotate_wait`
/// elapses) preserves that pre-existing behavior unchanged.
///
/// An `Idle` watcher is normally not read while unfindable, because reopening its old path could
/// attach the stale checkpoint to a replacement file. It is instead given one full
/// `discovery_interval` to be fingerprint-matched at a new in-glob path. If the watcher has been
/// located by identity at a path outside the glob, it follows the old `rotate_wait` grace period
/// just like an `Active` watcher; `poll_idle_watchers` continues checking that known path.
/// If rename candidates were truncated by a burst, defer this short idle grace period for a bounded
/// recovery window, because the missing destination may still be found by a later pass. The window
/// is managed by the caller and must not be extended by unrelated unfindable watchers.
fn should_reap_unfindable_watcher(
    is_idle: bool,
    path_outside_glob: bool,
    unfindable_for: Duration,
    discovery_interval: Duration,
    rotate_wait: Duration,
    rename_recovery_protected: bool,
) -> bool {
    (is_idle
        && !path_outside_glob
        && !rename_recovery_protected
        && unfindable_for > discovery_interval)
        || unfindable_for > rotate_wait
}

/// Move a tracked watcher from `old_key` to `new_key`, carrying its checkpoint with it.
///
/// A file's fingerprint is not stable: an in-place rewrite (`copytruncate`, or an application that
/// truncates and rewrites its own log) changes the first line that `FirstLinesChecksum` hashes. The
/// watcher is still the right reader for that path, but its `fp_map` key -- which is what
/// `Line::file_id` carries downstream and what the checkpointer persists under -- now names a
/// fingerprint the file no longer has. Left alone, two things go wrong: emitted lines are
/// checkpointed under an identity that does not match the file, and the next full pass does not
/// recognise the new fingerprint as tracked and starts a *second* watcher on the same path.
///
/// Returns `false` when `new_key` is already occupied, which means some other watcher legitimately
/// owns that fingerprint (two files can share one, e.g. identical first lines); rekeying would
/// evict it, so the caller must leave the collision to the full pass instead.
/// The key a watcher for `path` is currently filed under, if any.
///
/// Extracted so the `IndexMap` iterator is dropped before the caller awaits anything: that iterator
/// is not `Send`, and holding it across an `await` makes `FileServer::run`'s future non-`Send`.
/// Resolves a discovered path to the watcher already tracking it, for the full pass.
///
/// Needed when a tracked file's fingerprint changes (an in-place rewrite), so `fp_map`'s own lookup
/// misses. Scanning `fp_map` for each such path is quadratic in the number of rewritten files:
/// measured at 185ms for 20k, string comparison alone, excluding the two `absolutize` allocations
/// `matches_path` performs per comparison.
///
/// Built on the first miss, then maintained in place. Rebuilding after each mutation instead would be
/// the same O(N^2) with more hashing, since a burst mutates on every path.
#[derive(Default)]
struct TrackedPathIndex {
    keys_by_path: Option<HashMap<PathBuf, FileFingerprint>>,
    /// The spellings filed under each key, so a rekey touches only its own entries.
    ///
    /// Without it, rekeying scans every value: measured at 935ms for 20k rewrites, *worse* than the
    /// 185ms linear search this type replaces.
    paths_by_key: HashMap<FileFingerprint, Vec<PathBuf>>,
    #[cfg(test)]
    builds: usize,
}

impl TrackedPathIndex {
    fn key_for_path(
        &mut self,
        fp_map: &ReaderRegistry,
        path: &Path,
        canonical_path: Option<&Path>,
        cwd: Option<&Path>,
    ) -> Option<FileFingerprint> {
        if self.keys_by_path.is_none() {
            #[cfg(test)]
            {
                self.builds += 1;
            }
            let mut index: HashMap<PathBuf, FileFingerprint> =
                HashMap::with_capacity(fp_map.len() * 2);
            let mut by_key: HashMap<FileFingerprint, Vec<PathBuf>> =
                HashMap::with_capacity(fp_map.len());
            for (&key, watcher) in fp_map {
                let mut record = |spelling: PathBuf| {
                    if index.entry(spelling.clone()).or_insert(key) == &key {
                        by_key.entry(key).or_default().push(spelling);
                    }
                };
                record(crate::absolutize(&watcher.path, cwd));
                if let Some(canonical) = watcher.canonical_path() {
                    record(canonical.to_path_buf());
                }
            }
            self.keys_by_path = Some(index);
            self.paths_by_key = by_key;
        }
        let keys_by_path = self
            .keys_by_path
            .as_ref()
            .expect("just built above if it was absent");
        // Both spellings, as the scan did: a candidate can itself be an alias (overlapping includes,
        // or a glob through a symlink), and missing that adds a second reader for one inode.
        keys_by_path
            .get(&crate::absolutize(path, cwd))
            .or_else(|| canonical_path.and_then(|canonical| keys_by_path.get(canonical)))
            .copied()
    }

    /// A watcher moved from `old_key` to `new_key`; its paths are unchanged.
    fn rekeyed(&mut self, old_key: FileFingerprint, new_key: FileFingerprint) {
        let Some(index) = self.keys_by_path.as_mut() else {
            return;
        };
        let Some(spellings) = self.paths_by_key.remove(&old_key) else {
            return;
        };
        for spelling in &spellings {
            if let Some(key) = index.get_mut(spelling) {
                *key = new_key;
            }
        }
        self.paths_by_key.insert(new_key, spellings);
    }

    fn removed(&mut self, key: FileFingerprint) {
        let Some(index) = self.keys_by_path.as_mut() else {
            return;
        };
        if let Some(spellings) = self.paths_by_key.remove(&key) {
            for spelling in spellings {
                if index.get(&spelling) == Some(&key) {
                    index.remove(&spelling);
                }
            }
        }
    }

    fn replaced(
        &mut self,
        old_key: FileFingerprint,
        new_key: FileFingerprint,
        watcher: &FileWatcher,
        cwd: Option<&Path>,
    ) {
        self.removed(old_key);
        self.inserted(new_key, watcher, cwd);
    }

    fn path_updated(&mut self, key: FileFingerprint, watcher: &FileWatcher, cwd: Option<&Path>) {
        self.removed(key);
        self.inserted(key, watcher, cwd);
    }

    fn inserted(&mut self, key: FileFingerprint, watcher: &FileWatcher, cwd: Option<&Path>) {
        let Some(keys_by_path) = self.keys_by_path.as_mut() else {
            return;
        };
        let paths_by_key = &mut self.paths_by_key;
        let mut record = |spelling: PathBuf| {
            if keys_by_path.entry(spelling.clone()).or_insert(key) == &key {
                paths_by_key.entry(key).or_default().push(spelling);
            }
        };
        record(crate::absolutize(&watcher.path, cwd));
        if let Some(canonical) = watcher.canonical_path() {
            record(canonical.to_path_buf());
        }
    }
}

#[derive(Default)]
struct RenameIdentityCache {
    event_paths: Option<HashSet<PathBuf>>,
    event_identities: Option<HashMap<crate::file_watcher::FileIdentity, Vec<PathBuf>>>,
    event_identities_initialized: bool,
    event_identities_refreshed: bool,
    tree_identities_by_root:
        HashMap<PathBuf, HashMap<crate::file_watcher::FileIdentity, Vec<PathBuf>>>,
    refreshed_tree_roots: HashSet<PathBuf>,
    retry_event_paths: HashSet<PathBuf>,
    #[cfg(test)]
    event_identity_scans: Option<Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    tree_identity_scans: Option<Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    rename_lookup_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    rename_lookup_gate: Option<Arc<tokio::sync::Semaphore>>,
    #[cfg(test)]
    rename_lookup_gate_used: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum RenamePathLookup {
    Found(PathBuf),
    Missing,
    Deferred,
}

impl RenameIdentityCache {
    async fn find_renamed_path(&mut self, watcher: &FileWatcher, root: &Path) -> RenamePathLookup {
        let refresh_was_consumed = self.event_identities_refreshed;
        if !self.event_identities_initialized {
            self.refresh_event_identities().await;
            self.event_identities_initialized = true;
        }
        if let Some(path) =
            find_renamed_path_in_cached_identities(watcher, self.event_identities.as_ref(), None)
                .await
        {
            return RenamePathLookup::Found(path);
        }

        if !self.tree_identities_by_root.contains_key(root) {
            self.refresh_tree_identities(root).await;
        }

        let cached = find_renamed_path_in_cached_identities(
            watcher,
            self.event_identities.as_ref(),
            self.tree_identities_by_root.get(root),
        )
        .await;
        if let Some(path) = cached {
            return RenamePathLookup::Found(path);
        }

        // A filesystem can change while this pass is running. Refresh each shared index at most
        // once after its initial scan, then retry against those shared snapshots for every reader.
        if !self.event_identities_refreshed {
            self.refresh_event_identities().await;
            self.event_identities_refreshed = true;
        }
        if self.refreshed_tree_roots.insert(root.to_path_buf()) {
            self.refresh_tree_identities(root).await;
        }

        let lookup = match find_renamed_path_in_cached_identities(
            watcher,
            self.event_identities.as_ref(),
            self.tree_identities_by_root.get(root),
        )
        .await
        {
            Some(path) => RenamePathLookup::Found(path),
            None if refresh_was_consumed && self.event_paths.is_some() => {
                RenamePathLookup::Deferred
            }
            None => RenamePathLookup::Missing,
        };

        #[cfg(test)]
        if !self.rename_lookup_gate_used
            && let (Some(started), Some(gate)) =
                (&self.rename_lookup_started, &self.rename_lookup_gate)
        {
            self.rename_lookup_gate_used = true;
            started.notify_one();
            let _permit = gate.acquire().await.expect("test gate is not closed");
        }

        lookup
    }

    fn retain_event_paths_for_retry(&mut self) {
        if let Some(paths) = &self.event_paths {
            self.retry_event_paths.extend(paths.iter().cloned());
        }
    }

    async fn refresh_event_identities(&mut self) {
        let Some(paths) = self.event_paths.clone() else {
            self.event_identities = None;
            return;
        };
        #[cfg(test)]
        if let Some(scans) = &self.event_identity_scans {
            scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.event_identities = Some(identify_event_paths(&paths).await);
    }

    async fn refresh_tree_identities(&mut self, root: &Path) {
        #[cfg(test)]
        if let Some(scans) = &self.tree_identity_scans {
            scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.tree_identities_by_root
            .insert(root.to_path_buf(), identify_paths_in_tree(root).await);
    }
}

async fn find_renamed_path_in_cached_identities(
    watcher: &FileWatcher,
    event_identities: Option<&HashMap<crate::file_watcher::FileIdentity, Vec<PathBuf>>>,
    tree_identities: Option<&HashMap<crate::file_watcher::FileIdentity, Vec<PathBuf>>>,
) -> Option<PathBuf> {
    let cached = watcher
        .find_renamed_path_in_identities(event_identities)
        .or_else(|| watcher.find_renamed_path_in_identities(tree_identities));
    if let Some(cached) = cached
        && watcher.candidate_has_tracked_identity(cached.clone()).await
    {
        return Some(cached);
    }

    let identity = watcher.identity()?;
    let cwd = std::env::current_dir().ok();
    let current_path = crate::absolutize(&watcher.path, cwd.as_deref());
    for identities in [event_identities, tree_identities].into_iter().flatten() {
        for candidate in identities.get(&identity).into_iter().flatten() {
            if crate::absolutize(candidate, cwd.as_deref()) != current_path
                && watcher
                    .candidate_has_tracked_identity(candidate.clone())
                    .await
            {
                return Some(candidate.clone());
            }
        }
    }
    None
}

fn finish_watcher_fingerprint(
    watcher: &mut FileWatcher,
    checkpoints: &CheckpointsView,
    fingerprint: FileFingerprint,
) {
    // Publish a reset before completing the fingerprint. Otherwise a checkpoint snapshot can
    // observe the new content with the old generation's acknowledged offset until the pass ends.
    if watcher.take_reader_restarted() {
        restart_watcher_checkpoint_with_fingerprint(watcher, checkpoints, Some(fingerprint));
    }
    checkpoints.bind_reader(watcher.generation(), fingerprint);
    watcher.fingerprint_completed();
}

fn restart_watcher_checkpoint(
    watcher: &mut FileWatcher,
    checkpoints: &CheckpointsView,
    file_id: FileFingerprint,
) {
    // A provisional reader's slot key may be a synthesized identity, never a content fingerprint.
    if checkpoints.reader_needs_fingerprint(watcher.generation()) {
        restart_watcher_checkpoint_preserving_previous_without_fingerprint(watcher, checkpoints);
    } else {
        restart_watcher_checkpoint_with_fingerprint(watcher, checkpoints, Some(file_id));
    }
}

fn restart_watcher_checkpoint_with_fingerprint(
    watcher: &mut FileWatcher,
    checkpoints: &CheckpointsView,
    fingerprint: Option<FileFingerprint>,
) {
    let previous = watcher.generation();
    let generation = watcher.take_new_generation();
    let restarted = match fingerprint {
        Some(fingerprint) => checkpoints.restart_reader(fingerprint, previous, generation),
        None => checkpoints.restart_reader_without_fingerprint(previous, generation),
    };
    if !restarted {
        checkpoints.register_reader_for_reset(fingerprint, generation, 0);
    }
    // A rewrite can change the format, so publish the reader's current skip state.
    checkpoints.set_reader_gzip_read_skipped(generation, watcher.gzip_read_skipped());
}

fn restart_watcher_checkpoint_preserving_previous_without_fingerprint(
    watcher: &mut FileWatcher,
    checkpoints: &CheckpointsView,
) {
    let previous = watcher.generation();
    let generation = watcher.take_new_generation();
    if !checkpoints
        .restart_reader_preserving_previous_checkpoint_without_fingerprint(previous, generation)
    {
        checkpoints.register_reader(None, generation, 0);
    }
    checkpoints.set_reader_gzip_read_skipped(generation, watcher.gzip_read_skipped());
}

fn restart_reactivated_watchers(fp_map: &mut ReaderRegistry, checkpoints: &CheckpointsView) {
    for (_, watcher) in &mut *fp_map {
        if watcher.take_reader_restarted() {
            restart_watcher_checkpoint_preserving_previous_without_fingerprint(
                watcher,
                checkpoints,
            );
        }
    }
}

fn rekey_watcher(
    fp_map: &mut ReaderRegistry,
    checkpoints: &CheckpointsView,
    old_key: FileFingerprint,
    new_key: FileFingerprint,
) -> bool {
    if old_key == new_key {
        return true;
    }
    if fp_map.contains_key(&new_key) {
        return false;
    }
    // Change only the lookup index. The reader's identity and its scheduling position remain
    // unchanged, including any rotation output already waiting for this reader's turn.
    if !fp_map.rekey(old_key, new_key) {
        return false;
    }
    let watcher = fp_map.get_mut(&new_key).expect("rekeyed reader exists");
    // Asks the watcher whether its reader was repositioned onto different content, rather than
    // inferring it from a zero offset: a watcher that simply has not read anything yet also sits at
    // zero, and resetting its checkpoint would discard a resumed position.
    let restarted = watcher.take_reader_restarted();
    if !restarted {
        checkpoints.bind_reader(watcher.generation(), new_key);
        return true;
    }
    // Rewrites start a new content generation. Fingerprint completion for an unchanged reader
    // was handled above without invalidating its in-flight acknowledgements.
    let previous_generation = watcher.generation();
    let generation = watcher.take_new_generation();
    if !checkpoints.restart_reader_preserving_previous_checkpoint(
        new_key,
        previous_generation,
        generation,
    ) {
        checkpoints.register_reader_for_reset(Some(new_key), generation, 0);
    }
    checkpoints.set_reader_gzip_read_skipped(generation, watcher.gzip_read_skipped());
    true
}

/// Whether any component of `path` is a symlink.
///
/// Asked of the filesystem, because comparing a path against its canonical form does not answer it:
/// canonicalization also rewrites paths with no symlink involved (a Windows 8.3 short name becomes
/// the long name under a `\\?\` prefix; macOS `/var` becomes `/private/var`), and treating that as a
/// symlink forces a full glob pass for every unrelated file in a watched directory.
async fn path_contains_symlink(path: &Path) -> bool {
    for ancestor in path.ancestors() {
        if fs::symlink_metadata(ancestor)
            .await
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return true;
        }
    }
    false
}

/// Whether `canonical_path` can be reached from `directory` through a symlink at most `depth` levels
/// below it.
///
/// A glob's wildcard component can traverse a symlink (`<root>/*/*.log` where `<root>/linked` points
/// elsewhere), which no comparison of the pattern's literal prefix can detect.
///
/// `Some(false)` only when the tree was fully explored within `depth`. `None` when the bound stopped
/// the walk with directories left, since a link may sit deeper -- the caller must then defer to the
/// full glob pass rather than treat the event as excluded. Reached only for an untracked event path
/// that matched no spelling, which is what keeps the walk off the hot path.
async fn path_reachable_through_child_link(
    directory: &Path,
    canonical_path: &Path,
    depth: usize,
) -> Option<bool> {
    // Breadth-first to `depth`, so a recursive `**` pattern finds a link nested below a real
    // subdirectory while a single-`*` pattern still reads one level. Iterative rather than
    // recursive: an `async fn` that awaits itself needs boxing, and the bound is the point.
    let mut frontier = vec![directory.to_path_buf()];
    for _ in 0..depth {
        let mut next = Vec::new();
        // Any traversal error makes the answer undecided rather than negative: a directory that is
        // momentarily unreadable would otherwise leave `next` empty and be reported as "fully
        // explored, no link", so the caller would skip the glob pass for a file it should have found.
        for directory in &frontier {
            let Ok(mut entries) = fs::read_dir(directory).await else {
                return None;
            };
            loop {
                let entry = match entries.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(_) => return None,
                };
                let Ok(file_type) = entry.file_type().await else {
                    return None;
                };
                if file_type.is_symlink() {
                    let Ok(target) = fs::canonicalize(entry.path()).await else {
                        return None;
                    };
                    if canonical_path.starts_with(&target) {
                        return Some(true);
                    }
                    // A link to a directory can hold further links, and the path may be reached
                    // through one of those. Descending would need cycle protection, so the answer is
                    // undecided instead -- the full pass settles it.
                    if fs::metadata(&target)
                        .await
                        .is_ok_and(|metadata| metadata.is_dir())
                    {
                        return None;
                    }
                } else if file_type.is_dir() {
                    // A real subdirectory cannot itself explain the path (the prefix comparison
                    // already covers that), but a link may sit under it.
                    next.push(entry.path());
                }
            }
        }
        if next.is_empty() {
            // The tree under `directory` is fully explored: a definite "no link reaches this path".
            return Some(false);
        }
        frontier = next;
    }
    // The cap stopped the walk with directories still unexplored, so a link may sit deeper. Undecided,
    // not "no": reporting `false` here made the caller treat the event as excluded and skip the glob
    // pass, leaving a file undiscovered until the backstop and losing a short-lived one outright.
    None
}

/// How deep [`path_reachable_through_child_link`] should descend for `pattern`.
///
/// A `**` component matches any number of directories, so a link can sit arbitrarily deep; the walk
/// is capped rather than unbounded, because this runs per event and an unbounded descent is the O(N)
/// tree walk the targeted pass exists to avoid. Anything else needs only as many levels as the
/// pattern has wildcard components. Hitting the cap is not a negative answer -- the walk reports it as
/// undecided, so the event still reaches the full pass.
fn symlink_search_depth(pattern: &Path, literal_root: &Path) -> usize {
    /// Enough to cover the nesting real log layouts use (`<root>/<service>/<pod>/<container>`)
    /// without letting one event walk a deep tree.
    const RECURSIVE_DEPTH_CAP: usize = 4;

    let wildcard_components = pattern
        .strip_prefix(literal_root)
        .unwrap_or(pattern)
        .components()
        .count();
    if pattern
        .components()
        .any(|component| component.as_os_str() == "**")
    {
        wildcard_components.max(RECURSIVE_DEPTH_CAP)
    } else {
        // One level per wildcard component, and at least one: the component adjacent to the literal
        // root is where a link most often sits.
        wildcard_components.max(1)
    }
}

fn idle_watcher_can_be_polled(
    file_findable: bool,
    path_outside_glob: bool,
    path_has_tracked_identity: bool,
) -> bool {
    file_findable || (path_outside_glob && path_has_tracked_identity)
}

fn take_discovery_wakeup(
    pending: &mut NotifyWakeup,
    notify_wakeup_ready: bool,
    backstop_due: bool,
) -> NotifyWakeup {
    let mut wakeup = if notify_wakeup_ready || backstop_due {
        pending.take()
    } else {
        NotifyWakeup::default()
    };
    if backstop_due && wakeup.is_pending() {
        wakeup.mark_all();
    }
    wakeup
}

fn schedule_full_scan_required(
    notify_discovery: Option<&NotifyDiscovery>,
    pending_notify_wakeup: &mut NotifyWakeup,
) {
    // A watcher rebuild after reconciliation can drop events that the completed scan did not see.
    if notify_discovery.is_some_and(NotifyDiscovery::full_scan_required) {
        pending_notify_wakeup.mark_all();
    }
}

fn update_rename_recovery_deadline(
    deadline: Option<time::Instant>,
    incomplete: bool,
    now: time::Instant,
    discovery_interval: Duration,
) -> Option<time::Instant> {
    // Keep an already-live window unchanged. This makes repeated observations of one truncated
    // burst idempotent; only an incomplete burst observed after expiry starts a new window.
    if incomplete && deadline.is_none_or(|deadline| deadline <= now) {
        Some(
            now.checked_add(discovery_interval.saturating_mul(2))
                .unwrap_or(now),
        )
    } else {
        deadline
    }
}

/// Salvage `watcher`'s final unterminated line, if any, into `lines`. Call this right before
/// every `set_dead()` that doesn't already go through `read_line` first (which has its own flush
/// for the `Active` case) -- otherwise a trailing record with no delimiter is lost for good.
fn salvage_final_partial_line(
    watcher: &mut FileWatcher,
    file_id: FileFingerprint,
    lines: &mut Vec<Line>,
) {
    let Some(line) = watcher.take_final_partial_line() else {
        return;
    };
    let end_offset = line.offset + line.bytes.len() as u64;
    watcher.emitted_position = end_offset;
    lines.push(Line {
        text: line.bytes,
        filename: watcher.path.to_str().expect("not a valid path").to_owned(),
        file_id,
        generation: watcher.generation(),
        start_offset: line.offset,
        end_offset,
    });
}

/// Read one scheduling batch. Retired readers are released only after their final partial line.
async fn read_watcher_batch(
    watcher: &mut FileWatcher,
    file_id: FileFingerprint,
    lines: &mut Vec<Line>,
    max_read_bytes: usize,
    mut report_discarded: impl FnMut(&bytes::BytesMut),
) -> std::io::Result<usize> {
    let start_position = watcher.get_file_position();
    let bytes_read = loop {
        let RawLineResult {
            raw_line,
            discarded_for_size_and_truncated,
        } = watcher.read_line().await?;
        // Count separators and discarded input too. Payload size alone gives blank records
        // a zero cost, allowing an arbitrarily large batch despite max_read_bytes.
        let bytes_read =
            usize::try_from(watcher.get_file_position().saturating_sub(start_position))
                .unwrap_or(usize::MAX);
        for discarded in &discarded_for_size_and_truncated {
            report_discarded(discarded);
        }
        let Some(line) = raw_line else {
            if !watcher.is_idle() && !watcher.reached_eof() && !watcher.dead() {
                if bytes_read > max_read_bytes {
                    break bytes_read;
                }
                continue;
            }
            if watcher.retired {
                salvage_final_partial_line(watcher, file_id, lines);
                watcher.set_dead();
            }
            break bytes_read;
        };
        watcher.emitted_position = watcher.get_file_position();
        lines.push(Line {
            text: line.bytes,
            filename: watcher.path.to_str().expect("not a valid path").to_owned(),
            file_id,
            generation: watcher.generation(),
            start_offset: line.offset,
            end_offset: watcher.get_file_position(),
        });
        if bytes_read > max_read_bytes {
            break bytes_read;
        }
    };
    if bytes_read > 0 {
        watcher.refresh_gzip_raw_size_baseline().await;
    }
    Ok(bytes_read)
}

/// Whether the caller can continue using notify-based discovery after reconciliation.
#[derive(Debug, PartialEq, Eq)]
struct DiscoveryOutcome {
    keep_notify_discovery: bool,
    retry_rename_paths: HashSet<PathBuf>,
}

/// The next deadline `interval` after `now`, saturating to the farthest representable future instant.
///
/// `reconcile_interval_secs` takes any `u64`, and a value large enough to mean "effectively never"
/// overflows the clock -- which must not panic the source. Reusing an already-expired deadline would
/// turn that setting into a busy reconciliation loop, so find the largest delay this clock accepts.
fn schedule_after(now: time::Instant, interval: Duration, current: time::Instant) -> time::Instant {
    let Some(deadline) = now.checked_add(interval) else {
        let mut fallback = Duration::MAX;
        while now.checked_add(fallback).is_none() {
            fallback /= 2;
        }
        return now
            .checked_add(fallback)
            .expect("a halved duration must eventually fit in an Instant")
            .max(current);
    };
    deadline
}

fn pull_forward_discovery_deadline(
    now: time::Instant,
    next_interval: Duration,
    previous_interval: Duration,
    current_deadline: time::Instant,
) -> time::Instant {
    if next_interval < previous_interval {
        schedule_after(now, next_interval, current_deadline).min(current_deadline)
    } else {
        current_deadline
    }
}

fn file_read_sleep_duration(
    backoff_millis: usize,
    notify_wakeup_pending: bool,
    next_notify_discovery_time: time::Instant,
    now: time::Instant,
) -> Duration {
    let backoff = Duration::from_millis(backoff_millis as u64);
    if notify_wakeup_pending {
        backoff.min(next_notify_discovery_time.saturating_duration_since(now))
    } else {
        backoff
    }
}

/// `FileServer` is a Source which cooperatively schedules reads over files,
/// converting the lines of said files into `LogLine` structures.
///
/// `FileServer` is configured on a path to watch. The files do _not_ need to
/// exist at startup.
///
/// By default (see [`FileDiscoveryMode::PollingOnly`]) `FileServer` discovers changes by polling:
/// it re-globs its configured paths on a fixed interval (`glob_minimum_cooldown`), so new files
/// are discovered in at most that interval. This works identically across every OS with POSIX-ish
/// filesystem semantics, at the cost of holding an open file handle for, and periodically
/// re-fingerprinting, every matched file regardless of activity.
///
/// Optionally (see [`FileDiscoveryMode::Notify`]), `FileServer` can instead use OS-level file
/// system event notifications (inotify/FSEvents/`ReadDirectoryChangesW`, via the `notify` crate)
/// to discover changes promptly, without needing to poll. A much less frequent polling pass
/// (`reconcile_interval`) still runs as a correctness backstop. Discovering files quickly doesn't
/// by itself stop them from holding an open handle once discovered; that's controlled separately
/// by `idle_timeout`, which applies regardless of discovery mode.
pub struct FileServer<PP, E: FileSourceInternalEvents>
where
    PP: PathsProvider,
{
    pub paths_provider: PP,
    pub max_read_bytes: usize,
    pub ignore_checkpoints: bool,
    pub read_from: ReadFrom,
    pub ignore_before: Option<DateTime<Utc>>,
    pub max_line_bytes: usize,
    pub line_delimiter: Bytes,
    pub data_dir: PathBuf,
    pub glob_minimum_cooldown: Duration,
    pub fingerprinter: Fingerprinter,
    pub oldest_first: bool,
    pub remove_after: Option<Duration>,
    pub emitter: E,
    pub rotate_wait: Duration,
    /// Controls whether `FileServer` uses OS-level file system event notifications (via the
    /// `notify` crate) to drive discovery/read-wakeups, in addition to the periodic glob
    /// rescan. See [`FileDiscoveryMode`] for details. `FileDiscoveryMode` itself implements
    /// [`Default`] (yielding [`FileDiscoveryMode::PollingOnly`]), so `FileDiscoveryMode::default()`
    /// can be used by callers who don't want to opt into notify-based discovery.
    pub discovery_mode: FileDiscoveryMode,
    /// How often to run the full glob+fingerprint reconciliation pass when
    /// [`FileDiscoveryMode::Notify`] is in use. This exists purely as a correctness backstop
    /// (OS notification queues can silently overflow, and there's a startup TOCTOU window
    /// before the watch is established) so it can be much less frequent than
    /// `glob_minimum_cooldown` was under the old polling-only model. Ignored when
    /// `discovery_mode` is `PollingOnly`, in which case `glob_minimum_cooldown` is used as
    /// before.
    pub reconcile_interval: Duration,
    /// How long an actively-open, EOF'd file must go without new writes before its file handle
    /// is closed and it is moved to the passive "Idle" watching state (still checkpointed, still
    /// polled for new data via cheap `fs::metadata` stats, but no open file descriptor). `None`
    /// disables this behavior entirely, i.e. files are never deactivated -- restoring the
    /// pre-existing, always-open behavior -- both at runtime (the `deactivate()` transition
    /// gated on this field directly) and at startup (`FileWatcher::new`'s fast path for
    /// `ignore_older`-excluded files, gated via `idle_on_startup = self.idle_timeout.is_some()`,
    /// since that path is a separate mechanism from `deactivate()` and would otherwise still
    /// start such files `Idle` regardless of this setting). Applies under both
    /// `FileDiscoveryMode::PollingOnly` and `FileDiscoveryMode::Notify`: notify-based discovery
    /// makes finding files fast, but doesn't by itself stop already-discovered,
    /// `ignore_older`-excluded files from holding a handle open for as long as they exist on
    /// disk -- this option is what does that, addressing the other half of
    /// <https://github.com/vectordotdev/vector/issues/3567>.
    pub idle_timeout: Option<Duration>,
}

/// Controls how `FileServer` discovers new files, renames, and wakes up reads of existing
/// files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileDiscoveryMode {
    /// The original behavior: re-glob and re-fingerprint every matched file every
    /// `glob_minimum_cooldown`. Simple, and works identically on every platform, but expensive
    /// when a very large number of files match the `include` patterns (see
    /// <https://github.com/vectordotdev/vector/issues/3567>), since every matched file is kept
    /// open and re-fingerprinted every cycle regardless of activity.
    #[default]
    PollingOnly,
    /// Event-driven discovery: watch the directories implied by the `include` patterns for
    /// OS-level create/modify/rename/remove notifications (via the `notify` crate) and use
    /// those to trigger discovery/read-wakeups promptly, instead of waiting for the next fixed
    /// poll interval. A full glob+fingerprint reconciliation pass still runs on
    /// `reconcile_interval` as a correctness backstop for dropped/overflowed OS events and the
    /// startup TOCTOU window. If the underlying OS watcher fails to initialize (e.g. platform
    /// resource limits), `FileServer` logs a warning and transparently falls back to
    /// polling-only behavior using `reconcile_interval` as the poll interval.
    Notify,
}

/// `FileServer` as Source
///
/// The 'run' of `FileServer` performs the cooperative scheduling of reads over
/// `FileServer`'s configured files. Much care has been taking to make this
/// scheduling 'fair', meaning busy files do not drown out quiet files or vice
/// versa but there's no one perfect approach. Very fast files _will_ be lost if
/// your system aggressively rolls log files. `FileServer` will keep a file
/// handler open but should your system move so quickly that a file disappears
/// before `FileServer` is able to open it the contents will be lost. This should be a
/// rare occurrence.
///
/// Specific operating systems support evented interfaces that correct this problem; see
/// [`FileDiscoveryMode::Notify`] for `FileServer`'s (opt-in) use of one via the `notify` crate.
impl<PP, E> FileServer<PP, E>
where
    PP: PathsProvider,
    E: FileSourceInternalEvents,
{
    /// Shared across shutdown readers so continuous writes cannot extend draining forever.
    /// With `oldest_first`, this also bounds predecessors without letting newer readers pass them.
    const MAX_SHUTDOWN_READ_BATCHES: usize = 64;

    async fn drain_retired_readers<C>(
        &self,
        readers: &mut ReaderRegistry,
        checkpoints: &CheckpointsView,
        chans: &mut C,
    ) -> Result<(), C::Error>
    where
        C: Sink<Vec<Line>> + Unpin,
    {
        let mut batches_remaining = Self::MAX_SHUTDOWN_READ_BATCHES;
        let mut stop_reading = false;
        for (&file_id, watcher) in readers.shutdown_readers_mut(self.oldest_first) {
            while !watcher.dead() && batches_remaining > 0 && !stop_reading {
                batches_remaining -= 1;
                let mut batch = Vec::new();
                let result =
                    read_watcher_batch(watcher, file_id, &mut batch, self.max_read_bytes, |buf| {
                        self.emitter
                            .emit_file_line_too_long(buf, self.max_line_bytes, buf.len());
                    })
                    .await;
                checkpoints.record_read(
                    watcher.generation(),
                    watcher.get_file_position(),
                    batch.last().map(|line| line.end_offset),
                );
                if !batch.is_empty() {
                    chans.send(batch).await?;
                }
                if let Err(error) = result {
                    self.emitter.emit_file_watch_error(&watcher.path, error);
                    if self.oldest_first {
                        stop_reading = true;
                    }
                    break;
                }
                if watcher.reached_eof() || watcher.is_idle() {
                    break;
                }
            }
            if !stop_reading && (watcher.dead() || watcher.reached_eof()) {
                // Continue the metadata-only pass after the shared read budget is spent. In
                // particular, a later reader already at EOF still needs its generation completed
                // so it can expire normally. Do not flush a buffered partial line without another
                // read: data may have been appended since the last EOF observation, and advancing
                // its acknowledgement could split that record across a restart. Conversely, once
                // an older reader errors under `oldest_first`, do not finish this or any newer
                // generation: that would let a blocked predecessor be bypassed during shutdown.
                checkpoints.finish_reader(watcher.generation(), watcher.get_file_position());
            }
        }
        Ok(())
    }

    /// Read watched files until shutdown, forwarding their lines to the output sink.
    ///
    /// `shutdown_data` stops output; `shutdown_checkpointer` stops the background
    /// checkpoint writer after all acknowledgements have completed.
    ///
    /// # Errors
    /// Returns the output sink's error if sending a batch of lines fails.
    ///
    /// # Panics
    /// Panics if the polling deadline overflows, a file path is not UTF-8,
    /// closing the output sink fails, or the checkpoint writer task fails.
    /// Creating a watcher can also panic as described by [`FileWatcher::new`].
    /// Requires a Tokio runtime with timers enabled.
    // https://github.com/vectordotdev/vector/issues/23659
    #[allow(
        clippy::too_many_lines,
        reason = "Keep the existing polling and shutdown flow together during the lint rollout."
    )]
    pub async fn run<C, S1, S2>(
        mut self,
        mut chans: C,
        mut shutdown_data: S1,
        shutdown_checkpointer: S2,
        mut checkpointer: Checkpointer,
    ) -> Result<Shutdown, <C as Sink<Vec<Line>>>::Error>
    where
        C: Sink<Vec<Line>> + Unpin,
        <C as Sink<Vec<Line>>>::Error: std::error::Error,
        S1: Future + Unpin + Send + 'static,
        S2: Future + Unpin + Send + 'static,
    {
        let mut fp_map = ReaderRegistry::default();

        let mut backoff_cap: usize = 1;
        let mut lines = Vec::new();

        checkpointer.read_checkpoints(self.ignore_before).await;

        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        // If we're using notify-driven discovery, establish the OS-level watch(es) *before*
        // doing the initial glob scan below. This closes (or at least drastically narrows) the
        // classic TOCTOU gap where a file changes between an initial scan and when the watch is
        // actually established: any change that lands in that window will still generate a
        // notify event, which will be sitting in the channel by the time the main loop starts
        // selecting on it, and will trigger a reconciliation pass that picks it up. The
        // alternative order (scan first, then watch) has a real gap in which changes are simply
        // lost until the next backstop reconciliation interval.
        //
        // If notify initialization fails (e.g. platform resource limits like hitting the
        // inotify instance cap), we log and transparently fall back to polling-only behavior
        // using the normal `glob_minimum_cooldown` cadence, rather than failing the whole file
        // source.
        let include_patterns = self.paths_provider.watch_roots();
        let mut notify_discovery = match self.discovery_mode {
            FileDiscoveryMode::Notify if !include_patterns.is_empty() => {
                match NotifyDiscovery::new(&include_patterns, &self.emitter).await {
                    Ok(discovery) => Some(discovery),
                    Err(error) => {
                        warn!(
                            message = "Failed to initialize OS-level file watcher; falling back to periodic polling.",
                            %error,
                        );
                        self.emitter
                            .emit_file_watch_backend_error(&std::io::Error::other(
                                error.to_string(),
                            ));
                        None
                    }
                }
            }
            FileDiscoveryMode::Notify => {
                warn!(
                    message = "Notify-based discovery requested but the configured paths provider does not expose watch roots; falling back to periodic polling.",
                );
                None
            }
            FileDiscoveryMode::PollingOnly => None,
        };

        let mut existing_files = Vec::new();
        for path in self.paths_provider.paths() {
            if let Some(file_id) = self
                .fingerprinter
                .fingerprint_or_emit(&path, &mut known_small_files, &self.emitter)
                .await
            {
                existing_files.push((path, file_id));
            }
        }

        let metadata = join_all(
            existing_files
                .iter()
                .map(|(path, _file_id)| fs::metadata(path)),
        )
        .await;

        let created = metadata.into_iter().map(|m| {
            m.and_then(|m| m.created())
                .map_or_else(|_| Utc::now(), DateTime::<Utc>::from)
        });

        let mut existing_files: Vec<(DateTime<Utc>, PathBuf, FileFingerprint)> = existing_files
            .into_iter()
            .zip(created)
            .map(|((path, file_id), key)| (key, path, file_id))
            .collect();

        existing_files.sort_by_key(|(key, _, _)| *key);

        let checkpoints = checkpointer.view();

        // Selected before any of these files registers a reader: one that shares its fingerprint
        // with another would otherwise start where that reader was opened, not at the checkpoint.
        let selected: Vec<_> = existing_files
            .iter()
            .map(|(_, _, file_id)| checkpoints.get_start(*file_id, !self.ignore_checkpoints))
            .collect();
        for ((_key, path, file_id), start) in existing_files.into_iter().zip(selected) {
            self.watch_new_file(path, file_id, start, &mut fp_map, &checkpoints, true)
                .await;
        }
        self.emit_open_and_idle_counts(&fp_map);

        let mut stats = TimingStats::default();

        // Spawn the checkpoint writer task
        let checkpoint_task_handle = vector_common::spawn_in_current_span(checkpoint_writer(
            checkpointer,
            CHECKPOINT_WRITE_INTERVAL,
            shutdown_checkpointer,
            self.emitter.clone(),
        ));

        // Sleeping after reads keeps CPU down; `backoff_cap` grows exponentially on empty reads up to
        // a fixed limit. Re-globbing and checkpoint writes are deliberately not every iteration.
        //
        // `PollingOnly` re-scans on `glob_minimum_cooldown`. `Notify` re-scans on an OS event or on
        // the much longer `reconcile_interval` backstop (for queue overflow, changes before the watch
        // was established, and paths notify cannot watch). An event runs the *same* reconciliation
        // rather than interpreting notify's payload incrementally, which would risk diverging from
        // logic that is already correct.
        let mut next_glob_time = time::Instant::now();
        // The very first loop iteration always runs a discovery pass regardless of discovery
        // mode: `next_glob_time` was just set to `Instant::now()` above, and `now_time` inside the
        // loop is captured strictly later, so `next_glob_time <= now_time` is unconditionally true
        // on that first check -- no separate "force the first pass" flag is needed. This pass must
        // not be treated as notify-triggered (that would wrongly nudge every watcher's read pacing
        // via an `All`/`Paths` wakeup on startup, and under `PollingOnly` a notify-triggered
        // pass should never happen at all), so `pending_notify_wakeup` starts at `None`.
        let mut pending_notify_wakeup = NotifyWakeup::default();
        // Throttles notify-triggered full reconciliation passes independently of the backstop
        // timer (`next_glob_time`/`discovery_interval`): see `MIN_NOTIFY_DISCOVERY_INTERVAL`'s
        // doc comment for why. Starts at "now" so the very first notify event, whenever it
        // arrives, is handled immediately rather than waiting out this interval from process
        // start for no reason.
        let mut next_notify_discovery_time = time::Instant::now();
        // Keep this separate from the wakeup itself. A truncated candidate set gets a bounded
        // recovery window after the wakeup is consumed; otherwise the next main-loop iteration
        // could reap a watcher before the next reconciliation pass has had a chance to find the
        // omitted rename destination. The deadline is never extended by an ordinary wakeup or by
        // an unrelated watcher that happens to remain unfindable.
        let mut rename_recovery_deadline = None;
        let mut previous_discovery_interval = self.glob_minimum_cooldown;
        loop {
            // A notify watcher with complete coverage can use the long reconciliation backstop.
            // If a root registration failed, keep retrying the full glob pass on the ordinary
            // polling cadence: no event can arrive from that root, so waiting for the long notify
            // backstop can miss a file that is created and removed in between. The same fallback
            // applies while notify is absent or being torn down.
            let notify_covers_everything = notify_discovery
                .as_ref()
                .is_some_and(|discovery| !discovery.has_uncovered_roots());
            let discovery_interval =
                if self.discovery_mode == FileDiscoveryMode::Notify && notify_covers_everything {
                    self.reconcile_interval
                } else {
                    self.glob_minimum_cooldown
                };

            // Glob find files to follow, but not too often. A pending notify wakeup only
            // triggers this early (ahead of `next_glob_time`) once `next_notify_discovery_time`
            // has also elapsed -- see `MIN_NOTIFY_DISCOVERY_INTERVAL`.
            let now_time = time::Instant::now();
            // Raise this as soon as the truncated wakeup is pending, not only after a
            // reconciliation consumes it. Notify throttling can leave a wakeup queued for a few
            // iterations, and the reaping check below must be conservative during that window.
            rename_recovery_deadline = update_rename_recovery_deadline(
                rename_recovery_deadline,
                pending_notify_wakeup.rename_paths_incomplete(),
                now_time,
                discovery_interval,
            );
            let notify_wakeup_ready =
                pending_notify_wakeup.is_pending() && next_notify_discovery_time <= now_time;
            // Coverage can become incomplete during the discovery pass that scheduled the current
            // (long) deadline. Pull it in immediately rather than waiting until the old
            // `reconcile_interval` expires before the fallback polling pass runs.
            next_glob_time = pull_forward_discovery_deadline(
                now_time,
                discovery_interval,
                previous_discovery_interval,
                next_glob_time,
            );
            previous_discovery_interval = discovery_interval;
            // Idle watchers have no open handle and therefore do not get visited by the normal
            // read loop. Do their deadline-only cleanup independently of reconciliation, but let a
            // due discovery pass inspect notify-named files first so a just-arrived write can
            // reactivate an idle watcher instead of being removed at the same instant.
            if self.idle_removal_due(&fp_map)
                && next_glob_time > now_time
                && !pending_notify_wakeup.is_pending()
            {
                self.remove_idle_watchers_due(&mut fp_map, &mut lines).await;
                // `remove_idle_watchers_due` can reactivate a file after its metadata changed.
                // Reuse the same checkpoint handoff as the regular idle-poll path: a replacement
                // inode or truncation must not read new content under the old generation/offset.
                restart_reactivated_watchers(&mut fp_map, &checkpoints);
            }
            if next_glob_time <= now_time || notify_wakeup_ready {
                // Leave the wakeup queued (don't take it) if we're here only because the backstop
                // timer fired while the notify throttle hasn't elapsed yet.
                let backstop_due = next_glob_time <= now_time;
                let woken_by_notify_event = take_discovery_wakeup(
                    &mut pending_notify_wakeup,
                    notify_wakeup_ready,
                    backstop_due,
                );
                if notify_wakeup_ready {
                    next_notify_discovery_time = schedule_after(
                        now_time,
                        MIN_NOTIFY_DISCOVERY_INTERVAL,
                        next_notify_discovery_time,
                    );
                }
                // Only when the backstop itself came due. Pushing it out on every notify pass lets a
                // file that is written to continuously postpone it indefinitely -- and it is the
                // backstop that recovers a creation whose event the backend dropped.
                if backstop_due {
                    next_glob_time = schedule_after(now_time, discovery_interval, next_glob_time);
                }

                if stats.started_at.elapsed() > Duration::from_secs(1) {
                    stats.report();
                }

                if stats.started_at.elapsed() > Duration::from_secs(10) {
                    stats = TimingStats::default();
                }

                let start = time::Instant::now();
                let discovery_outcome = self
                    .discover(
                        &mut fp_map,
                        &mut known_small_files,
                        &checkpoints,
                        notify_discovery.as_mut(),
                        &woken_by_notify_event,
                    )
                    .await;
                if !discovery_outcome.retry_rename_paths.is_empty() {
                    pending_notify_wakeup
                        .add_paths(discovery_outcome.retry_rename_paths.iter().cloned());
                    pending_notify_wakeup
                        .add_rename_candidates(discovery_outcome.retry_rename_paths);
                }
                if !discovery_outcome.keep_notify_discovery {
                    warn!(
                        "Notify-based discovery unavailable; relying on periodic reconciliation only."
                    );
                    // `NotifyDiscovery::drop` hands the watcher to a detached teardown thread, so
                    // this never runs `notify`'s own (possibly blocking/panicking) `Drop` here.
                    notify_discovery = None;
                }
                schedule_full_scan_required(notify_discovery.as_ref(), &mut pending_notify_wakeup);
                stats.record("discovery", start.elapsed());

                let start = time::Instant::now();
                // An event can be pending during the notify throttle while this pass is being
                // run for the ordinary reconciliation timer. Idle rename recovery may use those
                // named paths immediately; unlike active-read nudges, it does not bypass any
                // read pacing and is needed to avoid reaping a cross-directory rotation first.
                let idle_poll_wakeup = if woken_by_notify_event.is_pending() {
                    &woken_by_notify_event
                } else {
                    &pending_notify_wakeup
                };
                self.poll_idle_watchers(&mut fp_map, &mut lines, idle_poll_wakeup)
                    .await;
                // `reactivate` rewinds to zero when the file it reopens turns out to be a
                // replacement or to have been truncated, so the persisted offset belongs to content
                // that is gone. Swept here for the same reason the discovery passes sweep: a restart
                // before the first new line is acknowledged would otherwise resume past its prefix.
                restart_reactivated_watchers(&mut fp_map, &checkpoints);
                stats.record("idle-poll", start.elapsed());
            }

            // Cleanup the known_small_files
            if let Some(grace_period) = self.remove_after {
                // A file can complete without another discovery pass when notify loses its last
                // modification event, so each expired entry is fingerprinted again first: one that
                // now fingerprints leaves the map and is discovered now rather than at the
                // reconciliation backstop.
                let mut completed_small_file = false;
                let mut still_incomplete = HashSet::new();
                for (identity, removal_path) in known_small_files.expired(grace_period) {
                    let outcome = self
                        .fingerprinter
                        .fingerprint_or_emit_detailed(
                            &removal_path,
                            &mut known_small_files,
                            &self.emitter,
                            PrefixWanted::No,
                        )
                        .await;
                    completed_small_file |= outcome.fingerprint().is_some();
                    if outcome.is_incomplete() {
                        still_incomplete.insert((identity, removal_path));
                    }
                }
                if completed_small_file {
                    pending_notify_wakeup.mark_all();
                    next_glob_time = time::Instant::now();
                }

                let mut set = JoinMap::new();

                // Entries are keyed by canonical identity but unlinked by the path the
                // configuration named: removing a symlink's canonical target would delete a file
                // outside the watched path. The identity is the task key so the entry can be
                // dropped once the unlink succeeds.
                //
                // Dropping a stale spelling above can select another one for the same file. That one
                // was not fingerprinted, so it waits for its own check on the next pass.
                for (identity, removal_path) in known_small_files
                    .expired(grace_period)
                    .into_iter()
                    .filter(|entry| still_incomplete.contains(entry))
                {
                    set.spawn(identity, async move { remove_file(&removal_path).await });
                }

                while let Some((identity, result)) = set.join_next().await {
                    // The task is keyed by the map *key* (a canonical identity); the event carries
                    // the path that was actually unlinked, which is what the user configured.
                    match result.map_err(std::io::Error::other).flatten() {
                        Ok(()) => {
                            if let Some(removal_path) = known_small_files
                                .removal_path(&identity)
                                .map(Path::to_path_buf)
                            {
                                known_small_files.remove(&identity, &removal_path);
                                self.emitter.emit_file_deleted(&removal_path);
                            }
                        }
                        Err(err) => {
                            let path = known_small_files
                                .removal_path(&identity)
                                .map_or_else(|| identity.clone(), Path::to_path_buf);
                            // A gone spelling must not be chosen again (see `forget_missing_spelling`).
                            if err.kind() == std::io::ErrorKind::NotFound {
                                known_small_files.forget_missing_spelling(&identity, &path);
                            }
                            self.emitter.emit_file_delete_error(&path, err);
                        }
                    }
                }
            }

            // Collect lines by polling files.
            let mut global_bytes_read: usize = 0;
            let mut maxed_out_reading_single_file = false;
            for (&file_id, watcher) in fp_map.reading_mut() {
                if !watcher.retired && !watcher.should_read() {
                    continue;
                }

                let start = time::Instant::now();
                let first_line = lines.len();
                let start_position = watcher.get_file_position();
                if let Err(error) =
                    read_watcher_batch(watcher, file_id, &mut lines, self.max_read_bytes, |buf| {
                        self.emitter
                            .emit_file_line_too_long(buf, self.max_line_bytes, buf.len());
                    })
                    .await
                {
                    self.emitter.emit_file_watch_error(&watcher.path, error);
                }
                let payload_bytes = lines[first_line..]
                    .iter()
                    .map(|line| line.text.len())
                    .sum::<usize>();
                stats.record_bytes(payload_bytes);
                let bytes_read =
                    usize::try_from(watcher.get_file_position().saturating_sub(start_position))
                        .unwrap_or(usize::MAX);
                maxed_out_reading_single_file |= bytes_read > self.max_read_bytes;
                stats.record("reading", start.elapsed());
                checkpoints.record_read(
                    watcher.generation(),
                    watcher.get_file_position(),
                    lines[first_line..].last().map(|line| line.end_offset),
                );

                if watcher.retired && watcher.dead() {
                    checkpoints.finish_reader(watcher.generation(), watcher.get_file_position());
                }

                if bytes_read > 0 {
                    global_bytes_read = global_bytes_read.saturating_add(bytes_read);
                } else if !watcher.retired {
                    // Should the file be removed
                    if let Some(grace_period) = self.remove_after
                        && watcher.last_read_success().elapsed() >= grace_period
                    {
                        if watcher.removal_is_authorized() {
                            // Try to remove
                            match remove_file(&watcher.path).await {
                                Ok(()) => {
                                    self.emitter.emit_file_deleted(&watcher.path);
                                    salvage_final_partial_line(watcher, file_id, &mut lines);
                                    watcher.set_dead();
                                }
                                Err(error) => {
                                    // We will try again after some time.
                                    self.emitter.emit_file_delete_error(&watcher.path, error);
                                }
                            }
                        } else {
                            salvage_final_partial_line(watcher, file_id, &mut lines);
                            watcher.set_dead();
                        }
                    }

                    // Quiet past `idle_timeout` after EOF: close the handle and move to `Idle`,
                    // keeping the checkpoint and polling cheaply via `fs::metadata` instead.
                    // Runtime half of the #3567 fix; `reactivate` (see `SkipPrefixReader`)
                    // handles resuming gzip files correctly too.
                    if !watcher.dead()
                        && let Some(idle_timeout) = self.idle_timeout
                        && watcher.reached_eof()
                        && watcher.idle_for().is_some_and(|idle| idle >= idle_timeout)
                    {
                        watcher.deactivate().await;
                    }
                }

                // Do not move on to newer files if we are behind on an older file
                if self.oldest_first && maxed_out_reading_single_file {
                    break;
                }
            }

            for (&file_id, watcher) in &mut fp_map {
                if watcher.file_findable() {
                    continue;
                }
                // See `should_reap_unfindable_watcher`'s doc comment for why `Idle` and `Active`
                // watchers need different grace periods here.
                if should_reap_unfindable_watcher(
                    watcher.is_idle(),
                    watcher.path_is_outside_glob(),
                    watcher.unfindable_for(),
                    discovery_interval,
                    self.rotate_wait,
                    rename_recovery_deadline
                        .is_some_and(|deadline| deadline > time::Instant::now()),
                ) {
                    salvage_final_partial_line(watcher, file_id, &mut lines);
                    watcher.set_dead();
                }
            }

            // A FileWatcher is dead when the underlying file has disappeared.
            // If the FileWatcher is dead we don't retain it; it will be deallocated.
            checkpoints.record_emitted(lines.iter().map(|line| (line.generation, line.end_offset)));
            // Report every dead reader (displaced inodes included) before dropping it:
            // `get_unwatch_info` is async, so it cannot run inside `retain`.
            let mut unwatched = Vec::new();
            for watcher in fp_map.all_values() {
                if watcher.dead() {
                    unwatched.push(watcher.get_unwatch_info().await);
                }
            }
            for unwatch_info in unwatched {
                self.emitter.emit_file_unwatched(
                    &unwatch_info.path,
                    unwatch_info.reached_eof,
                    unwatch_info.bytes_unread,
                );
            }
            fp_map.retain(|_file_id, watcher| {
                if watcher.dead() {
                    checkpoints.finish_reader(watcher.generation(), watcher.get_file_position());
                    false
                } else {
                    true
                }
            });
            self.emit_open_and_idle_counts(&fp_map);

            let start = time::Instant::now();
            let to_send = std::mem::take(&mut lines);

            let result = chans.send(to_send).await;
            match result {
                Ok(()) => {}
                Err(error) => {
                    error!(message = "Output channel closed.", %error);
                    return Err(error);
                }
            }
            stats.record("sending", start.elapsed());

            let start = time::Instant::now();
            // When no lines have been read we kick the backup_cap up by twice,
            // limited by the hard-coded cap. Else, we set the backup_cap to its
            // minimum on the assumption that next time through there will be
            // more lines to read promptly.
            backoff_cap = if global_bytes_read == 0 {
                cmp::min(2_048, backoff_cap.saturating_mul(2))
            } else {
                1
            };
            let backoff = backoff_cap.saturating_sub(global_bytes_read);

            // This works only if run inside tokio context since we are using
            // tokio's Timer. Outside of such context, this will panic on the first
            // call. Also since we are using block_on here and in the above code,
            // this should be run in its own thread. `spawn_blocking` fulfills
            // all of these requirements.

            // Capped at `next_notify_discovery_time` when a notify wakeup is already pending:
            // otherwise, once `backoff_cap` has grown large from a quiet spell, a pending wakeup
            // with no further events to cut the sleep short (see the `tokio::select!` below) would
            // wait out the full backoff instead of the much shorter `MIN_NOTIFY_DISCOVERY_INTERVAL`
            // throttle it's actually waiting on. Uses a fresh `Instant::now()`, not the `now_time`
            // captured at the top of the loop: `discover`/reading files/sending downstream can
            // take a while, and computing the remaining time against a stale timestamp would
            // overstate it, adding back some of the latency this cap exists to remove.

            let mut sleep_duration = file_read_sleep_duration(
                backoff,
                pending_notify_wakeup.is_pending(),
                next_notify_discovery_time,
                time::Instant::now(),
            );
            // A notify-only source may otherwise sleep until its much later reconciliation
            // backstop after an idle watcher becomes eligible for removal. Capping the existing
            // backoff sleep is enough to wake the loop; the deadline-only pass above performs the
            // removal without stat-ing every idle file.
            if !pending_notify_wakeup.is_pending()
                && let Some(idle_removal_delay) = self.next_idle_removal_delay(&fp_map)
            {
                sleep_duration = sleep_duration.min(idle_removal_delay);
            }
            let sleep_fut = async move {
                if !sleep_duration.is_zero() {
                    sleep(sleep_duration).await;
                }
            };
            futures::pin_mut!(sleep_fut);

            // When notify-based discovery is active, race the backoff sleep against both
            // shutdown and the notify event channel, so a filesystem event can cut the sleep
            // short and trigger a prompt reconciliation pass instead of waiting out the (small,
            // but nonzero) backoff. `shutdown_data: S1: Future + Unpin` so it's safe to poll by
            // mutable reference across loop iterations without re-pinning.
            if let Some(discovery) = notify_discovery.as_mut() {
                let mut shutdown = false;
                // Set when notify-based discovery must be disabled: either the channel closed
                // (the watcher task/thread went away, e.g. panicked) or a backend error left the
                // watcher unrebuildable. Either way we fall back to periodic reconciliation only,
                // not treating it as fatal to the file source.
                let mut disable_notify = false;
                tokio::select! {
                    biased;
                    _ = &mut shutdown_data => {
                        shutdown = true;
                    }
                    msg = discovery.recv() => {
                        let channel_closed = msg.is_none();
                        disable_notify = channel_closed
                            || !self
                                .handle_notify_message(msg, discovery, &mut pending_notify_wakeup)
                                .await;
                        // Briefly drain/debounce further events so a burst of writes collapses
                        // into a single reconciliation pass. Each drained message still goes
                        // through the same handling as the message above (not just discarded):
                        // a `BackendError`/`Overflow` arriving inside this window must still
                        // trigger `forget_watches`/overflow telemetry, or those effects would be
                        // silently dropped whenever they happen to land within
                        // `NOTIFY_EVENT_DEBOUNCE` of another event, which -- for a backend error
                        // specifically -- would leave `forget_watches` never called and the lost
                        // watch registration never re-established.
                        if !disable_notify {
                            let drain_result = tokio::time::timeout(NOTIFY_EVENT_DEBOUNCE, async {
                                loop {
                                    let msg = discovery.recv().await;
                                    let is_none = msg.is_none();
                                    if is_none
                                        || !self
                                            .handle_notify_message(
                                                msg,
                                                discovery,
                                                &mut pending_notify_wakeup,
                                            )
                                            .await
                                    {
                                        return true;
                                    }
                                }
                            })
                            .await;
                            // A timeout just means the debounce window elapsed while events were
                            // still arriving, which is the expected/common case; the drain loop
                            // otherwise returns `true` on either a closed channel or a failed
                            // watcher rebuild.
                            disable_notify = drain_result.unwrap_or(false);
                        }
                        pending_notify_wakeup.retry_canonical_paths().await;
                    }
                    () = &mut sleep_fut => {}
                }
                if disable_notify {
                    warn!(
                        "Notify-based discovery unavailable; relying on periodic reconciliation only."
                    );
                    notify_discovery = None;
                }
                stats.record("sleeping", start.elapsed());
                if shutdown {
                    self.drain_retired_readers(&mut fp_map, &checkpoints, &mut chans)
                        .await?;
                    chans
                        .close()
                        .await
                        .expect("error closing file_server data channel.");
                    let checkpointer = checkpoint_task_handle
                        .await
                        .expect("checkpoint task has panicked");
                    if let Err(error) = checkpointer.write_checkpoints().await {
                        error!(?error, "Error writing checkpoints before shutdown");
                    }
                    return Ok(Shutdown);
                }
                continue;
            }

            match select(shutdown_data, sleep_fut).await {
                Either::Left((_shutdown_token, _)) => {
                    self.drain_retired_readers(&mut fp_map, &checkpoints, &mut chans)
                        .await?;
                    chans
                        .close()
                        .await
                        .expect("error closing file_server data channel.");
                    let checkpointer = checkpoint_task_handle
                        .await
                        .expect("checkpoint task has panicked");
                    if let Err(error) = checkpointer.write_checkpoints().await {
                        error!(?error, "Error writing checkpoints before shutdown");
                    }
                    return Ok(Shutdown);
                    // _shutdown_token is dropped here, after checkpoints are written,
                    // which signals shutdown_done to the caller.
                }
                Either::Right(((), future)) => shutdown_data = future,
            }
            stats.record("sleeping", start.elapsed());
        }
    }

    /// Handle a single message received from `discovery`, both for the initial message that woke
    /// up the `tokio::select!` in `run` and for each message drained from the channel during the
    /// subsequent debounce window. `None` (the channel having closed) is intentionally not
    /// matched here: the caller is responsible for detecting that (it needs to stop the drain
    /// loop and fall back off notify entirely), whereas every other variant is handled
    /// identically regardless of whether it arrived as the "woke us up" message or as one drained
    /// during debounce -- in particular, a `BackendError`'s `forget_watches()` call and an
    /// `Overflow`'s telemetry must fire even when they land inside the debounce window, not just
    /// on the message that started it.
    /// Returns `false` if notify-based discovery must be disabled entirely (the watcher failed to
    /// rebuild after a backend error), `true` otherwise.
    #[must_use]
    async fn handle_notify_message(
        &self,
        msg: Option<NotifyMessage>,
        discovery: &mut NotifyDiscovery,
        pending_notify_wakeup: &mut NotifyWakeup,
    ) -> bool {
        match msg {
            Some(NotifyMessage::PathsChanged(paths)) => {
                trace!(message = "Received file change notification.", ?paths);
                // Named paths only: `discover`'s per-watcher nudge (`FileWatcher::mark_ready_to_read`)
                // should only touch watchers this event actually concerns, not every tracked file --
                // see `NotifyWakeup`'s docs for why nudging everything on every event doesn't scale.
                pending_notify_wakeup.add_paths(paths);
            }
            Some(NotifyMessage::PathsCreated(paths)) => {
                trace!(message = "Received file creation notification.", ?paths);
                pending_notify_wakeup.add_created_paths(paths);
            }
            Some(NotifyMessage::PathsRemoved(paths)) => {
                trace!(message = "Received file removal notification.", ?paths);
                // A removal or rename of a registered root can leave the backend watch attached
                // to the old inode (Linux/inotify keeps it attached after a directory rename).
                // Rebuild the whole watcher immediately so the old registration is detached
                // before a recreated path is installed; bookkeeping-only invalidation would keep
                // accumulating watches on renamed roots.
                let teardown_failed = paths.iter().any(|path| discovery.is_watched_dir(path))
                    && !discovery.forget_watches();
                // Record the paths *before* reporting the failure: returning early dropped them, so
                // the caller disabled notify with no pending wakeup and waited out
                // `reconcile_interval` (300s by default) -- long enough to miss a recreated or
                // rotated file entirely. A coarse wakeup is the right shape here, since a failed
                // rebuild means the registrations are gone and nothing else will name those paths.
                if teardown_failed {
                    pending_notify_wakeup.mark_all();
                    return false;
                }
                pending_notify_wakeup.add_removed_paths(paths);
            }
            Some(NotifyMessage::Overflow) => {
                self.emitter.emit_file_watch_events_overflowed();
                // No specific paths are known to have changed; treat every tracked watcher as
                // possibly needing a nudge, same as the pre-existing coarse behavior.
                pending_notify_wakeup.mark_all();
                // An overflow means some events were dropped -- possibly including a
                // `PathsRemoved` for a watched directory, which (e.g. on Linux/inotify) can
                // invalidate the OS-level watch on that inode. Since we can't tell which events
                // were lost, rebuild the watcher from scratch, same as on a `BackendError` below.
                if !discovery.forget_watches() {
                    return false;
                }
            }
            Some(NotifyMessage::BackendError(error)) => {
                self.emitter
                    .emit_file_watch_backend_error(&std::io::Error::other(error));
                // A backend error can mean the watcher silently dropped a watch (e.g. a watched
                // directory was removed and recreated). Rebuild the watcher and its bookkeeping
                // from scratch so the upcoming reconciliation pass's `resync_watches` call
                // re-`watch`es everything, rather than trusting stale registrations. See
                // `NotifyDiscovery::forget_watches` for why a full rebuild is necessary here.
                if !discovery.forget_watches() {
                    return false;
                }
                // No specific paths are known to have changed here either.
                pending_notify_wakeup.mark_all();
            }
            None => {}
        }
        pending_notify_wakeup.resolve_canonical_paths().await;
        true
    }

    /// Perform a full glob+fingerprint reconciliation pass: re-glob the configured `include`
    /// patterns and detect new files, renames (a known fingerprint appearing at a new path), and
    /// duplicate-fingerprint conflicts (picking the most recently modified file).
    ///
    /// Runs on a fixed interval (`glob_minimum_cooldown`, or `reconcile_interval` as the `Notify`
    /// backstop) and for events that may create, remove, or rename. A plain modification takes the
    /// targeted path instead, so sustained writes to one file do not rescan every matched file.
    ///
    /// `notify_wakeup` says whether a real filesystem event triggered this pass. Only a watcher it
    /// names -- or an `All` wakeup -- gets nudged past its read-pacing timers: the periodic timer
    /// alone is no evidence that a given file changed, and nudging every watcher regardless cost an
    /// O(N) sweep per event under a large `include`. Matching also compares canonical paths, so a
    /// symlink alias keeps the low-latency nudge; canonicalization happens once per event path.
    /// Discovery opens and registers readers but never emits their contents.
    #[allow(
        clippy::too_many_lines,
        reason = "Discovery keeps rename, rotation and rewrite handling in one pass."
    )]
    #[must_use]
    async fn discover(
        &mut self,
        fp_map: &mut ReaderRegistry,
        known_small_files: &mut file_source_common::KnownSmallFiles,
        checkpoints: &CheckpointsView,
        notify_discovery: Option<&mut NotifyDiscovery>,
        notify_wakeup: &NotifyWakeup,
    ) -> DiscoveryOutcome {
        // Defensive resync: cheap to call, and covers the (rare) case where the set of
        // directories implied by `include` patterns needs to change -- e.g. a literal include
        // path's directory didn't exist at startup and now does, or the `PathsProvider`
        // implementation's `watch_roots()` otherwise changes over time. New files created
        // *inside* an already-recursively-watched directory tree don't need this: the OS
        // backend (inotify/FSEvents/ReadDirectoryChangesW) follows new subdirectories on its
        // own once a recursive watch is established on their ancestor.
        let mut keep_notify_discovery = true;
        let mut full_scan_required = false;
        let mut notify_discovery = notify_discovery;
        if let Some(discovery) = notify_discovery.as_deref_mut() {
            keep_notify_discovery = discovery
                .resync_watches(&self.paths_provider.watch_roots(), &self.emitter)
                .await;
            // A sticky overflow/backend-error flag is consumed inside `resync_watches`, and it is
            // raised exactly when the channel was too full to carry even the coarse `Overflow`
            // substitute. The pending wakeup can therefore still be a narrow `Paths` set while an
            // unrelated creation event was dropped, so the targeted pass below must be skipped:
            // only the glob pass can find a file nothing named.
            // A failed resync leaves at least one configured root without an event source. Do a
            // full pass now while the existing watcher is still available, then let the main loop
            // fall back to periodic reconciliation rather than waiting for a notify event that can
            // never arrive from that root.
            let resync_full_scan_required = discovery.take_full_scan_required();
            full_scan_required = !keep_notify_discovery || resync_full_scan_required;
        }

        // A plain modification event names the only paths that need to be fingerprinted. Create,
        // remove, and rename events retain `rename_paths` and use the full pass below, as do the
        // periodic backstop and coarse overflow/backend-error wakeups.
        if let Some(paths) = notify_wakeup
            .targeted_change_paths()
            .filter(|_| !full_scan_required)
            && self
                .discover_changed_paths(paths, fp_map, known_small_files, checkpoints)
                .await
        {
            // Every named path belonged to a tracked file. Otherwise fall through to the full pass:
            // an unaccounted path may be a new file the `include` globs cover, and only the glob
            // pass can decide that -- waiting for the backstop would leave it unread.
            return DiscoveryOutcome {
                keep_notify_discovery,
                retry_rename_paths: HashSet::new(),
            };
        }

        for (_file_id, watcher) in &mut *fp_map {
            // Do not start the unfindable grace period until the full glob/fingerprint pass has
            // completed. A slow scan must not consume the watcher's grace period before absence
            // has actually been established.
            watcher.prepare_for_discovery();
        }

        // Computed once per pass (not once per file) and only when there's actually a pending
        // notify wakeup to compare against -- the common case, a backstop-timer-only pass with
        // `NotifyWakeup::None`, skips this (and every `.names()` call below) entirely, since
        // `None` never matches regardless of what `path` is compared against.
        let cwd_for_notify_comparison = notify_wakeup
            .is_pending()
            .then(|| std::env::current_dir().ok())
            .flatten();

        let mut tracked_path_index = TrackedPathIndex::default();
        let mut rename_identity_cache = RenameIdentityCache {
            event_paths: notify_wakeup.named_paths().cloned(),
            #[cfg(test)]
            event_identity_scans: notify_wakeup.event_identity_scans.clone(),
            #[cfg(test)]
            tree_identity_scans: notify_wakeup.rename_tree_identity_scans.clone(),
            #[cfg(test)]
            rename_lookup_started: notify_wakeup.rename_lookup_started.clone(),
            #[cfg(test)]
            rename_lookup_gate: notify_wakeup.rename_lookup_gate.clone(),
            ..RenameIdentityCache::default()
        };
        let prefix_wanted = if fp_map.values().any(FileWatcher::rewind_pending) {
            PrefixWanted::Yes
        } else {
            PrefixWanted::No
        };
        let mut matched_file_symlink_targets = HashSet::new();
        let mut matches_uncovered = notify_discovery.is_some()
            && matches_directory_symlink(&self.paths_provider.watch_roots());
        let mut retired_identity_index = RetiredIdentityIndex::default();
        for path in self.paths_provider.paths() {
            if notify_discovery.is_some() {
                match file_symlink_targets(&path).await {
                    Ok(targets) => matched_file_symlink_targets.extend(targets),
                    Err(_) => matches_uncovered = true,
                }
            }
            let has_retired_identities = fp_map.has_retired_identities();
            let (outcome, fingerprint_identity) = if has_retired_identities {
                self.fingerprinter
                    .fingerprint_or_emit_detailed_with_identity(
                        &path,
                        known_small_files,
                        &self.emitter,
                        prefix_wanted,
                    )
                    .await
            } else {
                (
                    self.fingerprinter
                        .fingerprint_or_emit_detailed(
                            &path,
                            known_small_files,
                            &self.emitter,
                            prefix_wanted,
                        )
                        .await,
                    None,
                )
            };
            let rewrite_suspected = outcome.is_incomplete();
            let path_absent = outcome.is_absent();
            // An archive can appear in the glob while its opened inode is still being drained.
            // It already has a reader, even though that reader no longer owns a discovery key.
            // Reuse the identity from this pass's fingerprint descriptor; fall back to opening the
            // path only if the platform could not provide that identity. The index is updated
            // during this pass as rotations retire more readers, including same-fingerprint ones.
            let retired_reader = if has_retired_identities {
                let identity = match fingerprint_identity {
                    Some(identity) => Some(identity),
                    None => crate::file_watcher::path_identity(&path).await,
                };
                identity.and_then(|identity| {
                    retired_identity_index
                        .find(fp_map, identity)
                        .map(|reader_id| (reader_id, identity))
                })
            } else {
                None
            };
            if let Some((reader_id, identity)) = retired_reader {
                let Some(watcher) = fp_map.get_by_id_mut(reader_id) else {
                    warn!(
                        message = "Retired reader disappeared before its archive path could be reconciled.",
                        reader_id = ?reader_id,
                        path = ?path,
                    );
                    continue;
                };
                if watcher.identity() != Some(identity) {
                    continue;
                }
                if let Err(error) = watcher
                    .reactivate_at_path_if_same_identity(path.clone(), identity)
                    .await
                {
                    self.emitter.emit_file_watch_error(&path, error);
                    continue;
                }

                let generation = watcher.generation();
                let needs_fingerprint = checkpoints.reader_needs_fingerprint(generation);
                let mut reader_restarted = watcher.take_reader_restarted();
                // Appending never changes a complete fingerprint, so another one, or none, means
                // the file was rewritten even though it neither shrank nor changed format.
                let rewritten = !reader_restarted
                    && (rewrite_suspected || outcome.fingerprint().is_some())
                    && checkpoints
                        .reader_fingerprint(generation)
                        .is_some_and(|bound| outcome.fingerprint() != Some(bound));
                let fingerprint_verified = (reader_restarted || needs_fingerprint || rewritten)
                    && self
                        .fingerprinter
                        .fingerprint_matches_identity(&path, outcome.fingerprint(), identity)
                        .await;
                let matching_fingerprint = outcome.fingerprint().filter(|_| fingerprint_verified);
                if rewritten {
                    if !fingerprint_verified {
                        // The file changed again since it was fingerprinted; the next pass retries.
                        continue;
                    }
                    if let Err(error) = watcher
                        .reconcile_rewrite(!rewrite_suspected, outcome.partial_prefix())
                        .await
                    {
                        self.emitter.emit_file_watch_error(&path, error);
                        continue;
                    }
                    reader_restarted = watcher.take_reader_restarted();
                }
                if reader_restarted {
                    // Retired readers are excluded from the end-of-discovery checkpoint sweep.
                    // If the file was truncated, rewritten or changed format, reset it here
                    // before the ordinary read loop emits data from the new position. If this pass
                    // cannot verify the new fingerprint, keep the generation unkeyed so a later
                    // complete fingerprint can bind it instead of reviving the stale key.
                    restart_watcher_checkpoint_with_fingerprint(
                        watcher,
                        checkpoints,
                        matching_fingerprint,
                    );
                } else if let Some(fingerprint) = matching_fingerprint {
                    checkpoints.bind_reader(generation, fingerprint);
                }
                if !checkpoints.reader_needs_fingerprint(watcher.generation())
                    && self.paths_provider.is_included(&path) == Some(true)
                {
                    fp_map.restore_retired(reader_id, matching_fingerprint);
                }
                continue;
            }
            let canonical_candidate = fs::canonicalize(&path).await.ok();
            let mut existing_key = tracked_path_index.key_for_path(
                fp_map,
                &path,
                canonical_candidate.as_deref(),
                cwd_for_notify_comparison.as_deref(),
            );
            if existing_key.is_none()
                && let Some(key) = outcome.fingerprint()
                && let Some(watcher) = fp_map.get(&key)
                && !watcher.candidate_has_tracked_identity(path.clone()).await
            {
                // Preserve the newest-file policy for genuinely colliding fingerprints, but
                // never discard the previously selected file's opened reader when switching.
                let needs_fingerprint = checkpoints.reader_needs_fingerprint(watcher.generation());
                let previous_path = watcher.path.clone();
                let previous = fs::metadata(previous_path)
                    .await
                    .and_then(|metadata| metadata.modified());
                let candidate = fs::metadata(&path)
                    .await
                    .and_then(|metadata| metadata.modified());
                if previous.is_err() || previous.ok() < candidate.ok() {
                    if needs_fingerprint {
                        // Keep the current reader active under its inode key so the archive can
                        // resume from the generation that still owns this fingerprint.
                        let Some((device, inode)) =
                            fp_map.get(&key).and_then(FileWatcher::identity)
                        else {
                            continue;
                        };
                        let identity_key = FileFingerprint::DevInode(device, inode);
                        if !fp_map.rekey(key, identity_key) {
                            continue;
                        }
                        tracked_path_index.rekeyed(key, identity_key);
                    } else {
                        existing_key = Some(key);
                    }
                } else {
                    continue;
                }
            }
            if !path_absent
                && (outcome.fingerprint().is_some() || rewrite_suspected)
                && let Some(old_key) = existing_key
            {
                let checkpointed_gzip_was_skipped = fp_map
                    .get(&old_key)
                    .is_some_and(FileWatcher::gzip_read_skipped);
                let watcher = fp_map.get_mut(&old_key).expect("indexed path exists");
                let original_inode_still_at_reader_path = watcher.path != path
                    && !watcher.path_was_relocated_from(
                        &path,
                        canonical_candidate.as_deref(),
                        cwd_for_notify_comparison.as_deref(),
                    )
                    && watcher
                        .candidate_has_tracked_identity(watcher.path.clone())
                        .await;
                let copied_fingerprint =
                    original_inode_still_at_reader_path && outcome.fingerprint() == Some(old_key);
                let saved_position = if copied_fingerprint {
                    checkpoints.get_reader_position(watcher.generation())
                } else {
                    None
                };
                let copy_handoff = saved_position.is_some();
                let read_from = saved_position.map_or(ReadFrom::Beginning, |position| {
                    ReadFrom::Checkpoint(position.min(watcher.emitted_position))
                });
                if !watcher.candidate_has_tracked_identity(path.clone()).await {
                    let new_key = outcome.fingerprint().unwrap_or(old_key);
                    if new_key != old_key && fp_map.contains_key(&new_key) {
                        continue;
                    }
                    let replacement = if copy_handoff {
                        if checkpointed_gzip_was_skipped {
                            FileWatcher::new(
                                path.clone(),
                                read_from,
                                None,
                                self.max_line_bytes,
                                self.line_delimiter.clone(),
                                false,
                            )
                            .await
                        } else {
                            FileWatcher::new_for_copy_handoff(
                                path.clone(),
                                read_from,
                                self.max_line_bytes,
                                self.line_delimiter.clone(),
                            )
                            .await
                        }
                    } else {
                        FileWatcher::new(
                            path.clone(),
                            read_from,
                            None,
                            self.max_line_bytes,
                            self.line_delimiter.clone(),
                            false,
                        )
                        .await
                    };
                    match replacement {
                        Ok(mut replacement) => {
                            let Some(identity) = replacement.identity() else {
                                continue;
                            };
                            if !self
                                .fingerprinter
                                .fingerprint_matches_identity(
                                    &path,
                                    outcome.fingerprint(),
                                    identity,
                                )
                                .await
                            {
                                // Another rotation raced with opening the replacement. Keep the
                                // old reader; retry rather than checkpointing this inode under a
                                // fingerprint sampled from a different one.
                                continue;
                            }
                            if rewrite_suspected {
                                if let Err(error) = replacement
                                    .reconcile_rewrite(false, outcome.partial_prefix())
                                    .await
                                {
                                    self.emitter.emit_file_watch_error(&path, error);
                                    continue;
                                }
                                replacement.take_reader_restarted();
                            }

                            let old_reader_is_idle =
                                fp_map.get(&old_key).is_some_and(FileWatcher::is_idle);
                            let rename_lookup = if old_reader_is_idle && !copy_handoff {
                                let root = fp_map
                                    .get(&old_key)
                                    .and_then(FileWatcher::rename_search_root);
                                if let Some(root) = root {
                                    let search = fp_map.get(&old_key).map(|watcher| {
                                        rename_identity_cache.find_renamed_path(watcher, &root)
                                    });
                                    match search {
                                        Some(search) => search.await,
                                        None => RenamePathLookup::Missing,
                                    }
                                } else {
                                    RenamePathLookup::Missing
                                }
                            } else {
                                RenamePathLookup::Missing
                            };
                            let relocated_old_path = match rename_lookup {
                                RenamePathLookup::Found(path) => Some(path),
                                RenamePathLookup::Missing => None,
                                RenamePathLookup::Deferred => {
                                    let first_defer = fp_map
                                        .get_mut(&old_key)
                                        .is_some_and(FileWatcher::defer_rename_recovery_once);
                                    if first_defer {
                                        rename_identity_cache.retain_event_paths_for_retry();
                                        continue;
                                    }
                                    None
                                }
                            };
                            if let Some(relocated_old_path) = relocated_old_path
                                && self.paths_provider.is_included(&relocated_old_path)
                                    == Some(false)
                            {
                                let old_identity =
                                    fp_map.get(&old_key).and_then(FileWatcher::identity);
                                let updated = match (fp_map.get_mut(&old_key), old_identity) {
                                    (Some(watcher), Some(identity)) => {
                                        watcher
                                            .reactivate_at_path_if_same_identity(
                                                relocated_old_path,
                                                identity,
                                            )
                                            .await
                                    }
                                    _ => continue,
                                };
                                if let Err(error) = updated {
                                    self.emitter.emit_file_watch_error(&path, error);
                                } else {
                                    let old =
                                        fp_map.get_mut(&old_key).expect("relocated reader exists");
                                    old.mark_path_outside_glob();
                                    replacement.mark_found();
                                    checkpoints.replace_reader(
                                        ReaderCheckpoint {
                                            fingerprint: old_key,
                                            generation: old.generation(),
                                            position: old.get_file_position(),
                                        },
                                        outcome.fingerprint(),
                                        replacement.generation(),
                                        old.emitted_position,
                                    );
                                    if new_key == old_key {
                                        retired_identity_index.retire(fp_map, old_key);
                                    }
                                    fp_map.insert(new_key, replacement);
                                    if new_key == old_key {
                                        tracked_path_index.replaced(
                                            old_key,
                                            new_key,
                                            fp_map.get(&new_key).expect("replacement was inserted"),
                                            cwd_for_notify_comparison.as_deref(),
                                        );
                                    } else {
                                        tracked_path_index.path_updated(
                                            old_key,
                                            fp_map.get(&old_key).expect("relocated reader exists"),
                                            cwd_for_notify_comparison.as_deref(),
                                        );
                                        tracked_path_index.inserted(
                                            new_key,
                                            fp_map.get(&new_key).expect("replacement was inserted"),
                                            cwd_for_notify_comparison.as_deref(),
                                        );
                                    }
                                    continue;
                                }
                            }

                            let old_path = fp_map.get(&old_key).map(|watcher| watcher.path.clone());
                            if old_reader_is_idle
                                && let Some(old_path) = old_path
                                && self.paths_provider.is_included(&old_path) == Some(true)
                            {
                                let identity = fp_map.get(&old_key).and_then(FileWatcher::identity);
                                let identity_check = fp_map.get(&old_key).map(|watcher| {
                                    watcher.candidate_has_tracked_identity(old_path.clone())
                                });
                                let path_has_identity = match identity_check {
                                    Some(check) => check.await,
                                    None => false,
                                };
                                if path_has_identity && let Some(identity) = identity {
                                    let result = fp_map
                                        .get_mut(&old_key)
                                        .expect("replacement owner exists")
                                        .reactivate_at_path_if_same_identity(
                                            old_path.clone(),
                                            identity,
                                        )
                                        .await;
                                    if let Err(error) = result {
                                        self.emitter.emit_file_watch_error(&old_path, error);
                                        continue;
                                    }
                                }
                            }

                            let old = fp_map.get_mut(&old_key).expect("replacement owner exists");
                            checkpoints.replace_reader_at_position(
                                ReaderCheckpoint {
                                    fingerprint: old_key,
                                    generation: old.generation(),
                                    position: old.get_file_position(),
                                },
                                outcome.fingerprint(),
                                replacement.generation(),
                                replacement.get_file_position(),
                                old.emitted_position,
                            );
                            checkpoints.set_reader_gzip_read_skipped(
                                replacement.generation(),
                                replacement.gzip_read_skipped(),
                            );
                            replacement.mark_found();
                            if copy_handoff {
                                checkpoints
                                    .finish_reader(old.generation(), old.get_file_position());
                                checkpoints.supersede_reader(old.generation());
                                checkpoints
                                    .resume_reader(old.generation(), replacement.generation());
                            } else {
                                retired_identity_index.retire(fp_map, old_key);
                            }
                            fp_map.insert(new_key, replacement);
                            tracked_path_index.replaced(
                                old_key,
                                new_key,
                                fp_map.get(&new_key).expect("replacement was inserted"),
                                cwd_for_notify_comparison.as_deref(),
                            );
                        }
                        Err(error) => self.emitter.emit_file_watch_error(&path, error),
                    }
                    continue;
                }
            }
            if let Some(file_id) = outcome.fingerprint() {
                if let Some(watcher) = fp_map.get_mut(&file_id) {
                    // file fingerprint matches a watched file
                    let was_found_this_cycle = watcher.file_findable();
                    if watcher.path == path {
                        // A same-path replacement is invisible to the fingerprint key when the
                        // replacement repeats the old first line. Verify the candidate identity
                        // before declaring this watcher refreshed; otherwise `update_path` would
                        // drop the old descriptor and its unread tail.
                        if !watcher.candidate_has_tracked_identity(path.clone()).await {
                            // It rotated again after the open/identity check above. Retry discovery
                            // without discarding the descriptor we have already registered.
                            continue;
                        }
                        if watcher.is_active() {
                            let check = watcher.shrank_below_reader().await;
                            watcher.observe_raw_size(check.observed);
                        }
                        watcher.set_file_findable(true);
                        finish_watcher_fingerprint(watcher, checkpoints, file_id);
                        trace!(
                            message = "Continue watching file.",
                            path = ?path,
                        );
                        if watcher.is_idle() && !watcher.path_has_tracked_identity().await {
                            // A same-name replacement can retain both its size and mtime. Force
                            // the idle poll to reopen it so `reactivate` can compare identities
                            // instead of seeking to an offset belonging to the old inode.
                            watcher.invalidate_idle_bookkeeping();
                        }
                        let absolutized_path =
                            crate::absolutize(&path, cwd_for_notify_comparison.as_deref());
                        if notify_wakeup.names(&absolutized_path, watcher.canonical_path()) {
                            // A concrete filesystem event named this exact path (or we can't tell
                            // which paths changed, e.g. `Overflow`), so this watcher may have new
                            // data waiting even if it's currently mid-EOF-backoff or past the
                            // quiet-file throttle window (both of which exist only to pace
                            // *unprompted* polling, not to delay a read a real signal just
                            // justified). See `FileWatcher::mark_ready_to_read`.
                            watcher.mark_ready_to_read();
                        }
                    } else if !was_found_this_cycle {
                        // matches a file with a different path
                        info!(
                            message = "Watched file has been renamed.",
                            path = ?path,
                            old_path = ?watcher.path
                        );
                        // Keep the watcher unfindable until the new path is opened successfully.
                        // The path may disappear between fingerprinting and opening it.
                        if watcher.update_path_if_same_identity(path).await.is_ok() {
                            watcher.set_file_findable(true);
                            finish_watcher_fingerprint(watcher, checkpoints, file_id);
                            tracked_path_index.path_updated(
                                file_id,
                                watcher,
                                cwd_for_notify_comparison.as_deref(),
                            );
                        }
                    } else {
                        // This watcher was already matched by another path in this pass, so the
                        // original path remains valid even if switching to this newer duplicate
                        // fails.
                        watcher.set_file_findable(true);
                        info!(
                            message = "More than one file has the same fingerprint.",
                            path = ?path,
                            old_path = ?watcher.path
                        );
                        let (old_path, new_path) = (&watcher.path, &path);
                        if let (Ok(old_modified_time), Ok(new_modified_time)) = (
                            fs::metadata(old_path).await.and_then(|m| m.modified()),
                            fs::metadata(new_path).await.and_then(|m| m.modified()),
                        ) && old_modified_time < new_modified_time
                        {
                            info!(
                                message = "Switching to watch most recently modified file.",
                                new_modified_time = ?new_modified_time,
                                old_modified_time = ?old_modified_time,
                            );
                            // Failure is fine here: the next cycle retries. On success the file
                            // fingerprinted, so any rewrite it was mid-way through is over.
                            if watcher.update_path_if_same_identity(path).await.is_ok() {
                                finish_watcher_fingerprint(watcher, checkpoints, file_id);
                                tracked_path_index.path_updated(
                                    file_id,
                                    watcher,
                                    cwd_for_notify_comparison.as_deref(),
                                );
                            }
                        }
                    }
                } else if let Some(stale_key) = {
                    // Resolved before the `if let` so no borrow of `fp_map` is live across the
                    // `await`: that would make `FileServer::run`'s future non-`Send`.
                    let canonical_candidate = fs::canonicalize(&path).await.ok();
                    tracked_path_index.key_for_path(
                        fp_map,
                        &path,
                        canonical_candidate.as_deref(),
                        cwd_for_notify_comparison.as_deref(),
                    )
                } {
                    // This path is already tracked, under a fingerprint it no longer has: an
                    // in-place rewrite changed the hashed prefix. Rekey rather than calling
                    // `watch_new_file`, which would add a *second* reader for one file and duplicate
                    // its output while the first one stays alive.
                    //
                    // Restart the reader first, exactly as the targeted pass does: the offset and
                    // buffered bytes describe content the rewrite discarded, so reading on would skip
                    // the new prefix or splice it onto the old tail. A failed reopen leaves the
                    // watcher under its old key so the next pass retries.
                    // Borrows are taken and released around each `await`: `FileWatcher` holds a
                    // `dyn AsyncBufRead` that is not `Sync`, so keeping even a shared reference
                    // across one makes `FileServer::run`'s future non-`Send`.
                    // The *candidate's* identity, not the watcher's own path: an alias that has since
                    // disappeared would answer `false` while this spelling still resolves to the same
                    // inode, and `update_path` would then preserve an offset into rewritten content.
                    let identity_check = fp_map
                        .get(&stale_key)
                        .map(|watcher| watcher.candidate_has_tracked_identity(path.clone()));
                    let same_inode = match identity_check {
                        Some(check) => check.await,
                        None => false,
                    };

                    // Two different situations reach here, and both must reposition the reader
                    // before the watcher is filed under the new fingerprint:
                    //
                    // - Same inode: an in-place rewrite. `restart_after_rewrite` rewinds to zero.
                    // - Different inode: a same-name replacement. `update_path` reopens the new
                    //   file; rekeying without it would file the watcher under the replacement's
                    //   fingerprint while its reader stayed attached to the old inode, so the
                    //   replacement would never be read at all.
                    // The collision is checked *before* the reader is touched. `rekey_watcher`
                    // refuses a fingerprint another watcher already owns, and repositioning first
                    // would leave that reader rewound onto the rewritten content while still filed
                    // under the old key: it would emit those lines under the wrong identity, and the
                    // full pass could hand the same fingerprint to the other file, duplicating them.
                    if stale_key != file_id && fp_map.contains_key(&file_id) {
                        trace!(
                            message = "Fingerprint already owned by another watcher.",
                            path = ?path,
                        );
                        continue;
                    }
                    if !same_inode {
                        // A second rotation raced with discovery. The next pass opens it.
                        continue;
                    }
                    let watcher = fp_map.get_mut(&stale_key).expect("tracked path exists");
                    if let Err(error) = watcher
                        .reconcile_rewrite(true, outcome.partial_prefix())
                        .await
                    {
                        self.emitter.emit_file_watch_error(&watcher.path, error);
                        continue;
                    }
                    if rekey_watcher(fp_map, checkpoints, stale_key, file_id) {
                        tracked_path_index.rekeyed(stale_key, file_id);
                        let watcher = fp_map.get_mut(&file_id).expect("rekeyed reader exists");
                        watcher.set_file_findable(true);
                        finish_watcher_fingerprint(watcher, checkpoints, file_id);
                    }
                } else {
                    // untracked file fingerprint
                    // Opting out of checkpoints ignores persisted positions only: live readers'
                    // progress, such as an archive preserved by a rekey, still applies.
                    let start = checkpoints.get_start(file_id, !self.ignore_checkpoints);
                    self.watch_new_file(path, file_id, start, fp_map, checkpoints, false)
                        .await;
                    if let Some(watcher) = fp_map.get(&file_id) {
                        tracked_path_index.inserted(
                            file_id,
                            watcher,
                            cwd_for_notify_comparison.as_deref(),
                        );
                    }
                }
            } else if let Some(stale_key) = existing_key {
                let Some(watcher) = fp_map.get_mut(&stale_key) else {
                    continue;
                };
                // Fingerprinting can legitimately fail while a writer has only emitted a
                // partial/short record. Active watchers are considered here too, not just idle
                // ones: this pass has already marked every watcher unfindable, so skipping an
                // active one leaves it `findable == false`, which `read_line` reads as "the file
                // was deleted" -- and a later completed fingerprint then starts a *second* watcher
                // on the same path, duplicating records.
                // A path that is gone, or no longer a regular file, is left untouched: staying
                // unfindable is what lets the grace period reap its watcher, and neither rewinding
                // nor reopening it can succeed.
                if path_absent {
                    trace!(message = "Watched path is gone or not a regular file.", path = ?path);
                } else if !rewrite_suspected {
                    // A read error rather than an incomplete prefix: the file may be unchanged and
                    // readable, so rewinding would replay what the reader has emitted.
                    watcher.set_file_findable(true);
                } else if watcher.path_has_tracked_identity().await {
                    // Same inode with a prefix that no longer hashes: an in-place rewrite. Reset the
                    // reader so it does not resume inside the new content, and keep the watcher
                    // findable while its new fingerprint is still incomplete. Whether this is the
                    // rewrite already rewound for, or a further one on top of it, is decided inside.
                    match watcher
                        .reconcile_rewrite(false, outcome.partial_prefix())
                        .await
                    {
                        Ok(()) => {
                            watcher.set_file_findable(true);
                            if watcher.take_reader_restarted() {
                                restart_watcher_checkpoint_preserving_previous_without_fingerprint(
                                    watcher,
                                    checkpoints,
                                );
                            }
                        }
                        Err(error) => {
                            // The reopen failed -- typically the file was removed or replaced between
                            // the identity check and this open. Reporting it as found would keep a
                            // stale descriptor active and could let `remove_after` delete the
                            // replacement path; leave it unfindable for the normal recovery path.
                            self.emitter.emit_file_watch_error(&watcher.path, error);
                        }
                    }
                }
            }
        }

        for (&file_id, watcher) in &mut *fp_map {
            watcher.finish_discovery();
            if watcher.take_reader_restarted() {
                // Any reader repositioned onto different content during this pass -- an in-place
                // rewrite, or a reopened same-name replacement -- must not leave the previous file's
                // offset persisted: a restart before the first new line is acknowledged would resume
                // past the new content's prefix. Swept here rather than after each individual
                // reposition, so no branch can forget it.
                restart_watcher_checkpoint(watcher, checkpoints, file_id);
            }
        }
        if keep_notify_discovery && let Some(discovery) = notify_discovery {
            keep_notify_discovery = discovery
                .update_matched_file_symlink_targets(
                    &self.paths_provider.watch_roots(),
                    matched_file_symlink_targets,
                    matches_uncovered,
                    &self.emitter,
                )
                .await;
        }
        self.emit_open_and_idle_counts(fp_map);
        DiscoveryOutcome {
            keep_notify_discovery,
            retry_rename_paths: rename_identity_cache.retry_event_paths,
        }
    }

    /// Fingerprint only paths named by an ordinary notify modification event. The periodic full
    /// pass remains responsible for discovering creations, renames, removals, and dropped events.
    ///
    /// Returns `false` if some named path turned out to be neither a tracked fingerprint nor a
    /// tracked path. Some backends report a brand-new file as `Modify(Data)` with no create event,
    /// so that path may be an untracked file that belongs to the `include` set -- only the glob pass
    /// can decide that, and the caller must run one rather than leave the file unread until the
    /// reconciliation backstop.
    #[allow(
        clippy::too_many_lines,
        reason = "Rotation handling keeps each discovery outcome next to its checkpoint update."
    )]
    async fn discover_changed_paths(
        &mut self,
        paths: &HashSet<PathBuf>,
        fp_map: &mut ReaderRegistry,
        known_small_files: &mut file_source_common::KnownSmallFiles,
        checkpoints: &CheckpointsView,
    ) -> bool {
        let mut all_paths_accounted_for = true;
        let cwd = std::env::current_dir().ok();
        // A watcher matches by its own path, or by this event path's canonical form: a file can be
        // included through a symlink alias, so notify reports the alias while `fp_map` holds the
        // real spelling and neither side of `matches_path` agrees. `NotifyWakeup::names` is
        // deliberately not used here -- it answers "is this path anywhere in the batch", which for a
        // multi-path batch would match every watcher against every path.
        // Resolving an event path to its watcher must not scan `fp_map`: that made the common
        // single-file write O(tracked files) per batch, the very sweep this targeted pass exists to
        // avoid. An index over both spellings a watcher answers to (its own path, absolutized, and
        // its cached canonical path) turns each resolution into a hash lookup.
        //
        // Built per pass rather than kept across passes: `fp_map` keys change under rekeying and
        // `watcher.path` changes under every `update_path`, so a persistent index would have to stay
        // in step with a dozen mutation sites including error paths, and silently resolves to the
        // wrong watcher whenever it drifts. One pass over `fp_map` to build it, then O(1) per event,
        // is the trade this makes -- and it borrows nothing from `fp_map`, which the loop below
        // needs mutably.
        let mut watcher_keys_by_path: HashMap<PathBuf, FileFingerprint> =
            HashMap::with_capacity(fp_map.len() * 2);
        for (&file_id, watcher) in &*fp_map {
            watcher_keys_by_path
                .entry(crate::absolutize(&watcher.path, cwd.as_deref()))
                .or_insert(file_id);
            if let Some(canonical) = watcher.canonical_path() {
                watcher_keys_by_path
                    .entry(canonical.to_path_buf())
                    .or_insert(file_id);
            }
        }
        let lookup_key = |canonical_event_path: Option<&Path>, path: &Path| {
            let absolutized = crate::absolutize(path, cwd.as_deref());
            watcher_keys_by_path
                .get(&absolutized)
                .or_else(|| canonical_event_path.and_then(|c| watcher_keys_by_path.get(c)))
                .copied()
        };

        for path in paths {
            // Resolved once per event path, not once per watcher. `None` when the path cannot be
            // canonicalized (it may already be gone), which simply leaves raw-path comparison.
            let canonical_event_path = fs::canonicalize(path).await.ok();
            let canonical_event_path = canonical_event_path.as_deref();

            // Notify watches whole *directories*, so an event names any file under them --
            // including ones the `include`/`exclude` rules leave out. Fingerprinting such a path
            // would add it to `known_small_files` when it is short or unterminated, and
            // `remove_after` then deletes a file the user explicitly excluded.
            //
            // Decided by matching this one path against the provider's rules: enumerating
            // `paths()` here would walk the whole include tree on every event, the very O(N) cost
            // this targeted pass exists to avoid. An already-tracked watcher vouches for its own
            // path, so a tracked file is never skipped if it briefly leaves the glob; a provider
            // that cannot decide cheaply (`None`) defers to the full pass instead of guessing.
            let tracked_key = lookup_key(canonical_event_path, path);
            let is_tracked = tracked_key.is_some();
            if !is_tracked {
                // Both spellings are tried, and either one matching is enough: a backend may report
                // the physical path (FSEvents resolves symlinks) while the include pattern is
                // written against the symlink, or the reverse. Checking only one would classify a
                // genuinely included file as excluded.
                // Only genuinely distinct spellings are consulted, and a missing second spelling is
                // *not* an undecided verdict: canonicalization usually returns the same path, and
                // treating that as "undecided" forced a full glob pass for every unrelated change
                // in a watched directory -- exactly the sweep this path exists to avoid.
                let mut verdicts = vec![self.paths_provider.is_included(path)];
                if let Some(canonical) = canonical_event_path.filter(|c| *c != path) {
                    verdicts.push(self.paths_provider.is_included(canonical));
                }
                // A pattern written through a symlink (`/var/log/app` -> `/mnt/disk/app`) matches
                // neither the physical path a backend like FSEvents reports nor its canonical form,
                // so string matching alone would silently discard a genuinely included new file.
                // Comparing canonical *roots* catches that without forcing a pass for every
                // unrelated change: only an event under one of this provider's watch roots, by
                // identity rather than by spelling, is handed to the full pass.
                let reached_through_a_symlinked_root = !verdicts.contains(&Some(true))
                    && match canonical_event_path {
                        Some(canonical) => {
                            let mut under_a_root = false;
                            for root in self.paths_provider.watch_roots() {
                                let root = crate::absolutize(&root, cwd.as_deref());
                                // Patterns carry wildcards; their leading literal directory is what
                                // can be canonicalized.
                                // Reuses `compute_watch_directories`' metacharacter set: checking
                                // only `*` and `?` picked `/link/[a-z]` as a "literal" root, which
                                // cannot be canonicalized, so a symlinked root followed by a
                                // bracket or brace component was never recognised.
                                let literal_root = root
                                    .ancestors()
                                    .find(|ancestor| {
                                        ancestor.to_str().is_some_and(|ancestor| {
                                            !crate::notify_watcher::contains_glob_metachar(ancestor)
                                        })
                                    })
                                    .map(Path::to_path_buf);
                                let Some(literal_root) = literal_root else {
                                    continue;
                                };
                                let Ok(canonical_root) = fs::canonicalize(&literal_root).await
                                else {
                                    continue;
                                };
                                if canonical.starts_with(&canonical_root) {
                                    if path_contains_symlink(&literal_root).await {
                                        // The literal prefix itself is reached through a symlink, so
                                        // no spelling comparison can settle membership.
                                        //
                                        // Asked of the filesystem rather than by comparing the
                                        // prefix against its canonical form: canonicalization
                                        // rewrites a path with no symlink involved at all -- a
                                        // Windows 8.3 short name (`6DB9~1`) becomes the long name
                                        // under `\\?\`, macOS `/var` becomes `/private/var` -- so
                                        // treating inequality as "symlink" made every excluded
                                        // sibling in a watched directory force a full glob pass on
                                        // those platforms.
                                        under_a_root = true;
                                        break;
                                    }
                                    // The event is already under the real literal root. A child
                                    // link cannot be the reason it reaches this path, so do not
                                    // walk the root tree for every ordinary excluded sibling.
                                    continue;
                                }
                                // The symlink can instead sit in a *wildcard* component, and then
                                // the event path need not be under the literal prefix at all: for
                                // `<root>/*/*.log` where `<root>/linked` points outside the include
                                // tree, a backend reporting physical paths (FSEvents) names a path
                                // that matches no spelling and lies under no watch root. Testing
                                // only the prefix dropped such an event as accounted for, leaving
                                // the file unread until the reconciliation backstop.
                                //
                                // The walk is bounded by the pattern's shape (see
                                // `symlink_search_depth`) and runs only for an untracked path that
                                // matched no spelling, so it costs a bounded slice of the tree on an
                                // event that was otherwise about to be discarded.
                                if root != literal_root {
                                    // `None` means the depth cap stopped the walk early, so a link may
                                    // sit deeper. Treated like a hit: both hand the event to the full
                                    // pass, which is the only thing that can settle it.
                                    match path_reachable_through_child_link(
                                        &literal_root,
                                        canonical,
                                        symlink_search_depth(&root, &literal_root),
                                    )
                                    .await
                                    {
                                        Some(true) | None => {
                                            under_a_root = true;
                                            break;
                                        }
                                        Some(false) => {}
                                    }
                                }
                            }
                            under_a_root
                        }
                        None => false,
                    };
                if verdicts.contains(&Some(true)) {
                    // Included under at least one spelling.
                } else if verdicts.contains(&None) || reached_through_a_symlinked_root {
                    // Either the provider cannot decide membership cheaply, or the path reaches a
                    // watch root only through a symlink, so no spelling comparison can settle it.
                    // The path may well be a new file the provider would yield: let the full pass
                    // decide rather than discarding the event.
                    all_paths_accounted_for = false;
                    continue;
                } else {
                    continue;
                }
            }

            // Fingerprinted under the spelling the *configuration* named, not the event's. A backend
            // like FSEvents reports a symlinked include's canonical target, and `KnownSmallFiles`
            // takes its first spelling as the one `remove_after` may unlink -- so passing the event
            // path here would let it delete the target, outside the include and possibly shared.
            // For an untracked path, use whichever event spelling the include rules accepted.
            let configured_watcher = tracked_key.and_then(|key| fp_map.get(&key));
            let configured_spelling = configured_watcher.map(|watcher| watcher.path.clone());
            let removal_authorized =
                configured_watcher.is_none_or(FileWatcher::removal_is_authorized);
            // Outside-glob identity recovery permits reading, but never remove_after ownership.
            let fingerprint_path = configured_spelling.as_deref().unwrap_or_else(|| {
                if self.paths_provider.is_included(path) == Some(true) {
                    path
                } else {
                    canonical_event_path.unwrap_or(path)
                }
            });
            let mut ignored_small_files = file_source_common::KnownSmallFiles::default();
            let fingerprint_small_files = if removal_authorized {
                &mut *known_small_files
            } else {
                &mut ignored_small_files
            };
            let outcome = self
                .fingerprinter
                .fingerprint_or_emit_detailed(
                    fingerprint_path,
                    fingerprint_small_files,
                    &self.emitter,
                    if tracked_key.is_some() {
                        PrefixWanted::Yes
                    } else {
                        PrefixWanted::No
                    },
                )
                .await;
            let rewrite_suspected = outcome.is_incomplete();
            let Some(file_id) = outcome.fingerprint() else {
                if let Some(watcher) = tracked_key.and_then(|key| fp_map.get_mut(&key)) {
                    if watcher.is_idle() {
                        // Preserve an idle watcher through a transient short/partial fingerprint
                        // failure, and also allow a same-name replacement to be reopened safely:
                        // `reactivate` verifies identity before deciding whether to reset offset.
                        if !rewrite_suspected {
                            // An I/O or decode error, not an incomplete prefix. The file may be
                            // unchanged and readable, so rewinding would replay emitted lines.
                            watcher.mark_found();
                        } else if watcher.path_has_tracked_identity().await {
                            // Same inode, yet its prefix no longer hashes: an in-place rewrite.
                            // Rewinding resets the offset an idle watcher would otherwise seek to --
                            // without it, reactivation sees no shrink (the partial prefix can
                            // already exceed the old offset) and resumes inside the rewritten
                            // content. Only a watcher that actually restarted counts as accounted
                            // for: the gzip re-probe opens the file and can fail after the
                            // fingerprint already did.
                            match watcher
                                .reconcile_rewrite(false, outcome.partial_prefix())
                                .await
                            {
                                Ok(()) => watcher.mark_found(),
                                Err(error) => {
                                    self.emitter.emit_file_watch_error(&watcher.path, error);
                                    all_paths_accounted_for = false;
                                }
                            }
                        } else if fs::metadata(path)
                            .await
                            .is_ok_and(|metadata| metadata.is_file())
                        {
                            // A different file is at this path, or identity is indeterminate. Keep
                            // the watcher alive through a transient short read, and let the idle poll
                            // re-verify identity before deciding where to resume.
                            watcher.mark_found();
                            watcher.invalidate_idle_bookkeeping();
                        } else {
                            // The path is gone: neither identity nor a plain file remains. Removal
                            // and rename recovery are the full pass's job, and leaving the watcher
                            // findable here would defer both until the backstop.
                            all_paths_accounted_for = false;
                        }
                    } else if crate::file_watcher::path_is_absent(path).await {
                        // A queued event can be processed after its file is already gone. Marking
                        // the watcher found here would claim the path is accounted for and skip the
                        // full pass, leaving an active watcher attached to the old inode until the
                        // backstop; removal and replacement recovery are the full pass's job.
                        all_paths_accounted_for = false;
                    } else if !watcher.path_has_tracked_identity().await {
                        // A targeted pass has no room to drain a different inode. Defer to the
                        // full pass, which can drain the old descriptor before opening a short or
                        // fully fingerprintable replacement.
                        all_paths_accounted_for = false;
                    } else if rewrite_suspected {
                        // Same inode, yet its prefix no longer hashes: an in-place rewrite, so
                        // the reader's offset and buffered bytes describe vanished content.
                        // `rewrite_suspected` is required: a transient read error says nothing
                        // about the content, and rewinding on one replays what was emitted.
                        //
                        // No size check: with a multi-line or header-skipping strategy the
                        // partially rewritten prefix can already be *longer* than the reader's
                        // offset while still being too short to hash, so requiring a shrink
                        // missed exactly those rewrites and spliced the new content onto a
                        // stale tail.
                        if let Err(error) = watcher
                            .reconcile_rewrite(false, outcome.partial_prefix())
                            .await
                        {
                            self.emitter.emit_file_watch_error(&watcher.path, error);
                        }
                        // The full pass re-fingerprints this file once its prefix is complete,
                        // which is what rekeys it.
                        all_paths_accounted_for = false;
                    } else {
                        watcher.mark_found();
                        watcher.mark_ready_to_read();
                    }
                } else {
                    // An unfingerprintable path nothing tracks: could be a short brand-new file.
                    all_paths_accounted_for = false;
                }
                continue;
            };

            // The fingerprint can belong to a *different* file: two files whose fingerprinted
            // prefixes are identical share one `FileFingerprint`. Only treat the hit as this
            // path's watcher once the path agrees; otherwise fall through to the path lookup
            // below, or the watcher that actually owns this path would not be woken until the
            // next full backstop pass.
            let fingerprint_matched_this_path = tracked_key == Some(file_id);

            if fingerprint_matched_this_path {
                let watcher = fp_map
                    .get_mut(&file_id)
                    .expect("just checked this fingerprint is present");
                // A notify-targeted pass must not reopen a same-named replacement in place: doing
                // so discards the old descriptor before the full pass has had a chance to drain
                // its tail. Leave the event unaccounted for and let `discover` perform the bounded
                // rotation handoff.
                if !watcher
                    .candidate_has_tracked_identity(watcher.path.clone())
                    .await
                {
                    all_paths_accounted_for = false;
                    continue;
                }
                let mut refresh_failed = false;
                if watcher.is_active() {
                    let check = watcher.shrank_below_reader().await;
                    // Appended gzip members consumed since the reader opened leave its baseline
                    // below what was actually read, so raise it from the stat just taken.
                    watcher.observe_raw_size(check.observed);
                    if check.shrank {
                        // Truncated and rewritten in place while keeping the same fingerprint -- the
                        // rewrite reused the first line, so there is nothing to rekey, but the reader
                        // is still positioned in content that no longer exists. This is the ordinary
                        // `copytruncate` shape for a log whose header does not change.
                        if let Err(error) = watcher.restart_after_rewrite().await {
                            self.emitter.emit_file_watch_error(&watcher.path, error);
                            refresh_failed = true;
                        } else {
                            // The reader restarted at zero, so the persisted position must not keep
                            // pointing past the start of the rewritten file.
                            restart_watcher_checkpoint(watcher, checkpoints, file_id);
                        }
                    }
                }
                if refresh_failed {
                    // See above: a failed reopen must not be reported as accounted for.
                    all_paths_accounted_for = false;
                } else {
                    watcher.mark_found();
                    watcher.mark_ready_to_read();
                }
                // The file fingerprints again, so the rewrite is over. Left set, the *next* rewrite
                // would be mistaken for this one and skip its repositioning.
                finish_watcher_fingerprint(watcher, checkpoints, file_id);
                if watcher.is_idle() && !watcher.path_has_tracked_identity().await {
                    watcher.invalidate_idle_bookkeeping();
                }
            } else if let Some(stale_key) = tracked_key {
                // Tracked, but under a fingerprint it no longer has: an in-place rewrite. Rekey so
                // lines are checkpointed under the file's real identity and the next full pass does
                // not start a second watcher on the same path.
                //
                // Occupancy first, before the reader is touched: `rekey_watcher` refuses a
                // fingerprint another watcher owns, and restarting first would leave this reader
                // rewound onto the new content while still filed under the stale key.
                if stale_key != file_id && fp_map.contains_key(&file_id) {
                    all_paths_accounted_for = false;
                    continue;
                }
                let Some(watcher) = fp_map.get_mut(&stale_key) else {
                    // Not `expect`: an earlier path in this batch may already have rekeyed it, since
                    // two spellings of one inode both resolve to the now-removed key.
                    continue;
                };
                // A changed fingerprint can also be caused by a same-path replacement. The
                // targeted pass has no room for the bounded old-inode drain, so defer this event to
                // the full pass instead of rekeying a reader that is still attached to the old
                // descriptor.
                if !watcher
                    .candidate_has_tracked_identity(watcher.path.clone())
                    .await
                    || !watcher.path_has_tracked_identity().await
                {
                    all_paths_accounted_for = false;
                    continue;
                }
                // No size check: under `FirstLinesChecksum` a changed fingerprint on the same inode
                // can only be an in-place rewrite, and requiring a shrink missed the rewrites larger
                // than the reader's offset.
                // The fingerprint completed, which ends the rewrite; whether the reader still needs
                // repositioning is decided inside, so a further rewrite arriving before this one
                // completed is not mistaken for the one already rewound for. The identity check
                // gates only the reopen -- the guard must come down either way, or the *next*
                // rewrite inherits it and skips its repositioning.
                if let Err(error) = watcher
                    .reconcile_rewrite(true, outcome.partial_prefix())
                    .await
                {
                    self.emitter.emit_file_watch_error(&watcher.path, error);
                    all_paths_accounted_for = false;
                    continue;
                }
                if !rekey_watcher(fp_map, checkpoints, stale_key, file_id) {
                    all_paths_accounted_for = false;
                    continue;
                }
                let watcher = fp_map
                    .get_mut(&file_id)
                    .expect("just rekeyed this watcher into place");
                // The rewrite completed under its new fingerprint, so it is over.
                finish_watcher_fingerprint(watcher, checkpoints, file_id);
                if watcher.is_idle() {
                    if watcher.path_has_tracked_identity().await
                        || fs::metadata(path)
                            .await
                            .is_ok_and(|metadata| metadata.is_file())
                    {
                        watcher.mark_found();
                        watcher.invalidate_idle_bookkeeping();
                    }
                } else {
                    let mut refresh_failed = false;
                    if watcher.is_active() && !watcher.path_has_tracked_identity().await {
                        let current_path = watcher.path.clone();
                        if let Err(error) = watcher.update_path_if_same_identity(current_path).await
                        {
                            self.emitter.emit_file_watch_error(&watcher.path, error);
                            refresh_failed = true;
                        }
                    }
                    if refresh_failed {
                        // See above: a failed reopen must not be reported as accounted for.
                        all_paths_accounted_for = false;
                    } else {
                        watcher.mark_found();
                        watcher.mark_ready_to_read();
                    }
                }
            } else {
                // Nothing tracks this path under either its fingerprint or its name. It may be a
                // newly created file that the `include` globs cover, reported without a create
                // event; only the glob pass can tell.
                all_paths_accounted_for = false;
            }
        }

        // Same sweep as at the end of the full pass, because this one returns before reaching it:
        // a reader repositioned onto different content must not leave the previous file's offset
        // persisted, or a restart resumes past the new content's prefix.
        for (_, watcher) in &mut *fp_map {
            if watcher.take_reader_restarted() {
                restart_watcher_checkpoint_preserving_previous_without_fingerprint(
                    watcher,
                    checkpoints,
                );
            }
        }

        all_paths_accounted_for
    }

    /// Whether at least one idle watcher has reached its independent removal deadline.
    fn idle_removal_due(&self, fp_map: &ReaderRegistry) -> bool {
        let Some(grace_period) = self.remove_after else {
            return false;
        };
        fp_map.values().any(|watcher| {
            watcher
                .idle_removal_delay(grace_period)
                .is_some_and(|delay| delay.is_zero())
        })
    }

    /// Return the shortest remaining idle-removal delay, if any idle watcher is being retained.
    ///
    /// This is a timer calculation only: it does not inspect the filesystem, which keeps the
    /// notify path from turning one unrelated event into an O(number-of-idle-watchers) metadata
    /// sweep.
    fn next_idle_removal_delay(&self, fp_map: &ReaderRegistry) -> Option<Duration> {
        let grace_period = self.remove_after?;
        fp_map
            .values()
            .filter_map(|watcher| watcher.idle_removal_delay(grace_period))
            .min()
    }

    /// Remove only idle watchers whose deadline is due, after checking each file once more for
    /// delayed or dropped notify events. This pass exists so a notify source can reap an unchanged
    /// idle file without waiting for the reconciliation backstop.
    async fn remove_idle_watchers_due(
        &mut self,
        fp_map: &mut ReaderRegistry,
        lines: &mut Vec<Line>,
    ) {
        for (&file_id, watcher) in &mut *fp_map {
            self.recheck_idle_watcher_before_removal(watcher, file_id, lines)
                .await;
        }
    }

    /// Recheck an idle watcher's file before applying its removal deadline. A notify event can be
    /// delayed or dropped, so the deadline alone is not enough evidence that the file is unchanged.
    async fn recheck_idle_watcher_before_removal(
        &mut self,
        watcher: &mut FileWatcher,
        file_id: FileFingerprint,
        lines: &mut Vec<Line>,
    ) {
        let Some(grace_period) = self.remove_after else {
            return;
        };
        if watcher
            .idle_removal_delay(grace_period)
            .is_none_or(|delay| !delay.is_zero())
        {
            return;
        }
        match watcher.check_for_new_data().await {
            Ok(true) => {
                // No discovery pass has examined this change yet. The saved offset is only valid
                // for the content it was read from, so a replacement or an in-place rewrite is
                // left for discovery to reposition.
                let content_is_tracked = match watcher.identity() {
                    Some(identity) => {
                        self.fingerprinter
                            .fingerprint_matches_identity(&watcher.path, Some(file_id), identity)
                            .await
                    }
                    None => false,
                };
                if !content_is_tracked {
                    watcher.invalidate_idle_bookkeeping();
                    watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
                    return;
                }
                if let Err(error) = watcher.reactivate().await {
                    self.emitter.emit_file_watch_error(&watcher.path, error);
                    // The failed reactivation must be retried, not treated as an unchanged file
                    // on the next timer tick.
                    watcher.invalidate_idle_bookkeeping();
                }
            }
            Ok(false) => {
                self.remove_idle_watcher_if_due(watcher, file_id, lines)
                    .await;
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    self.emitter.emit_file_watch_error(&watcher.path, error);
                }
                watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
            }
        }
    }

    /// Cheaply poll `Idle` watchers (no open file handle) for new data by stat-ing them, reusing
    /// the same discovery cadence (`discover`'s caller) rather than adding a whole separate
    /// polling loop. Promotes any that changed back to `Active` so the read loop picks them up.
    ///
    /// Normally skips watchers that `discover`'s glob/fingerprint pass marked unfindable. An
    /// `Idle` watcher holds no handle, so reopening its old path could attach the stale checkpoint
    /// to a replacement file. The exception is a watcher whose original inode was located at a
    /// path outside the glob; notify event paths are checked for every unfindable watcher so
    /// repeated rotations remain recoverable. A broad scan is also used for an outside-glob
    /// watcher when there is no precise rename candidate (polling, overflow, or an empty event)
    /// or when the candidate set was truncated. Once the path is identity-verified, it is safe to
    /// continue polling, preserving data appended after rotation.
    #[allow(
        clippy::too_many_lines,
        reason = "Shutdown draining keeps its ordering rules in one place."
    )]
    async fn poll_idle_watchers(
        &mut self,
        fp_map: &mut ReaderRegistry,
        lines: &mut Vec<Line>,
        notify_wakeup: &NotifyWakeup,
    ) {
        let event_identities = match notify_wakeup.named_paths() {
            Some(paths) => Some(identify_event_paths(paths).await),
            None => None,
        };
        let cwd_for_notify_comparison = notify_wakeup
            .has_specific_paths()
            .then(|| std::env::current_dir().ok())
            .flatten();
        let mut tree_identities_by_root = HashMap::new();

        for (&file_id, watcher) in &mut *fp_map {
            if !watcher.is_idle() {
                continue;
            }

            let mut path_has_tracked_identity = false;
            let current_path_was_named = notify_wakeup.has_specific_paths()
                && notify_wakeup.names(
                    &crate::absolutize(&watcher.path, cwd_for_notify_comparison.as_deref()),
                    watcher.canonical_path(),
                );
            let mut recovered_path_this_pass = false;
            if !watcher.file_findable() {
                // Event paths are precise and cheap to inspect. Check them even after this
                // watcher was moved outside the glob: a later rotation can move that same inode
                // again. Scan the parent tree when raw rename candidates cannot identify this
                // watcher, when polling/coarse reconciliation requires a fallback, or when an
                // event names this watcher's old path but that path no longer resolves to its
                // identity. The last case catches backends that report an atomic replacement as
                // an ordinary change rather than a rename. For an outside-glob watcher, avoid a
                // broad scan while its current path still has the tracked identity unless an
                // explicit rename candidate is pending; the scan is shared per root for the pass.
                let path_outside_glob = watcher.path_is_outside_glob();
                let broad_scan_required = self.discovery_mode == FileDiscoveryMode::PollingOnly
                    || notify_wakeup.requires_broad_rename_scan();
                // With a coarse/polling pass there is no precise rename candidate to resolve. A
                // cheap identity check lets an outside-glob watcher skip the parent-tree scan when
                // its last verified path is still the same. A targeted event gets the same check
                // only when it explicitly names this watcher, keeping unrelated file events from
                // adding per-reader syscalls.
                if (path_outside_glob && broad_scan_required && event_identities.is_none())
                    || current_path_was_named
                {
                    path_has_tracked_identity = watcher.path_has_tracked_identity().await;
                    if current_path_was_named && !path_outside_glob && path_has_tracked_identity {
                        // This exact-path event plus an identity match proves the old in-glob
                        // watcher is still present even if the glob pass raced the notification.
                        // Keep it findable so reaching EOF does not mistake it for a deletion.
                        watcher.mark_found();
                    }
                }
                let scan_for_rename =
                    broad_scan_required || (current_path_was_named && !path_has_tracked_identity);
                let path = if let Some(path) =
                    watcher.find_renamed_path_in_identities(event_identities.as_ref())
                {
                    path_has_tracked_identity = path_outside_glob;
                    Some(path)
                } else if scan_for_rename
                    && (!path_outside_glob
                        || event_identities.is_some()
                        || !path_has_tracked_identity)
                {
                    let Some(root) = watcher.rename_search_root() else {
                        continue;
                    };
                    if !tree_identities_by_root.contains_key(&root) {
                        tree_identities_by_root
                            .insert(root.clone(), identify_paths_in_tree(&root).await);
                    }
                    watcher
                        .find_renamed_path_with_identities(None, tree_identities_by_root.get(&root))
                        .await
                } else {
                    None
                };

                if let Some(path) = path {
                    if let Err(error) = watcher.update_path_if_same_identity(path).await {
                        self.emitter.emit_file_watch_error(&watcher.path, error);
                    } else {
                        watcher.mark_path_outside_glob();
                        path_has_tracked_identity = true;
                        recovered_path_this_pass = true;
                    }
                } else if scan_for_rename
                    && path_outside_glob
                    && !path_has_tracked_identity
                    && watcher.tracked_file_is_gone().await
                {
                    // The previously identity-verified outside-glob path disappeared and no
                    // replacement was found. It is no longer safe to keep this watcher on the
                    // long rotate-wait grace; let the normal finite missing-path grace reap it.
                    //
                    // Absence is confirmed separately: `path_has_tracked_identity` is also false
                    // when the identity read failed for a permission, sharing, or I/O reason, and
                    // treating that as deletion would stop polling a rotated file and reap it after
                    // `discovery_interval`, losing data appended while it was unreadable.
                    watcher.clear_path_outside_glob();
                }
            }

            if !idle_watcher_can_be_polled(
                watcher.file_findable(),
                watcher.path_is_outside_glob(),
                path_has_tracked_identity,
            ) {
                continue;
            }

            let notify_names_current_path = notify_wakeup.has_specific_paths()
                && notify_wakeup.names(
                    &crate::absolutize(&watcher.path, cwd_for_notify_comparison.as_deref()),
                    watcher.canonical_path(),
                );

            // A wakeup that names paths says nothing about the files it does not name, so statting
            // them is the per-file-per-pass cost this mode exists to avoid: one busy writer would
            // otherwise sweep every idle file on every event. The backstop pass names nothing and so
            // still sweeps everything, which is what covers an event the backend dropped.
            //
            // Their removal deadline is still due, and reading a timer costs nothing.
            if notify_wakeup.has_specific_paths()
                && !notify_names_current_path
                && !recovered_path_this_pass
            {
                self.recheck_idle_watcher_before_removal(watcher, file_id, lines)
                    .await;
                continue;
            }

            match watcher.check_for_new_data().await {
                Ok(true) => {
                    if !watcher.path_has_tracked_identity().await {
                        watcher.invalidate_idle_bookkeeping();
                        watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
                        continue;
                    }
                    if let Err(error) = watcher.reactivate().await {
                        self.emitter.emit_file_watch_error(&watcher.path, error);
                        // check_for_new_data already recorded the size/mtime it just observed
                        // before we got here. Without this, a transient reactivate() failure
                        // (the file exists and changed, per the stat we just did, but couldn't be
                        // opened for some other reason) would strand the watcher: the next poll
                        // would compare against the state recorded from *this* failed attempt,
                        // see no further difference, and never retry.
                        watcher.invalidate_idle_bookkeeping();
                    } else {
                        debug!(
                            message = "Idle file has new data; resuming active watch.",
                            path = ?watcher.path,
                        );
                    }
                }
                Ok(false) => {
                    if notify_names_current_path {
                        // Size and mtime are not a complete replacement detector. Do not reopen a
                        // different inode here; the next discovery pass must hand off its archive.
                        if !watcher.path_has_tracked_identity().await {
                            watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
                            continue;
                        }
                        if let Err(error) = watcher.reactivate().await {
                            if error.kind() != std::io::ErrorKind::NotFound {
                                self.emitter.emit_file_watch_error(&watcher.path, error);
                            }
                            watcher.invalidate_idle_bookkeeping();
                        }
                        continue;
                    }
                    // Still idle and still unchanged, so its removal deadline may now be due.
                    self.remove_idle_watcher_if_due(watcher, file_id, lines)
                        .await;
                }
                Err(error) => {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        // Deletion of idle files is handled uniformly below via
                        // `file_findable`/`rotate_wait`, so nothing more to do here; the next
                        // discovery pass will mark this watcher unfindable.
                    } else {
                        self.emitter.emit_file_watch_error(&watcher.path, error);
                    }
                }
            }
        }
    }

    /// Emit the `files_open`/`files_idle` gauges from the current contents of `fp_map`.
    /// `files_open` reflects only watchers that actually hold an open file handle. This is not
    /// identical to the logical `Active` state: a gzip watcher configured to skip its backlog is
    /// active with a null reader and therefore belongs in `files_idle`. Prior to the idle-watching
    /// feature these were always identical to `fp_map.len()`; splitting them out is what makes the fix for
    /// <https://github.com/vectordotdev/vector/issues/3567> observable.
    fn emit_open_and_idle_counts(&self, fp_map: &ReaderRegistry) {
        let (mut open, mut idle) = (0usize, 0usize);
        for watcher in fp_map.all_values() {
            if watcher.holds_file_handle() {
                open += 1;
            } else {
                idle += 1;
            }
        }
        self.emitter.emit_files_open(open);
        self.emitter.emit_files_idle(idle);
    }

    /// Delete an idle file that has been quiet for `remove_after`, if it is due.
    ///
    /// Driven off how long the watcher has sat unchanged rather than "time since last successful
    /// read", which means nothing for a watcher that by construction is not reading. Reading that
    /// timer costs no syscall, so this is also safe to run for watchers a notify wakeup did not
    /// name -- their deadline falls due on schedule rather than waiting for the backstop pass.
    async fn remove_idle_watcher_if_due(
        &self,
        watcher: &mut FileWatcher,
        file_id: FileFingerprint,
        lines: &mut Vec<Line>,
    ) {
        let Some(grace_period) = self.remove_after else {
            return;
        };
        if watcher
            .idle_removal_delay(grace_period)
            .is_none_or(|delay| !delay.is_zero())
        {
            return;
        }
        if !watcher.removal_is_authorized() {
            // Drained, not deleted: this path is outside the include patterns.
            salvage_final_partial_line(watcher, file_id, lines);
            watcher.set_dead();
            return;
        }
        if !watcher.path_has_tracked_identity().await {
            watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
            return;
        }
        match remove_file(&watcher.path).await {
            Ok(()) => {
                self.emitter.emit_file_deleted(&watcher.path);
                salvage_final_partial_line(watcher, file_id, lines);
                watcher.set_dead();
            }
            Err(error) => {
                self.emitter.emit_file_delete_error(&watcher.path, error);
                watcher.defer_idle_removal(IDLE_REMOVAL_RETRY_INTERVAL);
            }
        }
    }

    async fn watch_new_file(
        &mut self,
        path: PathBuf,
        file_id: FileFingerprint,
        start: Option<StartPosition>,
        fp_map: &mut ReaderRegistry,
        checkpoints: &CheckpointsView,
        startup: bool,
    ) {
        // Determine the initial _requested_ starting point in the file. This can be overridden
        // once the file is actually opened and we determine it is compressed, older than we're
        // configured to read, etc.
        let fallback = if startup {
            self.read_from
        } else {
            // Always read new files that show up while we're running from the beginning. There's
            // not a good way to determine if they were moved or just created and written very
            // quickly, so just make sure we're not missing any data.
            ReadFrom::Beginning
        };

        // Always prefer the stored checkpoint unless the user has opted out.  Previously, the
        // checkpoint was only loaded for new files when Vector was started up, but the
        // `kubernetes_logs` source returns the files well after start-up, once it has populated
        // them from the k8s metadata, so we now just always use the checkpoints unless opted out.
        // https://github.com/vectordotdev/vector/issues/7139
        let (read_from, resume_checkpointed_gzip) = match start {
            Some(start) => (ReadFrom::Checkpoint(start.position), start.resume_gzip),
            None => (fallback, false),
        };

        match FileWatcher::new_with_checkpointed_gzip(
            path.clone(),
            read_from,
            self.ignore_before,
            self.max_line_bytes,
            self.line_delimiter.clone(),
            self.idle_timeout.is_some(),
            resume_checkpointed_gzip,
        )
        .await
        {
            Ok(mut watcher) => {
                let verified = match watcher.identity() {
                    Some(identity) => {
                        self.fingerprinter
                            .fingerprint_matches_identity(&path, Some(file_id), identity)
                            .await
                    }
                    None => false,
                };
                if !verified {
                    self.emitter.emit_file_watch_error(
                        &path,
                        std::io::Error::other("file changed between fingerprinting and opening"),
                    );
                    return;
                }
                if startup
                    && watcher.identity().is_some_and(|identity| {
                        fp_map
                            .get(&file_id)
                            .is_some_and(|previous| previous.identity() == Some(identity))
                    })
                {
                    return;
                }
                if let ReadFrom::Checkpoint(file_position) = read_from {
                    self.emitter.emit_file_resumed(&path, file_position);
                } else {
                    self.emitter.emit_file_added(&path);
                }
                watcher.set_file_findable(true);
                // Before the watcher can be read from, so its very first checkpoint is accepted. A
                // checkpoint loaded from disk has no owner, and one left over from a previous owner
                // of this fingerprint belongs to a different reader; either way every update would
                // be refused until this runs.
                // Startup may discover multiple paths with the same fingerprint. Inserting
                // the selected watcher drops the previous one, so retire its checkpoint too.
                // Keep pending acknowledgements valid until normal checkpoint expiry.
                if let Some(previous) = fp_map.get(&file_id) {
                    checkpoints.discard_reader(previous.generation(), previous.get_file_position());
                }
                // `ignore_older` opens a file at its end whatever the checkpoint says. Nothing in
                // between was read, so the checkpoint keeps its own position.
                if let Some(start) = start {
                    checkpoints.register_reader_at_start(file_id, watcher.generation(), start);
                } else {
                    checkpoints.register_reader(
                        Some(file_id),
                        watcher.generation(),
                        watcher.get_file_position(),
                    );
                }
                checkpoints.set_reader_gzip_read_skipped(
                    watcher.generation(),
                    watcher.gzip_read_skipped(),
                );
                fp_map.insert(file_id, watcher);
            }
            Err(error) => self.emitter.emit_file_watch_error(&path, error),
        }
    }
}

async fn checkpoint_writer(
    checkpointer: Checkpointer,
    sleep_duration: Duration,
    mut shutdown: impl Future + Unpin,
    emitter: impl FileSourceInternalEvents,
) -> Arc<Checkpointer> {
    let checkpointer = Arc::new(checkpointer);
    loop {
        let sleep = sleep(sleep_duration);
        tokio::select! {
            _ = &mut shutdown => break,
            () = sleep => {},
        }

        let emitter = emitter.clone();
        let checkpointer = Arc::clone(&checkpointer);
        let start = time::Instant::now();
        match checkpointer.write_checkpoints().await {
            Ok(count) => emitter.emit_file_checkpointed(count, start.elapsed()),
            Err(error) => emitter.emit_file_checkpoint_write_error(error),
        }
    }
    checkpointer
}

#[must_use]
// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_possible_wrap,
    reason = "Preserve the existing duration conversion until overflow handling is audited."
)]
pub fn calculate_ignore_before(ignore_older_secs: Option<u64>) -> Option<DateTime<Utc>> {
    ignore_older_secs.map(|secs| Utc::now() - chrono::Duration::seconds(secs as i64))
}

/// A sentinel type to signal that file server was gracefully shut down.
///
/// The purpose of this type is to clarify the semantics of the result values
/// returned from the [`FileServer::run`] for both the users of the file server,
/// and the implementors.
#[derive(Debug)]
pub struct Shutdown;

struct TimingStats {
    started_at: time::Instant,
    segments: BTreeMap<&'static str, Duration>,
    events: usize,
    bytes: usize,
}

impl TimingStats {
    fn record(&mut self, key: &'static str, duration: Duration) {
        let segment = self.segments.entry(key).or_default();
        *segment += duration;
    }

    fn record_bytes(&mut self, bytes: usize) {
        self.events += 1;
        self.bytes += bytes;
    }

    fn report(&self) {
        if !tracing::level_enabled!(tracing::Level::DEBUG) {
            return;
        }
        let total = self.started_at.elapsed();
        let counted: Duration = self.segments.values().sum();
        let other: Duration = total.saturating_sub(counted);
        let mut ratios = self
            .segments
            .iter()
            .map(|(k, v)| (*k, v.as_secs_f32() / total.as_secs_f32()))
            .collect::<BTreeMap<_, _>>();
        ratios.insert("other", other.as_secs_f32() / total.as_secs_f32());
        let (event_throughput, bytes_throughput) = if total.as_secs() > 0 {
            (
                self.events as u64 / total.as_secs(),
                self.bytes as u64 / total.as_secs(),
            )
        } else {
            (0, 0)
        };
        debug!(event_throughput = %scale(event_throughput), bytes_throughput = %scale(bytes_throughput), ?ratios);
    }
}

// https://github.com/vectordotdev/vector/issues/23659
#[allow(
    clippy::cast_precision_loss,
    reason = "Preserve the existing floating-point precision of diagnostic throughput formatting."
)]
fn scale(bytes: u64) -> String {
    let units = ["", "k", "m", "g"];
    let mut bytes = bytes as f32;
    let mut i = 0;
    while bytes > 1000.0 && i <= 3 {
        bytes /= 1000.0;
        i += 1;
    }
    format!("{bytes:.3}{}/sec", units[i])
}

impl Default for TimingStats {
    fn default() -> Self {
        Self {
            started_at: time::Instant::now(),
            segments: BTreeMap::default(),
            events: Default::default(),
            bytes: Default::default(),
        }
    }
}

#[derive(Debug)]
pub struct Line {
    pub text: Bytes,
    pub filename: String,
    pub file_id: FileFingerprint,
    /// Which watcher read this line, captured here rather than looked up when the checkpoint is
    /// written: by then the file may have been rekeyed, and the fingerprint alone cannot tell a
    /// live reader's progress from a previous owner's late acknowledgement.
    pub generation: OwnerGeneration,
    pub start_offset: u64,
    pub end_offset: u64,
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn notify_wakeup_starts_none_and_reports_not_pending() {
        let wakeup = NotifyWakeup::default();
        assert!(!wakeup.is_pending());
        assert!(!wakeup.names(&PathBuf::from("/var/log/a.log"), None));
    }

    #[test]
    fn notify_wakeup_names_only_the_specific_paths_added() {
        // Regression test for a bug found in review: a single notify event must not cause
        // `discover` to nudge every tracked watcher's read pacing -- only the watcher(s) whose
        // path the event actually named. Otherwise one changed file among many thousands turns
        // into an O(N) sweep on every single event.
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/var/log/a.log")]);

        assert!(wakeup.is_pending());
        assert!(wakeup.names(&PathBuf::from("/var/log/a.log"), None));
        assert!(
            !wakeup.names(&PathBuf::from("/var/log/b.log"), None),
            "a path the event didn't name must not be reported as needing a nudge"
        );
    }

    #[test]
    fn due_backstop_forces_full_discovery_with_a_ready_named_wakeup() {
        let changed_path = PathBuf::from("/var/log/changed.log");
        let mut pending = NotifyWakeup::default();
        pending.add_paths([changed_path]);

        let wakeup = take_discovery_wakeup(&mut pending, true, true);

        assert!(
            wakeup.targeted_change_paths().is_none(),
            "a due backstop must not take the targeted-path shortcut"
        );
        assert!(wakeup.names(Path::new("/var/log/unnotified.log"), None));
    }

    #[test]
    fn due_backstop_consumes_a_throttled_named_wakeup_and_marks_all() {
        let changed_path = PathBuf::from("/var/log/changed.log");
        let mut pending = NotifyWakeup::default();
        pending.add_paths([changed_path]);

        let wakeup = take_discovery_wakeup(&mut pending, false, true);

        assert!(!pending.is_pending());
        assert!(wakeup.names(Path::new("/var/log/unnotified.log"), None));
    }

    #[test]
    fn outside_glob_idle_watcher_requires_identity_before_polling() {
        assert!(idle_watcher_can_be_polled(true, true, false));
        assert!(idle_watcher_can_be_polled(false, true, true));
        assert!(!idle_watcher_can_be_polled(false, true, false));
        assert!(!idle_watcher_can_be_polled(false, false, true));
    }

    #[tokio::test]
    async fn inserting_readers_updates_built_path_index_incrementally() {
        let directory = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("first.log");
        let second_path = directory.path().join("second.log");
        std::fs::write(&first_path, b"first\n").unwrap();
        std::fs::write(&second_path, b"second\n").unwrap();

        let first_key = FileFingerprint::FirstLinesChecksum(1);
        let second_key = FileFingerprint::FirstLinesChecksum(2);
        let first_watcher = FileWatcher::new(
            first_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let second_watcher = FileWatcher::new(
            second_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let mut readers = ReaderRegistry::from([(first_key, first_watcher)]);
        let mut index = TrackedPathIndex::default();
        assert_eq!(
            index.key_for_path(&readers, &first_path, None, None),
            Some(first_key)
        );

        readers.insert(second_key, second_watcher);
        index.inserted(second_key, readers.get(&second_key).unwrap(), None);

        assert_eq!(
            index.key_for_path(&readers, &second_path, None, None),
            Some(second_key)
        );
        assert_eq!(index.builds, 1);
    }

    #[tokio::test]
    async fn replacing_a_reader_updates_the_built_path_index_incrementally() {
        let directory = tempfile::tempdir().unwrap();
        let old_path = directory.path().join("old.log");
        let replacement_path = directory.path().join("new.log");
        std::fs::write(&old_path, b"old\n").unwrap();
        std::fs::write(&replacement_path, b"new\n").unwrap();

        let old_key = FileFingerprint::FirstLinesChecksum(1);
        let new_key = FileFingerprint::FirstLinesChecksum(2);
        let old_watcher = FileWatcher::new(
            old_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let replacement = FileWatcher::new(
            replacement_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let mut readers = ReaderRegistry::from([(old_key, old_watcher)]);
        let mut index = TrackedPathIndex::default();
        assert_eq!(
            index.key_for_path(&readers, &old_path, None, None),
            Some(old_key)
        );

        readers.retire(old_key);
        readers.insert(new_key, replacement);
        index.replaced(old_key, new_key, readers.get(&new_key).unwrap(), None);

        assert_eq!(index.key_for_path(&readers, &old_path, None, None), None);
        assert_eq!(
            index.key_for_path(&readers, &replacement_path, None, None),
            Some(new_key)
        );
        assert_eq!(
            index.builds, 1,
            "a rotation handoff must update the built index without rescanning all readers"
        );
    }

    #[tokio::test]
    async fn tracked_path_index_resolves_a_short_incomplete_fingerprint_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("short.log");
        std::fs::write(&path, b"short").unwrap();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let readers = ReaderRegistry::from([(key, watcher)]);
        let mut index = TrackedPathIndex::default();

        assert_eq!(index.key_for_path(&readers, &path, None, None), Some(key));
    }

    #[tokio::test]
    async fn cached_rename_lookup_retries_a_miss_against_a_fresh_tree() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"old\n").unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();

        let cached_tree = identify_paths_in_tree(directory.path()).await;
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();

        let mut rename_cache = RenameIdentityCache {
            tree_identities_by_root: HashMap::from([(directory.path().to_path_buf(), cached_tree)]),
            event_identities_initialized: true,
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            rename_cache
                .find_renamed_path(&watcher, directory.path())
                .await,
            RenamePathLookup::Found(archive),
            "a stale cache miss must retry against the current tree"
        );
    }

    #[tokio::test]
    async fn cached_rename_lookup_skips_tree_scan_after_event_identity_hit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"old\n").unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();

        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();

        let (wakeup, tree_scans) = notify_wakeup_with_tree_scan_counter();
        let mut rename_cache = RenameIdentityCache {
            event_paths: Some(HashSet::from([archive.clone()])),
            tree_identity_scans: wakeup.rename_tree_identity_scans.clone(),
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            rename_cache
                .find_renamed_path(&watcher, directory.path())
                .await,
            RenamePathLookup::Found(archive),
            "the exact notify destination must recover the renamed inode"
        );
        assert_eq!(
            tree_scans.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an event identity hit must avoid indexing the parent tree"
        );
    }

    #[tokio::test]
    async fn cached_rename_lookup_retries_a_stale_tree_hit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let first_archive = directory.path().join("app.log.1");
        let current_archive = directory.path().join("app.log.2");
        std::fs::write(&path, b"old\n").unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();

        std::fs::rename(&path, &first_archive).unwrap();
        let cached_tree = identify_paths_in_tree(directory.path()).await;
        std::fs::rename(&first_archive, &current_archive).unwrap();

        let mut rename_cache = RenameIdentityCache {
            tree_identities_by_root: HashMap::from([(directory.path().to_path_buf(), cached_tree)]),
            event_identities_initialized: true,
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            rename_cache
                .find_renamed_path(&watcher, directory.path())
                .await,
            RenamePathLookup::Found(current_archive),
            "a stale positive cache hit must be verified and retried against the current tree"
        );
    }

    #[tokio::test]
    async fn cached_rename_lookup_refreshes_named_paths_after_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let first_archive = outside.path().join("app.log.1");
        let current_archive = outside.path().join("app.log.2");
        std::fs::write(&path, b"old\n").unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let identity = watcher.identity().unwrap();

        std::fs::rename(&path, &first_archive).unwrap();
        let event_paths = HashSet::from([first_archive.clone(), current_archive.clone()]);
        let stale_event_identities = identify_event_paths(&event_paths).await;
        let stale_tree_identities = identify_paths_in_tree(directory.path()).await;
        std::fs::rename(&first_archive, &current_archive).unwrap();

        assert_eq!(
            stale_event_identities.get(&identity),
            Some(&vec![first_archive]),
            "the event cache must describe the earlier notify snapshot"
        );
        let mut rename_cache = RenameIdentityCache {
            event_paths: Some(event_paths),
            event_identities: Some(stale_event_identities),
            event_identities_initialized: true,
            tree_identities_by_root: HashMap::from([(
                directory.path().to_path_buf(),
                stale_tree_identities,
            )]),
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            rename_cache
                .find_renamed_path(&watcher, directory.path())
                .await,
            RenamePathLookup::Found(current_archive),
            "a renamed inode outside its parent tree must be found in refreshed named paths"
        );
    }

    #[tokio::test]
    async fn cached_rename_lookup_defers_a_later_move_after_shared_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("a.log");
        let second_path = directory.path().join("b.log");
        let lost_archive = outside.path().join("a.log.1");
        let first_archive = outside.path().join("b.log.1");
        let next_archive = outside.path().join("b.log.2");
        std::fs::write(&first_path, b"first\n").unwrap();
        std::fs::write(&second_path, b"second\n").unwrap();
        let first_watcher = FileWatcher::new(
            first_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let mut second_watcher = FileWatcher::new(
            second_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();

        std::fs::rename(&first_path, &lost_archive).unwrap();
        std::fs::rename(&second_path, &first_archive).unwrap();
        let event_paths = HashSet::from([first_archive.clone(), next_archive.clone()]);
        let mut rename_cache = RenameIdentityCache {
            event_paths: Some(event_paths.clone()),
            ..RenameIdentityCache::default()
        };

        assert_eq!(
            rename_cache
                .find_renamed_path(&first_watcher, directory.path())
                .await,
            RenamePathLookup::Missing,
            "the earlier lost rotation consumes the shared refresh"
        );
        std::fs::rename(&first_archive, &next_archive).unwrap();

        assert_eq!(
            rename_cache
                .find_renamed_path(&second_watcher, directory.path())
                .await,
            RenamePathLookup::Deferred,
            "the later reader must be retried after the shared cache has gone stale"
        );
        assert!(second_watcher.defer_rename_recovery_once());
        assert!(!second_watcher.defer_rename_recovery_once());
        rename_cache.retain_event_paths_for_retry();
        assert_eq!(rename_cache.retry_event_paths, event_paths);

        let mut retry_cache = RenameIdentityCache {
            event_paths: Some(rename_cache.retry_event_paths.clone()),
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            retry_cache
                .find_renamed_path(&second_watcher, directory.path())
                .await,
            RenamePathLookup::Found(next_archive),
            "the carried candidate must resolve on the next bounded pass"
        );
    }

    #[tokio::test]
    async fn discover_preserves_a_later_idle_reader_for_one_rename_retry() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let first = directory.path().join("a.log");
        let second = directory.path().join("b.log");
        let lost_archive = outside.path().join("a.log.lost");
        let first_archive = outside.path().join("b.log.1");
        let next_archive = outside.path().join("b.log.2");
        std::fs::write(&first, b"old-a\n").unwrap();
        std::fs::write(&second, b"old-b\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[first.clone(), second.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let first_key = server
            .fingerprinter
            .fingerprint_or_emit(&first, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let second_key = server
            .fingerprinter
            .fingerprint_or_emit(&second, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        for (path, key) in [(first.clone(), first_key), (second.clone(), second_key)] {
            let watcher = idle_test_reader(path).await;
            checkpoints.register_reader(
                Some(key),
                watcher.generation(),
                watcher.get_file_position(),
            );
            readers.insert(key, watcher);
        }
        let second_identity = readers.get(&second_key).unwrap().identity().unwrap();

        std::fs::OpenOptions::new()
            .append(true)
            .open(&second)
            .unwrap()
            .write_all(b"pending-b\n")
            .unwrap();
        std::fs::rename(&first, &lost_archive).unwrap();
        std::fs::rename(&second, &first_archive).unwrap();
        std::fs::write(&first, b"new-a\n").unwrap();
        std::fs::write(&second, b"new-b\n").unwrap();

        let lookup_started = Arc::new(tokio::sync::Notify::new());
        let lookup_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_created_paths([first_archive.clone(), next_archive.clone()]);
        wakeup.rename_lookup_started = Some(Arc::clone(&lookup_started));
        wakeup.rename_lookup_gate = Some(Arc::clone(&lookup_gate));

        let mut discovery =
            Box::pin(server.discover(&mut readers, &mut small, &checkpoints, None, &wakeup));
        tokio::select! {
            _ = &mut discovery => panic!("the first rename lookup should reach the test gate"),
            () = lookup_started.notified() => {},
        }
        std::fs::rename(&first_archive, &next_archive).unwrap();
        lookup_gate.add_permits(1);
        let outcome = discovery.await;

        assert_eq!(
            outcome.retry_rename_paths,
            HashSet::from([first_archive.clone(), next_archive.clone()]),
            "deferred readers must carry their named candidates into the next pass"
        );
        assert_eq!(readers.get(&second_key).unwrap().path, second);
        assert!(
            !readers.get(&second_key).unwrap().retired,
            "the idle reader must remain indexed after the exhausted shared refresh"
        );
        assert_eq!(
            count_readers_with_identity(&mut readers, second_identity),
            1,
            "deferring must not create another reader for the inode"
        );

        let mut retry_wakeup = NotifyWakeup::default();
        retry_wakeup.add_paths(outcome.retry_rename_paths.iter().cloned());
        retry_wakeup.add_rename_candidates(outcome.retry_rename_paths);
        let _ = server
            .discover(&mut readers, &mut small, &checkpoints, None, &retry_wakeup)
            .await;

        let recovered = readers.get(&second_key).unwrap();
        assert_eq!(recovered.path, next_archive);
        assert!(recovered.path_is_outside_glob());
        assert_eq!(
            count_readers_with_identity(&mut readers, second_identity),
            1,
            "the recovered inode must still have only one reader"
        );
    }

    #[tokio::test]
    async fn cached_rename_lookup_keeps_other_event_candidates_after_a_stale_hit() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let first_archive = directory.path().join("app.log.1");
        let stale_candidate = outside.path().join("stale.log");
        let live_candidate = outside.path().join("live.log");
        let current_candidate = outside.path().join("current.log");
        std::fs::write(&path, b"old\n").unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let identity = watcher.identity().unwrap();

        std::fs::hard_link(&path, &stale_candidate).unwrap();
        std::fs::hard_link(&path, &live_candidate).unwrap();
        std::fs::rename(&path, &first_archive).unwrap();
        let cached_tree = identify_paths_in_tree(directory.path()).await;
        std::fs::remove_file(&stale_candidate).unwrap();
        std::fs::rename(&first_archive, &current_candidate).unwrap();
        let event_identities =
            HashMap::from([(identity, vec![stale_candidate, live_candidate.clone()])]);

        let mut rename_cache = RenameIdentityCache {
            event_identities: Some(event_identities),
            event_identities_initialized: true,
            tree_identities_by_root: HashMap::from([(directory.path().to_path_buf(), cached_tree)]),
            ..RenameIdentityCache::default()
        };
        assert_eq!(
            rename_cache
                .find_renamed_path(&watcher, directory.path())
                .await,
            RenamePathLookup::Found(live_candidate),
            "a valid event destination outside the rename root must survive a stale first candidate"
        );
    }

    #[test]
    fn notify_wakeup_accumulates_paths_across_multiple_add_calls() {
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/var/log/a.log")]);
        wakeup.add_paths([PathBuf::from("/var/log/b.log")]);

        assert!(wakeup.names(&PathBuf::from("/var/log/a.log"), None));
        assert!(wakeup.names(&PathBuf::from("/var/log/b.log"), None));
        assert!(!wakeup.names(&PathBuf::from("/var/log/c.log"), None));
    }

    #[test]
    fn notify_wakeup_mark_all_names_everything() {
        // `Overflow`/`BackendError` don't carry specific paths, so every tracked watcher must be
        // treated as possibly needing a nudge -- this is the pre-existing coarse behavior,
        // preserved for the cases where no finer-grained information is available.
        let mut wakeup = NotifyWakeup::default();
        wakeup.mark_all();

        assert!(wakeup.is_pending());
        assert!(wakeup.names(&PathBuf::from("/var/log/anything.log"), None));
    }

    #[test]
    fn notify_wakeup_falls_back_to_all_past_the_path_limit() {
        // Bounds the memory (and, in `discover`, the per-watcher `HashSet` lookup cost) a burst of
        // events touching many distinct paths can accumulate: past `NOTIFY_WAKEUP_PATH_LIMIT`,
        // tracking individual paths stops being worth it and `NotifyWakeup` falls back to `All`.
        let mut wakeup = NotifyWakeup::default();
        let many_paths =
            (0..=NOTIFY_WAKEUP_PATH_LIMIT).map(|i| PathBuf::from(format!("/var/log/{i}.log")));
        wakeup.add_paths(many_paths);

        assert!(matches!(&wakeup.state, NotifyWakeupState::All));
        assert!(wakeup.names(&PathBuf::from("/var/log/anything-else.log"), None));
    }

    #[test]
    fn notify_wakeup_keeps_rename_paths_when_change_path_limit_is_exceeded() {
        let mut wakeup = NotifyWakeup::default();
        let destination = PathBuf::from("/var/log/archive/app.log.1");
        wakeup.add_removed_paths([destination.clone()]);
        wakeup.add_paths(
            (0..=NOTIFY_WAKEUP_PATH_LIMIT).map(|i| PathBuf::from(format!("/var/log/{i}.log"))),
        );

        assert!(matches!(&wakeup.state, NotifyWakeupState::All));
        assert_eq!(
            wakeup
                .named_paths()
                .and_then(|paths| paths.get(&destination)),
            Some(&destination),
            "rename candidates must survive the coarse change-path wakeup"
        );
    }

    #[test]
    fn notify_wakeup_does_not_use_ordinary_change_paths_for_rename_recovery() {
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/var/log/app.log")]);

        assert!(
            wakeup.named_paths().is_none(),
            "ordinary writes must not cause every idle watcher to scan their event path"
        );
    }

    #[test]
    fn broad_rename_scan_is_used_when_precise_candidates_are_unavailable() {
        let wakeup = NotifyWakeup::default();
        assert!(wakeup.requires_broad_rename_scan());

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/var/log/app.log")]);
        assert!(!wakeup.requires_broad_rename_scan());

        let mut wakeup = NotifyWakeup::default();
        wakeup.mark_all();
        assert!(wakeup.requires_broad_rename_scan());

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_removed_paths(
            (0..=NOTIFY_RENAME_PATH_LIMIT)
                .map(|i| PathBuf::from(format!("/var/log/archive/{i}.log"))),
        );
        assert!(wakeup.requires_broad_rename_scan());

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_removed_paths([PathBuf::from("/var/log/app.log.1")]);
        assert!(
            wakeup.requires_broad_rename_scan(),
            "raw rename paths are candidates only; an already-removed source path still needs a tree scan"
        );
    }

    #[test]
    fn pathless_wakeup_remains_coarse_after_named_event() {
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths(std::iter::empty());
        wakeup.add_paths([PathBuf::from("/var/log/app.log")]);

        assert!(matches!(&wakeup.state, NotifyWakeupState::All));
        assert!(wakeup.requires_broad_rename_scan());
        assert!(wakeup.names(&PathBuf::from("/var/log/other.log"), None));
    }

    #[tokio::test]
    async fn post_discovery_watch_rebuild_queues_a_coarse_throttled_wakeup() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        let old_target_dir = root.path().join("old-target");
        std::fs::create_dir(&logs).unwrap();
        std::fs::create_dir(&old_target_dir).unwrap();
        let pattern = logs.join("*.log");
        let mut discovery = NotifyDiscovery::new(std::slice::from_ref(&pattern), &NoopEmitter)
            .await
            .unwrap();
        assert!(!discovery.take_full_scan_required());

        // A prior scan watched this target; the current scan no longer finds that symlink.
        assert!(
            discovery
                .update_matched_file_symlink_targets(
                    std::slice::from_ref(&pattern),
                    HashSet::from([old_target_dir.join("app.log")]),
                    false,
                    &NoopEmitter,
                )
                .await
        );
        assert!(!discovery.full_scan_required());

        // This is the post-scan update: dropping the stale target watch rebuilds the receiver and
        // leaves a full pass owed after the glob snapshot has already been taken.
        assert!(
            discovery
                .update_matched_file_symlink_targets(
                    std::slice::from_ref(&pattern),
                    HashSet::new(),
                    false,
                    &NoopEmitter,
                )
                .await
        );
        assert!(discovery.full_scan_required());

        let now = time::Instant::now();
        let next_notify_discovery_time = schedule_after(now, MIN_NOTIFY_DISCOVERY_INTERVAL, now);
        let mut pending = NotifyWakeup::default();
        pending.add_paths([logs.join("named.log")]);
        schedule_full_scan_required(Some(&discovery), &mut pending);

        assert!(matches!(pending.state, NotifyWakeupState::All));
        assert!(!pending.has_specific_paths());
        assert!(pending.requires_broad_rename_scan());
        assert!(pending.names(&logs.join("other.log"), None));
        assert!(
            next_notify_discovery_time > time::Instant::now(),
            "the queued pass remains subject to MIN_NOTIFY_DISCOVERY_INTERVAL"
        );

        // `discover` resyncs first, then consumes the outstanding request for its full pass.
        assert!(
            discovery
                .resync_watches(std::slice::from_ref(&pattern), &NoopEmitter)
                .await
        );
        assert!(discovery.take_full_scan_required());
        assert!(!discovery.full_scan_required());

        // The post-scan update is idempotent when its target set is unchanged, so the loop settles.
        assert!(
            discovery
                .update_matched_file_symlink_targets(
                    std::slice::from_ref(&pattern),
                    HashSet::new(),
                    false,
                    &NoopEmitter,
                )
                .await
        );
        assert!(!discovery.full_scan_required());
    }

    #[test]
    fn incomplete_rename_paths_temporarily_defer_idle_reaping() {
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_removed_paths(
            (0..=NOTIFY_RENAME_PATH_LIMIT)
                .map(|i| PathBuf::from(format!("/var/log/archive/{i}.log"))),
        );

        assert!(wakeup.rename_paths_incomplete());
        assert!(!should_reap_unfindable_watcher(
            true,
            false,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_secs(3600),
            wakeup.rename_paths_incomplete(),
        ));
    }

    #[test]
    fn incomplete_rename_recovery_window_is_bounded_and_not_extended() {
        let started_at = time::Instant::now();
        let interval = Duration::from_secs(5);
        let deadline = update_rename_recovery_deadline(None, true, started_at, interval)
            .expect("an incomplete rename burst must start a recovery window");

        let unchanged = update_rename_recovery_deadline(
            Some(deadline),
            false,
            started_at + Duration::from_secs(1),
            interval,
        );
        assert_eq!(
            unchanged,
            Some(deadline),
            "an unrelated wakeup must not extend the recovery window"
        );

        let unchanged_for_same_burst = update_rename_recovery_deadline(
            Some(deadline),
            true,
            started_at + Duration::from_secs(1),
            interval,
        );
        assert_eq!(
            unchanged_for_same_burst,
            Some(deadline),
            "revisiting the same incomplete burst must not extend its recovery window"
        );

        let refreshed = update_rename_recovery_deadline(
            Some(deadline),
            true,
            deadline + Duration::from_millis(1),
            interval,
        )
        .expect("a later incomplete burst may start its own recovery window");
        assert!(
            refreshed > deadline,
            "a new incomplete burst after expiry must get a fresh bounded window"
        );

        assert!(!should_reap_unfindable_watcher(
            true,
            false,
            Duration::from_secs(60),
            interval,
            Duration::from_secs(3600),
            true,
        ));
        assert!(should_reap_unfindable_watcher(
            true,
            false,
            Duration::from_secs(60),
            interval,
            Duration::from_secs(3600),
            false,
        ));
    }

    #[test]
    fn notify_wakeup_take_resets_to_none() {
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/var/log/a.log")]);

        let taken = wakeup.take();
        assert!(taken.is_pending());
        assert!(
            !wakeup.is_pending(),
            "take() must reset the original to None"
        );
    }

    #[test]
    fn idle_unfindable_watcher_survives_one_discovery_interval() {
        // Regression test for a bug found in review: an `Idle` watcher whose file's rename target
        // isn't fingerprint-matched back to it in the very same `discover()` pass that saw it
        // disappear (a slow/partial rename, or a notify event that simply hasn't been delivered
        // yet) must still get a chance to be rediscovered on a later pass, rather than having its
        // checkpoint dropped on the very first pass that finds it unfindable.
        let discovery_interval = Duration::from_secs(5);
        let rotate_wait = Duration::from_secs(3600);

        assert!(
            !should_reap_unfindable_watcher(
                true,
                false,
                Duration::from_millis(1),
                discovery_interval,
                rotate_wait,
                false,
            ),
            "an idle watcher must not be reaped the instant it's first seen unfindable"
        );
        assert!(
            !should_reap_unfindable_watcher(
                true,
                false,
                discovery_interval
                    .checked_sub(Duration::from_millis(1))
                    .unwrap(),
                discovery_interval,
                rotate_wait,
                false,
            ),
            "an idle watcher must survive at least one full discovery interval unfindable"
        );
        assert!(
            should_reap_unfindable_watcher(
                true,
                false,
                discovery_interval + Duration::from_millis(1),
                discovery_interval,
                rotate_wait,
                false,
            ),
            "an idle watcher must be reaped once it's been unfindable longer than a discovery \
             interval, rather than waiting out the (possibly effectively-infinite) rotate_wait"
        );
    }

    #[test]
    fn active_unfindable_watcher_keeps_its_rotate_wait_grace_period() {
        // The pre-existing behavior for `Active` watchers (which keep getting read, and on EOF
        // marked dead, every cycle regardless of this check) must be unchanged: only `rotate_wait`
        // governs reaping for them, not `discovery_interval`.
        let discovery_interval = Duration::from_secs(5);
        let rotate_wait = Duration::from_secs(3600);

        assert!(
            !should_reap_unfindable_watcher(
                false,
                false,
                discovery_interval + Duration::from_secs(1),
                discovery_interval,
                rotate_wait,
                false,
            ),
            "an active watcher must not be reaped just because a discovery interval elapsed"
        );
        assert!(
            should_reap_unfindable_watcher(
                false,
                false,
                rotate_wait + Duration::from_millis(1),
                discovery_interval,
                rotate_wait,
                false,
            ),
            "an active watcher must still be reaped once rotate_wait elapses"
        );
    }

    #[test]
    fn idle_watcher_found_outside_glob_keeps_its_rotate_wait_grace_period() {
        let discovery_interval = Duration::from_secs(5);
        let rotate_wait = Duration::from_secs(3600);

        assert!(!should_reap_unfindable_watcher(
            true,
            true,
            rotate_wait.checked_sub(Duration::from_millis(1)).unwrap(),
            discovery_interval,
            rotate_wait,
            false,
        ));
        assert!(should_reap_unfindable_watcher(
            true,
            true,
            rotate_wait + Duration::from_millis(1),
            discovery_interval,
            rotate_wait,
            false,
        ));
    }

    #[tokio::test]
    async fn deleted_outside_glob_watcher_returns_to_finite_reaping() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"line\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        assert!(watcher.read_line().await.unwrap().raw_line.is_none());
        watcher.deactivate().await;

        std::fs::rename(&path, &archive).unwrap();
        watcher.set_file_findable(false);
        watcher.update_path(archive.clone()).await.unwrap();
        watcher.mark_path_outside_glob();
        assert!(watcher.path_is_outside_glob());

        std::fs::remove_file(&archive).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let mut file_server = FileServer {
            paths_provider,
            max_read_bytes: 1024 * 1024,
            ignore_checkpoints: true,
            read_from: ReadFrom::Beginning,
            ignore_before: None,
            max_line_bytes: 1024,
            line_delimiter: Bytes::from_static(b"\n"),
            data_dir: directory.path().to_path_buf(),
            glob_minimum_cooldown: Duration::from_secs(1),
            fingerprinter: Fingerprinter::new(
                file_source_common::FingerprintStrategy::FirstLinesChecksum {
                    ignored_header_bytes: 0,
                    lines: 1,
                },
                1024,
                true,
            ),
            oldest_first: false,
            remove_after: None,
            emitter: NoopEmitter,
            rotate_wait: Duration::from_secs(3600),
            discovery_mode: FileDiscoveryMode::PollingOnly,
            reconcile_interval: Duration::from_secs(1),
            idle_timeout: Some(Duration::from_secs(60)),
        };
        let mut fp_map = ReaderRegistry::from([(FileFingerprint::DevInode(0, 0), watcher)]);
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &NotifyWakeup::default())
            .await;

        let watcher = fp_map.values().next().unwrap();
        assert!(
            !watcher.path_is_outside_glob(),
            "a deleted outside-glob path must no longer use the rotate-wait grace"
        );
        assert!(should_reap_unfindable_watcher(
            true,
            watcher.path_is_outside_glob(),
            watcher.unfindable_for(),
            Duration::from_millis(1),
            Duration::from_secs(3600),
            false,
        ));
    }

    #[test]
    fn notify_wakeup_matches_relative_include_path_once_absolutized() {
        // Regression test for a bug found in review: a notify event names an absolute path (as
        // `notify` always reports), while the glob-discovered path for the same file is relative
        // (as `Glob::paths()` yields for a relative `include` pattern). Without absolutizing the
        // glob path first, `names()` would report `false` even though both sides refer to the
        // same file.
        let cwd = PathBuf::from("/home/user/project");
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([PathBuf::from("/home/user/project/logs/app.log")]);

        let glob_discovered_path = PathBuf::from("logs/app.log");
        assert!(
            !wakeup.names(&glob_discovered_path, None),
            "sanity check: comparing the raw relative path against the absolute notify path \
             must not match"
        );

        let absolutized = crate::absolutize(&glob_discovered_path, Some(&cwd));
        assert!(
            wakeup.names(&absolutized, None),
            "after absolutizing the glob-discovered relative path the same way notify resolves \
             its own watch paths, it must match the notify-reported absolute path"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relocated_canonical_path_prevents_copy_handoff_through_symlink_alias() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        let alias = directory.path().join("alias.log");
        std::fs::write(&current, b"header\narchive-tail").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[archive.clone(), alias.clone(), current.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch.len(), 1);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            first_batch.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_batch[0].end_offset);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::os::unix::fs::symlink(&current, &alias).unwrap();
        std::fs::rename(&current, &archive).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(readers.get(&file_id).unwrap().path, archive);

        std::fs::write(&current, b"header\nreplacement\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&current)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert_eq!(
            readers.get(&file_id).unwrap().get_file_position(),
            0,
            "a symlink alias to a relocated spelling must not resume at the archive offset"
        );
    }

    #[tokio::test]
    async fn idle_copy_handoff_does_not_recover_an_outside_glob_hardlink_alias() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let copy = directory.path().join("copy.log");
        let alias = directory.path().join("outside.txt");
        std::fs::write(&current, b"header\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), copy.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch.len(), 1);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            first_batch.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_batch[0].end_offset);
        watcher.deactivate().await;
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::hard_link(&current, &alias).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&current)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"shared-tail\n"))
            .unwrap();
        std::fs::copy(&current, &copy).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let mut lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            read_watcher_batch(watcher, fingerprint, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
        }
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.text == b"shared-tail"[..])
                .count(),
            1,
            "the original inode and its copy must not both emit their shared tail"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notify_wakeup_matches_canonical_file_path() {
        let directory = tempfile::tempdir().unwrap();
        let real_path = directory.path().join("real.log");
        let alias_path = directory.path().join("alias.log");
        std::fs::write(&real_path, b"line\n").unwrap();
        std::os::unix::fs::symlink(&real_path, &alias_path).unwrap();

        let canonical_path = std::fs::canonicalize(&real_path).unwrap();
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([alias_path]);
        wakeup.resolve_canonical_paths().await;

        assert!(
            wakeup.names(&canonical_path, Some(&canonical_path)),
            "a canonical notify path must match a watcher reached through a symlink alias"
        );
    }

    /// Regression test for a bug found in review: the full pass repositioned a rewritten file's
    /// reader *before* `rekey_watcher` checked whether the new fingerprint was already owned. When it
    /// was, the rekey was refused but the reader had already been rewound onto the rewritten content
    /// while still filed under the old key -- it would emit those lines under the wrong identity, and
    /// the full pass could hand the same fingerprint to the other file, duplicating them.
    ///
    /// Asserted as the ordering invariant the fix establishes: the occupancy test is a pure map
    /// lookup, so it must be answerable before any reader is touched. Driving this through
    /// `discover` cannot reach the branch -- a new fingerprint that is already tracked takes the
    /// "already tracked" path instead, and the collision only arises when the other watcher acquires
    /// that key later in the same pass.
    #[tokio::test]
    async fn an_occupied_fingerprint_is_detected_before_any_reader_is_touched() {
        let directory = tempfile::tempdir().unwrap();
        let owner = directory.path().join("owner.log");
        let rewritten = directory.path().join("rewritten.log");
        std::fs::write(&owner, b"owner\n").unwrap();
        std::fs::write(&rewritten, b"rewritten\n").unwrap();

        let occupied_key = FileFingerprint::DevInode(1, 1);
        let stale_key = FileFingerprint::DevInode(2, 2);
        let make = |path: PathBuf| async move {
            FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                true,
            )
            .await
            .unwrap()
        };
        let mut watcher = make(rewritten.clone()).await;
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let offset_before = watcher.get_file_position();
        assert!(offset_before > 0, "test setup needs a consumed reader");

        let mut fp_map =
            ReaderRegistry::from([(occupied_key, make(owner).await), (stale_key, watcher)]);

        // The guard the fix adds, evaluated against the same state the full pass would see.
        let collision_is_known_upfront =
            stale_key != occupied_key && fp_map.contains_key(&occupied_key);
        assert!(
            collision_is_known_upfront,
            "the collision must be decidable from the map alone, before any I/O"
        );

        // With the collision known, no reader is repositioned and the refusal is what
        // `rekey_watcher` independently reports.
        assert!(
            !rekey_watcher(
                &mut fp_map,
                &CheckpointsView::default(),
                stale_key,
                occupied_key
            ),
            "rekeying onto an occupied fingerprint must be refused"
        );
        assert_eq!(
            fp_map
                .get(&stale_key)
                .expect("the refused watcher stays under its old key")
                .get_file_position(),
            offset_before,
            "the refused watcher's reader must be exactly where it was"
        );
    }

    /// Regression test for a bug found in review: the symlinked-root check required the symlink to
    /// sit in the include pattern's leading *literal* prefix. An include like `*/**/*.log` has the
    /// prefix `.`, which canonicalizes to itself, so a wildcard component traversing a symlink was
    /// never recognised. A backend reporting physical paths (`FSEvents`) then matched no spelling
    /// and no root, and the event was dropped as accounted for -- leaving the file unread until the
    /// reconciliation backstop.
    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_pass_defers_for_a_symlink_under_a_wildcard_glob_component() {
        let directory = tempfile::tempdir().unwrap();
        // The physical tree the symlink points into, deliberately outside the include root.
        let physical = directory.path().join("physical");
        std::fs::create_dir(&physical).unwrap();
        let physical_file = physical.join("app.log");
        std::fs::write(&physical_file, b"line\n").unwrap();

        // The include root, whose *wildcard* component is the symlink.
        let include_root = directory.path().join("include");
        std::fs::create_dir(&include_root).unwrap();
        std::os::unix::fs::symlink(&physical, include_root.join("linked")).unwrap();

        // `<include>/*/*.log`: the leading literal prefix is `<include>`, which is a real directory
        // and canonicalizes to itself, so the old prefix-only test found no symlink.
        let pattern = include_root.join("*").join("*.log");
        let paths_provider = crate::paths_provider::Glob::new(
            &[pattern],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        // What FSEvents would report: the physical path, matching neither spelling of the include.
        let mut fp_map = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let accounted_for = file_server
            .discover_changed_paths(
                &HashSet::from([physical_file.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        assert!(
            !accounted_for,
            "a physical path reached through a symlinked wildcard component must defer to a full \
             glob pass, not be discarded as accounted for"
        );
    }

    /// Regression test for a bug found in review: the child-link search read only the literal root's
    /// immediate entries, so a recursive `**` include whose symlink sits below a *real* subdirectory
    /// was missed -- the event was discarded as accounted for and the file waited for the backstop.
    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_pass_defers_for_a_symlink_nested_under_a_recursive_glob() {
        let directory = tempfile::tempdir().unwrap();
        let physical = directory.path().join("physical");
        std::fs::create_dir(&physical).unwrap();
        let physical_file = physical.join("app.log");
        std::fs::write(&physical_file, b"line\n").unwrap();

        // The link sits two levels below the literal root, under a genuine directory.
        let include_root = directory.path().join("include");
        let real_subdirectory = include_root.join("service");
        std::fs::create_dir_all(&real_subdirectory).unwrap();
        std::os::unix::fs::symlink(&physical, real_subdirectory.join("linked")).unwrap();

        let pattern = include_root.join("**").join("*.log");
        let paths_provider = crate::paths_provider::Glob::new(
            &[pattern],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut fp_map = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let accounted_for = file_server
            .discover_changed_paths(
                &HashSet::from([physical_file]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        assert!(
            !accounted_for,
            "a physical path reached through a symlink nested under a recursive wildcard must \
             defer to a full glob pass"
        );
    }

    /// The looser symlinked-root test must not make every unrelated file force a full pass: that
    /// sweep is the O(N)-per-event cost the targeted pass exists to avoid.
    #[tokio::test]
    async fn targeted_pass_still_discards_an_excluded_sibling_without_a_full_pass() {
        let directory = tempfile::tempdir().unwrap();
        let included = directory.path().join("app.log");
        std::fs::write(&included, b"line\n").unwrap();
        // A sibling in the same watched directory that the include pattern does not match.
        let excluded = directory.path().join("notes.txt");
        std::fs::write(&excluded, b"text\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut fp_map = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let accounted_for = file_server
            .discover_changed_paths(
                &HashSet::from([excluded]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        assert!(
            accounted_for,
            "an excluded sibling must be settled by spelling alone, without forcing a full pass"
        );
    }

    #[tokio::test]
    async fn notify_wakeup_canonicalizes_only_new_paths_and_retries_missing_paths() {
        let directory = tempfile::tempdir().unwrap();
        let existing_path = directory.path().join("existing.log");
        let missing_path = directory.path().join("missing.log");
        std::fs::write(&existing_path, b"line\n").unwrap();

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([existing_path.clone()]);
        wakeup.resolve_canonical_paths().await;
        assert!(
            wakeup.canonical_paths_pending.is_empty(),
            "a successfully canonicalized path should leave the pending delta"
        );

        wakeup.add_paths([existing_path.clone()]);
        assert!(
            wakeup.canonical_paths_pending.is_empty(),
            "repeated events for a resolved path must not enqueue another canonicalization"
        );

        wakeup.add_paths([missing_path.clone()]);
        wakeup.resolve_canonical_paths().await;
        assert!(
            wakeup.canonical_paths_pending.is_empty(),
            "a failed canonicalization must leave the per-event pending delta"
        );
        assert!(
            wakeup.canonical_paths_retry.contains(&missing_path),
            "a path that disappeared during a rename must remain retryable"
        );

        std::fs::write(&missing_path, b"line\n").unwrap();
        wakeup.retry_canonical_paths().await;
        assert!(!wakeup.canonical_paths_retry.contains(&missing_path));
        assert!(
            wakeup
                .canonical_paths
                .contains(&std::fs::canonicalize(&missing_path).unwrap())
        );
    }

    #[tokio::test]
    async fn canceled_canonicalization_keeps_paths_pending_for_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"line\n").unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([path.clone()]);
        wakeup.canonical_paths_resolution_started = Some(Arc::clone(&started));
        wakeup.canonical_paths_resolution_gate = Some(gate);

        let mut resolving = Box::pin(wakeup.resolve_canonical_paths());
        tokio::select! {
            () = &mut resolving => panic!("the test gate should hold canonicalization"),
            () = started.notified() => {},
        }
        drop(resolving);

        assert!(
            wakeup.canonical_paths_pending.contains(&path),
            "a canceled debounce drain must leave its paths eligible for the batch-end retry"
        );
        wakeup.retry_canonical_paths().await;
        assert!(!wakeup.canonical_paths_pending.contains(&path));
        assert!(
            wakeup
                .canonical_paths
                .contains(&std::fs::canonicalize(&path).unwrap()),
            "the batch-end retry must resolve a path left in flight by cancellation"
        );
    }

    #[derive(Clone)]
    struct NoopEmitter;

    impl file_source_common::FileSourceInternalEvents for NoopEmitter {
        fn emit_file_added(&self, _path: &Path) {}
        fn emit_file_resumed(&self, _path: &Path, _file_position: u64) {}
        fn emit_file_watch_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_unwatched(
            &self,
            _path: &Path,
            _reached_eof: bool,
            _bytes_unread: Option<u64>,
        ) {
        }
        fn emit_file_deleted(&self, _path: &Path) {}
        fn emit_file_delete_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_fingerprint_read_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_checkpointed(&self, _count: usize, _duration: Duration) {}
        fn emit_file_checksum_failed(&self, _path: &Path) {}
        fn emit_file_checkpoint_write_error(&self, _error: std::io::Error) {}
        fn emit_files_open(&self, _count: usize) {}
        fn emit_files_idle(&self, _count: usize) {}
        fn emit_path_globbing_failed(&self, _path: &Path, _error: &std::io::Error) {}
        fn emit_file_line_too_long(&self, _buf: &bytes::BytesMut, _max_size: usize, _size: usize) {}
    }

    #[derive(Clone)]
    struct ChecksumFailedCounter(Arc<std::sync::atomic::AtomicUsize>);

    impl file_source_common::FileSourceInternalEvents for ChecksumFailedCounter {
        fn emit_file_added(&self, _path: &Path) {}
        fn emit_file_resumed(&self, _path: &Path, _file_position: u64) {}
        fn emit_file_watch_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_unwatched(
            &self,
            _path: &Path,
            _reached_eof: bool,
            _bytes_unread: Option<u64>,
        ) {
        }
        fn emit_file_deleted(&self, _path: &Path) {}
        fn emit_file_delete_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_fingerprint_read_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_checkpointed(&self, _count: usize, _duration: Duration) {}
        fn emit_file_checksum_failed(&self, _path: &Path) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn emit_file_checkpoint_write_error(&self, _error: std::io::Error) {}
        fn emit_files_open(&self, _count: usize) {}
        fn emit_files_idle(&self, _count: usize) {}
        fn emit_path_globbing_failed(&self, _path: &Path, _error: &std::io::Error) {}
        fn emit_file_line_too_long(&self, _buf: &bytes::BytesMut, _max_size: usize, _size: usize) {}
    }

    fn watcher_position_after(fp_map: &ReaderRegistry, key: FileFingerprint) -> Option<u64> {
        fp_map.get(&key).map(FileWatcher::get_file_position)
    }

    async fn idle_test_reader(path: PathBuf) -> FileWatcher {
        let mut watcher = FileWatcher::new(
            path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        assert!(watcher.is_idle());
        watcher
    }

    fn count_readers_with_identity(
        readers: &mut ReaderRegistry,
        identity: crate::file_watcher::FileIdentity,
    ) -> usize {
        readers
            .reading_mut()
            .filter(|(_, watcher)| watcher.identity() == Some(identity))
            .count()
    }

    fn test_file_server(
        paths_provider: crate::paths_provider::Glob<NoopEmitter>,
        data_dir: PathBuf,
    ) -> FileServer<crate::paths_provider::Glob<NoopEmitter>, NoopEmitter> {
        test_file_server_with_emitter(paths_provider, data_dir, NoopEmitter)
    }

    fn test_file_server_with_emitter<E: file_source_common::FileSourceInternalEvents>(
        paths_provider: crate::paths_provider::Glob<NoopEmitter>,
        data_dir: PathBuf,
        emitter: E,
    ) -> FileServer<crate::paths_provider::Glob<NoopEmitter>, E> {
        FileServer {
            paths_provider,
            max_read_bytes: 1024 * 1024,
            ignore_checkpoints: true,
            read_from: ReadFrom::Beginning,
            ignore_before: None,
            max_line_bytes: 1024,
            line_delimiter: Bytes::from_static(b"\n"),
            data_dir,
            glob_minimum_cooldown: Duration::from_secs(1),
            fingerprinter: Fingerprinter::new(
                file_source_common::FingerprintStrategy::FirstLinesChecksum {
                    ignored_header_bytes: 0,
                    lines: 1,
                },
                1024,
                true,
            ),
            oldest_first: false,
            remove_after: None,
            emitter,
            rotate_wait: Duration::from_secs(3600),
            discovery_mode: FileDiscoveryMode::PollingOnly,
            reconcile_interval: Duration::from_secs(1),
            idle_timeout: Some(Duration::from_secs(60)),
        }
    }

    async fn fingerprint(
        server: &mut FileServer<crate::paths_provider::Glob<NoopEmitter>, NoopEmitter>,
        path: &Path,
    ) -> FileFingerprint {
        server
            .fingerprinter
            .fingerprint_or_emit(
                path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the file must fingerprint")
    }

    #[tokio::test]
    async fn full_discovery_emits_reader_count_gauges_once_per_batch() {
        let directory = tempfile::tempdir().unwrap();
        for (name, contents) in [
            ("a.log", b"alpha\n".as_slice()),
            ("b.log", b"beta\n".as_slice()),
            ("c.log", b"gamma\n".as_slice()),
        ] {
            std::fs::write(directory.path().join(name), contents).unwrap();
        }

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let emitter = OpenIdleCountingEmitter {
            open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            idle: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            open_emissions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let mut server = test_file_server_with_emitter(
            paths_provider,
            directory.path().to_path_buf(),
            emitter.clone(),
        );
        let mut readers = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &CheckpointsView::default(),
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert_eq!(readers.len(), 3);
        assert_eq!(emitter.open.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(emitter.idle.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            emitter
                .open_emissions
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "reader-count gauges should be emitted once after the discovery batch"
        );
    }

    fn notify_wakeup_with_scan_counter() -> (NotifyWakeup, Arc<std::sync::atomic::AtomicUsize>) {
        let event_identity_scans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakeup = NotifyWakeup {
            event_identity_scans: Some(event_identity_scans.clone()),
            ..NotifyWakeup::default()
        };
        (wakeup, event_identity_scans)
    }

    fn notify_wakeup_with_tree_scan_counter() -> (NotifyWakeup, Arc<std::sync::atomic::AtomicUsize>)
    {
        let rename_tree_identity_scans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakeup = NotifyWakeup {
            rename_tree_identity_scans: Some(rename_tree_identity_scans.clone()),
            ..NotifyWakeup::default()
        };
        (wakeup, rename_tree_identity_scans)
    }

    /// Regression test for a review finding: rotation replaces the file at a tracked path, and
    /// reopening there abandoned the inode the reader still held -- losing records it had not read
    /// yet, and the unterminated one in its buffer.
    #[tokio::test]
    async fn a_replaced_path_drains_the_old_inode_before_repointing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        // Written after the reader caught up, then rotated away before discovery runs. These bytes
        // exist only on the old inode.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded\n"))
            .unwrap();
        std::fs::rename(&path, directory.path().join("app.log.1")).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();

        let checkpoints = CheckpointsView::default();
        let mut lines = Vec::new();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(lines.is_empty(), "discovery must not read the rotated tail");
        for (&file_id, watcher) in fp_map.reading_mut().filter(|(_, watcher)| watcher.retired) {
            read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.finish_reader(watcher.generation(), watcher.get_file_position());
        }
        let texts: Vec<_> = lines
            .iter()
            .map(|line| String::from_utf8_lossy(&line.text).into_owned())
            .collect();
        assert!(
            texts.iter().any(|text| text == "stranded"),
            "the rotated-away inode must be drained before the reader moves, got {texts:?}"
        );
        // The pass marks watchers unfindable before discovery, and reaching EOF while unfindable is
        // how `read_line` recognises a deleted file -- so draining must not retire the watcher that
        // was just pointed at the replacement.
        assert!(
            fp_map.values().all(|watcher| !watcher.dead()),
            "the repointed watcher must survive the drain, or the replacement is never read"
        );
    }

    /// A replacement can remain too short for fingerprinting for several passes. That must not
    /// take the active reader's old descriptor away before the fingerprint becomes available.
    #[allow(
        clippy::too_many_lines,
        reason = "Scenario tests keep setup, actions and assertions in one place."
    )]
    #[tokio::test]
    async fn a_short_replacement_drains_the_old_inode_before_repointing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"header\nold baseline\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(old_file_id, watcher)]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded\n"))
            .unwrap();
        std::fs::rename(&path, &archive).unwrap();
        // One line is insufficient for the two-line fingerprint strategy, so the replacement is
        // discovered before its fingerprint is complete.
        std::fs::write(&path, b"new header\n").unwrap();

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_file_id), fp_map[&old_file_id].generation(), 0);
        let mut lines = Vec::new();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(lines.is_empty(), "discovery only opens the replacement");
        for (&file_id, watcher) in fp_map.reading_mut().filter(|(_, watcher)| watcher.retired) {
            read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.finish_reader(watcher.generation(), watcher.get_file_position());
        }
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"stranded"[..]],
            "the old inode must be drained even while the replacement is too short to fingerprint"
        );
        let watcher = fp_map
            .get(&old_file_id)
            .expect("the watcher remains tracked until the replacement fingerprints");
        assert!(
            watcher.path_has_tracked_identity().await,
            "the reader must be repointed only after the old inode was drained"
        );
        let drained_position = lines[0].end_offset;
        let drained_generation = lines[0].generation;
        assert_eq!(checkpoints.get(old_file_id), Some(drained_position));
        assert_eq!(checkpoints.get_acknowledged(old_file_id), Some(0));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"second line\n"))
            .unwrap();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert!(!fp_map.contains_key(&old_file_id));
        checkpoints.acknowledge_reader(drained_generation, drained_position);
        assert_eq!(
            checkpoints.get_acknowledged(old_file_id),
            Some(drained_position)
        );
        assert_eq!(checkpoints.get(*fp_map.keys().next().unwrap()), Some(0));
    }

    #[tokio::test]
    async fn a_same_fingerprint_replacement_also_drains_before_repointing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"header\nold tail\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded\n"))
            .unwrap();
        std::fs::rename(&path, &archive).unwrap();
        // The first fingerprint line intentionally remains the same, so the replacement keeps the
        // old fingerprint and reaches the same-key branch in `discover`.
        std::fs::write(&path, b"header\nnew tail\n").unwrap();

        let checkpoints = CheckpointsView::default();
        let mut lines = Vec::new();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(lines.is_empty(), "discovery must not consume either reader");
        for (&file_id, watcher) in fp_map.reading_mut().filter(|(_, watcher)| watcher.retired) {
            read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
        }
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, b"stranded"[..]);
        let watcher = fp_map
            .get_mut(&file_id)
            .expect("the watcher remains tracked");
        assert!(watcher.path_has_tracked_identity().await);
        assert_eq!(
            watcher
                .read_line()
                .await
                .unwrap()
                .raw_line
                .expect("the replacement must be read from its beginning")
                .bytes,
            "header"
        );
    }

    #[tokio::test]
    async fn an_included_archive_is_reactivated_before_its_same_fingerprint_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"header\nold tail\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[archive.clone(), path.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let key = server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the original must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        assert!(watcher.is_idle());
        let generation = watcher.generation();
        let mut readers = ReaderRegistry::from([(key, watcher)]);
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(key), generation, readers[&key].get_file_position());
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        std::fs::rename(&path, &archive).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded\n"))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(60)),
            )
            .unwrap();
        std::fs::write(&path, b"header\nnew tail\n").unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let mut lines = Vec::new();
        for (&file_id, watcher) in readers.reading_mut().filter(|(_, watcher)| watcher.retired) {
            assert_eq!(watcher.path, archive);
            read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
        }
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"stranded"[..]],
            "the included archive tail must be drained before its reader is retired"
        );
    }

    /// Regression test for the GitHub review finding: a large rotated tail must be drained in
    /// bounded batches rather than accumulated in the discovery pass's shared `lines` vector.
    #[tokio::test]
    async fn a_rotation_drain_is_bounded_and_resumable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"first\n").unwrap();

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        assert!(watcher.read_line().await.unwrap().raw_line.is_none());

        // Both records are on the inode that is about to be rotated away. The first bounded pass
        // must leave the second one on the descriptor so it can be emitted by the next pass.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded-one\nok\n"))
            .unwrap();
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();

        let old_file_id = FileFingerprint::DevInode(0, 0);
        let mut lines = Vec::new();
        watcher.retired = true;
        watcher.mark_found();
        let first = read_watcher_batch(&mut watcher, old_file_id, &mut lines, 8, |_| {})
            .await
            .unwrap();

        assert!(
            first > 8,
            "the first pass must stop after its byte budget, got {first:?}"
        );
        assert_eq!(
            lines.len(),
            1,
            "one bounded batch should contain one record"
        );
        assert!(
            !watcher.path_has_tracked_identity().await,
            "the watcher must remain attached to the old inode while its tail is pending"
        );

        let second = read_watcher_batch(&mut watcher, old_file_id, &mut lines, 8, |_| {})
            .await
            .unwrap();

        assert!(
            second <= 8 && watcher.dead(),
            "the next pass must finish the old inode"
        );
        assert_eq!(
            lines.len(),
            2,
            "the old inode's complete tail must be preserved"
        );
        assert!(!watcher.path_has_tracked_identity().await);
    }

    /// The discovery caller must not rekey a watcher whose bounded drain stopped early: the
    /// next pass has to find the same old reader and continue from its current offset.
    #[tokio::test]
    async fn a_pending_rotation_drain_keeps_the_old_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.max_read_bytes = 8;

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(old_file_id, watcher)]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded-one\nok\n"))
            .unwrap();
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();

        let replacement_file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the replacement must fingerprint");
        assert_ne!(old_file_id, replacement_file_id);

        let checkpoints = CheckpointsView::default();
        let mut lines = Vec::new();
        let first = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(first.keep_notify_discovery);
        assert!(lines.is_empty());
        assert!(!fp_map.contains_key(&old_file_id));
        assert!(fp_map.contains_key(&replacement_file_id));
        for (&file_id, watcher) in fp_map.reading_mut().filter(|(_, watcher)| watcher.retired) {
            read_watcher_batch(watcher, file_id, &mut lines, 8, |_| {})
                .await
                .unwrap();
            assert!(!watcher.dead());
        }
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].file_id, old_file_id);

        lines.clear();
        let second = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(second.keep_notify_discovery);
        assert!(lines.is_empty());
        for (&file_id, watcher) in fp_map.reading_mut().filter(|(_, watcher)| watcher.retired) {
            read_watcher_batch(watcher, file_id, &mut lines, 8, |_| {})
                .await
                .unwrap();
            assert!(watcher.dead());
        }
        assert_eq!(lines.len(), 1);
        assert!(!fp_map.contains_key(&old_file_id));
        assert!(fp_map.contains_key(&replacement_file_id));
        assert_eq!(lines[0].text, &b"ok"[..]);
    }

    /// Regression test for a review finding: draining marks the watcher found so reaching EOF is not
    /// read as a deletion, but a failed reopen left it that way -- still "found" on an inode it no
    /// longer describes, where `remove_after` would unlink whatever now occupies its old path.
    #[tokio::test]
    async fn a_failed_repoint_leaves_the_watcher_unfindable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.prepare_for_discovery();

        // The replacement is gone by the time the reopen runs, as it would be if it were removed in
        // the window after fingerprinting it.
        let missing = directory.path().join("vanished.log");
        let repointed = watcher.update_path(missing).await;

        assert!(
            repointed.is_err(),
            "the reopen must fail for this to mean anything"
        );
        assert!(
            !watcher.file_findable(),
            "a failed repoint must leave the watcher unfindable, as the pass left it"
        );
    }

    /// Regression test for a review finding: a file rotated out of the include patterns is
    /// recovered by identity, and `remove_after` then unlinked it -- deleting an archive the
    /// configuration never selected.
    #[tokio::test]
    async fn remove_after_does_not_delete_a_path_outside_the_glob() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("app.log.1");
        std::fs::write(&archive, b"rotated\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);

        let mut watcher = FileWatcher::new(
            archive.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        // Recovered by identity at a path no include pattern matches.
        watcher.mark_path_outside_glob();

        let mut fp_map = ReaderRegistry::from([(FileFingerprint::DevInode(0, 0), watcher)]);
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &NotifyWakeup::default())
            .await;

        assert!(
            archive.exists(),
            "remove_after must not unlink a path outside the include patterns"
        );
        assert!(
            fp_map.values().all(crate::file_watcher::FileWatcher::dead),
            "the watcher must still retire, or the path is reconsidered forever"
        );
    }

    /// A timer-only removal pass must revalidate the file first, because a delayed or dropped
    /// notify event can leave new data on disk after the last idle poll.
    #[tokio::test]
    async fn idle_removal_rechecks_for_new_data_before_deleting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        assert!(watcher.is_idle());
        let file_id = fingerprint(&mut file_server, &path).await;
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"second\n"))
            .unwrap();

        let mut lines = Vec::new();
        file_server
            .remove_idle_watchers_due(&mut fp_map, &mut lines)
            .await;

        assert!(path.exists(), "new data must cancel timer-only removal");
        assert!(lines.is_empty());
        let watcher = fp_map.get_mut(&file_id).expect("watcher is retained");
        assert!(!watcher.dead());
        assert!(
            watcher.is_active(),
            "the changed idle watcher must reactivate"
        );
        assert_eq!(
            watcher
                .read_line()
                .await
                .unwrap()
                .raw_line
                .expect("the appended line must remain readable")
                .bytes,
            b"second"[..]
        );
    }

    #[tokio::test]
    async fn idle_identity_probe_failures_retry_in_polling_and_timer_paths() {
        async fn exercise(timer_recheck: bool) {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("app.log");
            let archive = directory.path().join("app.log.1");
            std::fs::write(&path, b"original\n").unwrap();

            let paths_provider = crate::paths_provider::Glob::new(
                &[directory.path().join("*.log")],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
            server.remove_after = Some(Duration::ZERO);

            let mut watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                true,
            )
            .await
            .unwrap();
            assert!(watcher.read_line().await.unwrap().raw_line.is_some());
            watcher.deactivate().await;
            let file_id = fingerprint(&mut server, &path).await;
            let mut readers = ReaderRegistry::from([(file_id, watcher)]);

            std::fs::rename(&path, &archive).unwrap();
            std::fs::write(&path, b"new-data-xxxx\n").unwrap();
            let replacement_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

            let mut lines = Vec::new();
            if timer_recheck {
                server
                    .remove_idle_watchers_due(&mut readers, &mut lines)
                    .await;
            } else {
                server
                    .poll_idle_watchers(&mut readers, &mut lines, &NotifyWakeup::default())
                    .await;
            }
            assert!(readers.get(&file_id).unwrap().is_idle());

            std::fs::remove_file(&path).unwrap();
            std::fs::rename(&archive, &path).unwrap();
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"tail\n"))
                .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(replacement_mtime))
                .unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                replacement_mtime,
                "the retry must be required even when size and mtime match the failed probe"
            );
            tokio::time::sleep(IDLE_REMOVAL_RETRY_INTERVAL).await;

            if timer_recheck {
                server
                    .remove_idle_watchers_due(&mut readers, &mut lines)
                    .await;
            } else {
                server
                    .poll_idle_watchers(&mut readers, &mut lines, &NotifyWakeup::default())
                    .await;
            }

            let watcher = readers.get_mut(&file_id).unwrap();
            assert!(
                watcher.is_active(),
                "the original reader must retry (timer_recheck={timer_recheck})"
            );
            assert_eq!(
                watcher
                    .read_line()
                    .await
                    .unwrap()
                    .raw_line
                    .expect("the append must remain readable")
                    .bytes,
                b"tail"[..]
            );
        }

        let polling_result = tokio::spawn(exercise(false)).await;
        let timer_result = tokio::spawn(exercise(true)).await;
        assert!(
            polling_result.is_ok(),
            "idle polling must retry after an identity-probe failure"
        );
        assert!(
            timer_result.is_ok(),
            "timer rechecks must retry after an identity-probe failure"
        );
    }

    /// The removal timer can be the first to see an in-place rewrite. Resuming at the saved offset
    /// would start in the middle of the new content, so only discovery may reposition the reader.
    #[tokio::test]
    async fn timer_recheck_defers_an_in_place_rewrite_to_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"old\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);
        let mut small = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::default();
        let mut lines = Vec::new();
        let _ = file_server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        for watcher in readers.values_mut() {
            while watcher.read_line().await.unwrap().raw_line.is_some() {}
            watcher.deactivate().await;
            assert!(watcher.is_idle());
        }

        // Opening for write keeps the inode, and the new content already exceeds the old offset.
        std::fs::write(&path, b"new-a\nnew-b\n").unwrap();
        file_server
            .remove_idle_watchers_due(&mut readers, &mut lines)
            .await;

        assert!(path.exists(), "the rewritten file must not be removed");
        assert!(lines.is_empty());
        assert!(
            readers.values().all(FileWatcher::is_idle),
            "the timer must leave the rewrite to discovery"
        );

        let _ = file_server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        file_server
            .poll_idle_watchers(&mut readers, &mut lines, &NotifyWakeup::default())
            .await;
        let watcher = readers.values_mut().next().expect("the reader is retained");
        let mut read = Vec::new();
        while let Some(line) = watcher.read_line().await.unwrap().raw_line {
            read.push(line.bytes);
        }
        assert_eq!(read, [&b"new-a"[..], &b"new-b"[..]]);
    }

    #[tokio::test]
    async fn timer_recheck_does_not_reactivate_an_outside_glob_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"original\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        std::fs::rename(&path, &archive).unwrap();
        watcher
            .update_path_if_same_identity(archive.clone())
            .await
            .unwrap();
        watcher.mark_path_outside_glob();

        let file_id = FileFingerprint::DevInode(0, 0);
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        // Renamed over the archive rather than removed and recreated, which on ext4 often reuses
        // the freed inode and makes the replacement the same file as far as identity can tell.
        let staged = directory.path().join("replacement.tmp");
        std::fs::write(&staged, b"excluded replacement\n").unwrap();
        std::fs::rename(&staged, &archive).unwrap();

        let mut lines = Vec::new();
        file_server
            .remove_idle_watchers_due(&mut fp_map, &mut lines)
            .await;

        let watcher = fp_map.get(&file_id).unwrap();
        assert!(watcher.is_idle());
        assert!(!watcher.dead());
        assert!(lines.is_empty());
    }

    #[tokio::test]
    async fn timer_recheck_defers_an_in_glob_replacement_to_rotation_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"original\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        let old_position = watcher.get_file_position();
        watcher.deactivate().await;
        assert!(watcher.is_idle());
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), watcher.generation(), old_position);
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::rename(&path, &archive).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"tail\n"))
            .unwrap();
        std::fs::write(&path, b"replacement content\n").unwrap();

        let mut lines = Vec::new();
        file_server
            .remove_idle_watchers_due(&mut readers, &mut lines)
            .await;
        for (&file_id, watcher) in &mut readers {
            if watcher.take_reader_restarted() {
                restart_watcher_checkpoint(watcher, &checkpoints, file_id);
            }
        }

        assert_eq!(
            checkpoints.get(old_key),
            Some(old_position),
            "timer recovery must keep the archived reader's checkpoint intact"
        );
        let _ = file_server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(
            readers.get(&old_key).map(|watcher| watcher.path.as_path()),
            Some(archive.as_path()),
            "the next discovery pass must hand the old reader to its archive"
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "The regression covers both idle recheck paths through archive discovery."
    )]
    async fn idle_reactivation_preserves_copytruncate_checkpoint_for_later_archive() {
        #[allow(
            clippy::too_many_lines,
            reason = "The scenario keeps reactivation, discovery, and checkpoint assertions together."
        )]
        async fn exercise(timer_recheck: bool) {
            let directory = tempfile::tempdir().unwrap();
            let current = directory.path().join("a-current.log");
            let archive = directory.path().join("z-archive.log");
            let original = b"old-header\nold-tail\n";
            std::fs::write(&current, original).unwrap();

            let paths_provider = crate::paths_provider::Glob::new(
                &[current.clone(), archive.clone()],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
            server.remove_after = Some(Duration::ZERO);
            server.ignore_checkpoints = false;
            server.fingerprinter = Fingerprinter::new(
                file_source_common::FingerprintStrategy::FirstLinesChecksum {
                    ignored_header_bytes: 0,
                    lines: 1,
                },
                1024,
                true,
            );
            let mut known_small_files = file_source_common::KnownSmallFiles::default();
            let old_key = server
                .fingerprinter
                .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
                .await
                .expect("the original file must fingerprint");
            let mut watcher = FileWatcher::new(
                current.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            let generation = watcher.generation();
            let checkpoints = CheckpointsView::default();
            checkpoints.register_reader(Some(old_key), generation, 0);
            let mut initial_lines = Vec::new();
            read_watcher_batch(
                &mut watcher,
                old_key,
                &mut initial_lines,
                usize::MAX,
                |_| {},
            )
            .await
            .unwrap();
            let old_position = watcher.get_file_position();
            checkpoints.record_read(
                generation,
                old_position,
                initial_lines.last().map(|line| line.end_offset),
            );
            for line in &initial_lines {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
            }
            assert_eq!(old_position, original.len() as u64);
            watcher.deactivate().await;
            let mut readers = ReaderRegistry::from([(old_key, watcher)]);

            std::fs::copy(&current, &archive).unwrap();
            std::fs::write(&current, b"new\n").unwrap();
            let new_key = server
                .fingerprinter
                .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
                .await
                .expect("the rewritten file must fingerprint");
            assert_ne!(old_key, new_key);

            let mut lines = Vec::new();
            if timer_recheck {
                server
                    .remove_idle_watchers_due(&mut readers, &mut lines)
                    .await;
            } else {
                server
                    .poll_idle_watchers(&mut readers, &mut lines, &NotifyWakeup::default())
                    .await;
            }
            assert_eq!(
                readers.get(&old_key).unwrap().is_idle(),
                timer_recheck,
                "only the timer leaves the rewritten file to discovery"
            );
            restart_reactivated_watchers(&mut readers, &checkpoints);

            let _ = server
                .discover(
                    &mut readers,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await;

            let archive_reader = readers
                .get(&old_key)
                .expect("the old fingerprint must remain available for the archive");
            assert_eq!(archive_reader.path, archive);
            assert_eq!(
                archive_reader.get_file_position(),
                old_position,
                "the copied archive must resume after its acknowledged prefix"
            );
            assert!(
                !checkpoints.reader_needs_fingerprint(readers.get(&new_key).unwrap().generation()),
                "discovery must bind the restarted current-file generation"
            );

            if timer_recheck {
                server
                    .poll_idle_watchers(&mut readers, &mut lines, &NotifyWakeup::default())
                    .await;
                restart_reactivated_watchers(&mut readers, &checkpoints);
            }
            for (&fingerprint, watcher) in readers.reading_mut() {
                let mut batch = Vec::new();
                read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                    .await
                    .unwrap();
                lines.extend(batch);
            }
            assert_eq!(
                lines
                    .iter()
                    .map(|line| line.text.as_ref())
                    .collect::<Vec<_>>(),
                vec![&b"new"[..]],
                "the current rewrite must emit, while the acknowledged archive prefix stays skipped"
            );
        }

        exercise(true).await;
        exercise(false).await;
    }

    #[tokio::test]
    async fn idle_removal_flushes_a_buffered_partial_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let partial_record = b"unterminated record";
        std::fs::write(&path, [b"complete\n".as_slice(), partial_record].concat()).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
            b"complete".as_slice()
        );
        assert!(
            watcher.read_line().await.unwrap().raw_line.is_none(),
            "the unterminated bytes must stay buffered until the file is retired"
        );
        watcher.deactivate().await;
        assert!(watcher.is_idle());

        let file_id = FileFingerprint::DevInode(0, 0);
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &NotifyWakeup::default())
            .await;

        assert!(!path.exists(), "remove_after should delete the idle file");
        assert!(fp_map.get(&file_id).unwrap().dead());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.as_ref(), partial_record);
        let partial_start = b"complete\n".len() as u64;
        assert_eq!(lines[0].start_offset, partial_start);
        assert_eq!(
            lines[0].end_offset,
            partial_start + partial_record.len() as u64
        );
    }

    /// A failed metadata/removal attempt must not leave an expired idle watcher making the main
    /// loop's sleep duration zero on every iteration.
    #[tokio::test]
    async fn failed_idle_removal_is_backed_off() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.remove_after = Some(Duration::ZERO);

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        std::fs::remove_file(&path).unwrap();

        let file_id = FileFingerprint::DevInode(0, 0);
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let mut lines = Vec::new();
        file_server
            .remove_idle_watchers_due(&mut fp_map, &mut lines)
            .await;

        assert!(
            file_server
                .next_idle_removal_delay(&fp_map)
                .is_some_and(|delay| delay > Duration::ZERO),
            "a failed idle removal must make the main loop sleep before retrying"
        );
    }

    /// Regression test for a review finding: `reconcile_interval_secs` takes any `u64`, and a value
    /// large enough to mean "effectively never" must not reuse the already-due startup deadline.
    #[test]
    fn an_unrepresentable_interval_schedules_a_future_deadline() {
        let now = time::Instant::now();
        let current = now;

        assert_eq!(
            schedule_after(now, Duration::from_secs(5), current),
            now + Duration::from_secs(5),
            "an ordinary interval schedules normally"
        );
        assert!(
            schedule_after(now, Duration::from_secs(u64::MAX), current) > now,
            "an interval the clock cannot represent must still schedule in the future"
        );
    }

    #[test]
    fn incomplete_notify_coverage_pulls_the_polling_deadline_forward() {
        let now = time::Instant::now();
        let long_deadline = now + Duration::from_secs(300);
        let polling_interval = Duration::from_millis(500);

        assert_eq!(
            pull_forward_discovery_deadline(
                now,
                polling_interval,
                Duration::from_secs(300),
                long_deadline,
            ),
            now + polling_interval,
            "a fallback poll must not wait out the old notify reconciliation interval"
        );
        let earlier_deadline = now + Duration::from_millis(100);
        assert_eq!(
            pull_forward_discovery_deadline(
                now,
                polling_interval,
                Duration::from_secs(300),
                earlier_deadline,
            ),
            earlier_deadline,
            "switching cadence must not postpone a poll already scheduled sooner"
        );
    }

    #[test]
    fn pending_notify_deadline_caps_the_quiet_loop_sleep() {
        let now = time::Instant::now();
        let next_notify_discovery_time = now + Duration::from_millis(500);

        assert_eq!(
            file_read_sleep_duration(2_048, true, next_notify_discovery_time, now,),
            Duration::from_millis(500),
            "a pending wakeup must resume when its throttle expires, even without another event"
        );
        assert_eq!(
            file_read_sleep_duration(2_048, false, next_notify_discovery_time, now,),
            Duration::from_millis(2_048),
            "without a pending notify event the ordinary read backoff remains in effect"
        );
        assert_eq!(
            file_read_sleep_duration(2_048, true, now, now),
            Duration::ZERO,
            "an expired reconciliation deadline must wake immediately"
        );
    }

    /// Regression test for a review finding: a wakeup naming one path still statted every idle
    /// watcher, so one busy writer swept thousands of files on every event -- the per-file-per-pass
    /// cost this mode exists to remove.
    #[tokio::test]
    async fn a_named_wakeup_does_not_poll_the_files_it_does_not_name() {
        let directory = tempfile::tempdir().unwrap();
        let named = directory.path().join("busy.log");
        let unnamed = directory.path().join("quiet.log");
        std::fs::write(&named, b"first\n").unwrap();
        std::fs::write(&unnamed, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut fp_map = ReaderRegistry::new();
        for (index, path) in [&named, &unnamed].into_iter().enumerate() {
            let mut watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                true,
            )
            .await
            .unwrap();
            while watcher.read_line().await.unwrap().raw_line.is_some() {}
            watcher.deactivate().await;
            assert!(watcher.is_idle(), "test setup requires idle watchers");
            fp_map.insert(FileFingerprint::DevInode(0, index as u64), watcher);
        }

        // Both files grow, but the wakeup names only one of them.
        for path in [&named, &unnamed] {
            std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, b"second\n"))
                .unwrap();
        }
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([named.clone()]);

        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &wakeup)
            .await;

        let reactivated = |path: &Path| {
            fp_map
                .values()
                .find(|watcher| watcher.path == path)
                .expect("watcher must still be tracked")
                .is_active()
        };
        assert!(
            reactivated(&named),
            "the named file must be polled and resumed"
        );
        assert!(
            !reactivated(&unnamed),
            "a file the wakeup did not name must not be statted, let alone resumed"
        );
    }

    #[tokio::test]
    async fn a_named_event_keeps_an_idle_same_identity_watcher_findable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.discovery_mode = FileDiscoveryMode::Notify;

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        watcher.deactivate().await;
        watcher.set_file_findable(false);
        let file_id = FileFingerprint::DevInode(0, 0);
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"second\n"))
            .unwrap();
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([path]);
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &wakeup)
            .await;

        let watcher = fp_map.get_mut(&file_id).unwrap();
        assert!(watcher.file_findable());
        assert!(watcher.is_active());
        read_watcher_batch(watcher, file_id, &mut lines, 1024, |_| {})
            .await
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.as_ref(), b"second");
        assert!(!watcher.dead());
    }

    #[tokio::test]
    async fn idle_watcher_recovers_a_rotated_archive_on_a_targeted_event() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"header\npartial").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.discovery_mode = FileDiscoveryMode::Notify;

        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
            b"header".as_slice()
        );
        assert!(watcher.read_line().await.unwrap().raw_line.is_none());
        watcher.deactivate().await;
        watcher.set_file_findable(false);
        let file_id = FileFingerprint::DevInode(0, 0);
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        // The source path is replaced, while the writer keeps appending to the moved inode. Some
        // backends report this as a plain change to the source path rather than a rename event.
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"replacement\n").unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"-tail\n"))
            .unwrap();

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([path.clone()]);
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &wakeup)
            .await;

        let watcher = fp_map.get_mut(&file_id).unwrap();
        assert_eq!(watcher.path, archive);
        assert!(watcher.path_is_outside_glob());
        assert!(watcher.is_active());
        read_watcher_batch(watcher, file_id, &mut lines, 1024, |_| {})
            .await
            .unwrap();
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![b"partial-tail".as_slice()]
        );

        // Once the archive path is known, a same-path notify event must also authorize an identity
        // check; the candidate lookup intentionally excludes the watcher's current spelling.
        watcher.deactivate().await;
        watcher.set_file_findable(false);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"later-tail\n"))
            .unwrap();
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([archive.clone()]);
        let mut later_lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut later_lines, &wakeup)
            .await;

        let watcher = fp_map.get_mut(&file_id).unwrap();
        assert!(watcher.is_active());
        read_watcher_batch(watcher, file_id, &mut later_lines, 1024, |_| {})
            .await
            .unwrap();
        assert_eq!(
            later_lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![b"later-tail".as_slice()]
        );
    }

    #[tokio::test]
    async fn discover_recovers_multiple_idle_rotations_under_one_root() {
        let directory = tempfile::tempdir().unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        let rotations = [
            ("a-current.log", "a-current.log.1", b"old-a\n".as_slice()),
            ("b-current.log", "b-current.log.1", b"old-b\n".as_slice()),
        ];
        let mut old_keys = Vec::new();

        for (current_name, _, contents) in &rotations {
            let path = directory.path().join(current_name);
            std::fs::write(&path, contents).unwrap();
            let key = server
                .fingerprinter
                .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
                .await
                .unwrap();
            let mut watcher = FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            while watcher.read_line().await.unwrap().raw_line.is_some() {}
            watcher.deactivate().await;
            assert!(watcher.is_idle());
            checkpoints.register_reader(
                Some(key),
                watcher.generation(),
                watcher.get_file_position(),
            );
            readers.insert(key, watcher);
            old_keys.push(key);
        }

        for (current_name, archive_name, _) in &rotations {
            std::fs::rename(
                directory.path().join(current_name),
                directory.path().join(archive_name),
            )
            .unwrap();
            let replacement = if current_name.starts_with('a') {
                b"new-a\n".as_slice()
            } else {
                b"new-b\n".as_slice()
            };
            std::fs::write(directory.path().join(current_name), replacement).unwrap();
        }
        let replacement_keys = server
            .fingerprinter
            .fingerprint_or_emit(
                &directory.path().join("a-current.log"),
                &mut small,
                &NoopEmitter,
            )
            .await
            .unwrap();
        let second_replacement_key = server
            .fingerprinter
            .fingerprint_or_emit(
                &directory.path().join("b-current.log"),
                &mut small,
                &NoopEmitter,
            )
            .await
            .unwrap();

        let (mut wakeup, event_identity_scans) = notify_wakeup_with_scan_counter();
        wakeup.add_rename_candidates(
            rotations
                .iter()
                .map(|(_, archive_name, _)| directory.path().join(archive_name)),
        );

        let _ = server
            .discover(&mut readers, &mut small, &checkpoints, None, &wakeup)
            .await;

        assert_eq!(
            event_identity_scans.load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        for ((_, archive_name, _), old_key) in rotations.iter().zip(old_keys) {
            let watcher = readers.get(&old_key).expect("old reader remains tracked");
            assert_eq!(watcher.path, directory.path().join(archive_name));
            assert!(watcher.path_is_outside_glob());
        }
        assert!(readers.contains_key(&replacement_keys));
        assert!(readers.contains_key(&second_replacement_key));
        assert_eq!(readers.len(), 4);
    }

    #[tokio::test]
    async fn discover_refreshes_a_missing_rename_tree_once_per_root() {
        let directory = tempfile::tempdir().unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        let old_contents = [b"old-a\n".as_slice(), b"old-b\n", b"old-c\n", b"old-d\n"];

        for (index, contents) in old_contents.iter().enumerate() {
            let path = directory.path().join(format!("{index}.log"));
            std::fs::write(&path, contents).unwrap();
            let key = server
                .fingerprinter
                .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
                .await
                .unwrap();
            let mut watcher = FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            while watcher.read_line().await.unwrap().raw_line.is_some() {}
            watcher.deactivate().await;
            checkpoints.register_reader(
                Some(key),
                watcher.generation(),
                watcher.get_file_position(),
            );
            readers.insert(key, watcher);
        }

        // Every replacement is written while all originals still exist and only then renamed over
        // them: a remove-then-create (or an interleaved rename) frees an original's inode, which
        // ext4 often hands straight to the next new file, so a missing reader would find it.
        let replacements = [b"new-a\n".as_slice(), b"new-b\n", b"new-c\n", b"new-d\n"];
        for (index, contents) in replacements.iter().enumerate() {
            std::fs::write(directory.path().join(format!("{index}.new")), contents).unwrap();
        }
        for index in 0..replacements.len() {
            std::fs::rename(
                directory.path().join(format!("{index}.new")),
                directory.path().join(format!("{index}.log")),
            )
            .unwrap();
        }

        let (wakeup, tree_scans) = notify_wakeup_with_tree_scan_counter();
        let _ = server
            .discover(&mut readers, &mut small, &checkpoints, None, &wakeup)
            .await;

        assert_eq!(
            tree_scans.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "one initial index and one shared refresh must cover all missing readers in this root"
        );
    }

    #[tokio::test]
    async fn idle_watcher_survives_a_temporary_short_fingerprint_failure() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"complete\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        assert!(watcher.read_line().await.unwrap().raw_line.is_none());
        watcher.deactivate().await;
        assert!(watcher.is_idle());

        // A writer can be observed between writing the bytes and writing their delimiter. The
        // fingerprint fails with UnexpectedEof, but the existing idle watcher must remain alive.
        std::fs::write(&path, b"partial").unwrap();
        let mut fp_map = ReaderRegistry::from([(FileFingerprint::DevInode(0, 0), watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        assert!(
            file_server
                .discover(
                    &mut fp_map,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await
                .keep_notify_discovery
        );

        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &NotifyWakeup::default())
            .await;
        let watcher = fp_map.values_mut().next().unwrap();
        assert!(
            watcher.is_active(),
            "the idle watcher must not be reaped on a short read"
        );

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"\n").unwrap();
        file.flush().unwrap();

        let line = watcher
            .read_line()
            .await
            .unwrap()
            .raw_line
            .expect("the partial line should be completed after its delimiter arrives");
        assert_eq!(line.bytes.as_ref(), b"partial");
    }

    #[tokio::test]
    async fn full_pass_rekeys_rather_than_duplicating_a_rewritten_watcher() {
        // Regression test for a bug found in review: the full pass looked a file up only by its
        // *current* fingerprint. After an in-place rewrite changed the hashed prefix, the existing
        // watcher stayed under the old key, the new fingerprint looked untracked, and
        // `watch_new_file` added a second reader for the same file while the first stayed alive --
        // duplicating every line.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"original\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let original_key = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let mut fp_map = ReaderRegistry::from([(original_key, watcher)]);

        // Rewrite in place with a different first line: same path, new fingerprint.
        std::fs::write(&path, b"rewritten\n").unwrap();
        let new_key = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the rewritten file must fingerprint");
        assert_ne!(original_key, new_key);

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        assert!(
            file_server
                .discover(
                    &mut fp_map,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await
                .keep_notify_discovery
        );

        assert_eq!(
            fp_map.len(),
            1,
            "the rewritten file must keep exactly one watcher, not gain a duplicate reader"
        );
        assert!(
            fp_map.contains_key(&new_key),
            "the surviving watcher must be keyed by the fingerprint the file now has"
        );
    }

    #[tokio::test]
    async fn copytruncate_rekey_keeps_the_checkpoint_for_an_archive_discovered_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        let original = b"old-header\nold-tail\n";
        std::fs::write(&path, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[path.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_key = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let old_position = watcher.get_file_position();
        assert_eq!(old_position, original.len() as u64);
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), watcher.generation(), old_position);
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::copy(&path, &archive).unwrap();
        std::fs::write(&path, b"new-header\nnew-tail\n").unwrap();
        let discovered_paths = file_server.paths_provider.paths();
        assert_eq!(discovered_paths, vec![path.clone(), archive.clone()]);

        let _ = file_server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let archive_reader = readers
            .get_mut(&old_key)
            .expect("the archive must resume under the original fingerprint");
        assert_eq!(archive_reader.path, archive);
        assert_eq!(archive_reader.get_file_position(), old_position);
        assert!(
            archive_reader.read_line().await.unwrap().raw_line.is_none(),
            "the acknowledged archive prefix must not be replayed"
        );
        assert_eq!(checkpoints.get(old_key), Some(old_position));
    }

    #[tokio::test]
    async fn incomplete_copytruncate_keeps_the_checkpoint_for_an_archive_discovered_later() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        let original = b"old-header\nold-tail\n";
        std::fs::write(&path, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[path.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let key = server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the original two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let old_position = watcher.get_file_position();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(key), watcher.generation(), old_position);
        let mut readers = ReaderRegistry::from([(key, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        std::fs::copy(&path, &archive).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(60)),
            )
            .unwrap();
        std::fs::write(&path, b"new-header\n").unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(
            checkpoints.get_acknowledged(key),
            Some(old_position),
            "the incomplete rewrite must preserve the copied archive's old fingerprint checkpoint"
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"new-tail\n"))
            .unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let archive_reader = readers
            .get_mut(&key)
            .expect("the archive must resume under its original fingerprint");
        assert_eq!(archive_reader.path, archive);
        assert_eq!(archive_reader.get_file_position(), old_position);
        assert!(
            archive_reader.read_line().await.unwrap().raw_line.is_none(),
            "the acknowledged archive prefix must not be replayed"
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "The regression checks archive and rewritten-file output across discovery passes."
    )]
    async fn provisional_copytruncate_reader_does_not_hijack_archive_handoff() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        let original = b"header\ndelivered\narchive-tail\n";
        std::fs::write(&current, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original two-line prefix must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), generation, 0);
        let mut delivered_prefix = Vec::new();
        read_watcher_batch(
            &mut watcher,
            old_key,
            &mut delivered_prefix,
            b"header\ndelivered\n".len() - 1,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(delivered_prefix.len(), 2);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            delivered_prefix.last().map(|line| line.end_offset),
        );
        for line in &delivered_prefix {
            checkpoints.acknowledge_reader(line.generation, line.end_offset);
        }
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::copy(&current, &archive).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        std::fs::write(&current, b"new-header\n").unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let mut drained = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                batch.last().map(|line| line.end_offset),
            );
            for line in &batch {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
            }
            drained.extend(batch.into_iter().map(|line| line.text));
        }
        drained.sort();
        assert_eq!(
            drained,
            vec![
                Bytes::from_static(b"archive-tail"),
                Bytes::from_static(b"new-header")
            ],
            "the archive must resume after delivered records while the rewritten reader stays live"
        );
        assert_eq!(
            readers.get(&old_key).map(|watcher| watcher.path.as_path()),
            Some(archive.as_path()),
            "the archive must remain tracked under the preserved fingerprint"
        );
        let current_reader = readers
            .all_values()
            .find(|watcher| watcher.path == current)
            .expect("the rewritten reader must remain tracked");
        assert!(!current_reader.retired);
        assert!(checkpoints.reader_needs_fingerprint(current_reader.generation()));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&current)
            .and_then(|mut file| file.write_all(b"new-tail\n"))
            .unwrap();
        let new_key = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the completed rewritten prefix must fingerprint");
        assert_ne!(new_key, old_key);
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let current_reader = readers
            .get(&new_key)
            .expect("the rewritten reader must bind its completed fingerprint");
        assert_eq!(current_reader.path, current);
        assert!(!checkpoints.reader_needs_fingerprint(current_reader.generation()));

        let mut new_content = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            new_content.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(new_content, vec![Bytes::from_static(b"new-tail")]);
    }

    #[tokio::test]
    async fn short_replacement_of_an_excluded_archive_does_not_hijack_its_included_copy() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("a-current.log");
        let excluded = directory.path().join("excluded.log");
        let archive = directory.path().join("z-archive.log");
        let original = b"header\ndelivered\n";
        std::fs::write(&current, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        let wakeup = NotifyWakeup::default();

        let mut passes = Vec::new();
        for pass in 0..3 {
            match pass {
                0 => {}
                1 => {
                    let watcher = readers.values_mut().next().unwrap();
                    watcher.deactivate().await;
                    assert!(watcher.is_idle());
                    std::fs::rename(&current, &excluded).unwrap();
                    std::fs::write(&current, b"short\n").unwrap();
                }
                _ => {
                    std::fs::write(&archive, [original.as_slice(), b"tail\n"].concat()).unwrap();
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&archive)
                        .unwrap()
                        .set_times(
                            std::fs::FileTimes::new().set_modified(
                                std::time::SystemTime::now() + Duration::from_secs(60),
                            ),
                        )
                        .unwrap();
                }
            }
            let _ = server
                .discover(&mut readers, &mut small, &checkpoints, None, &wakeup)
                .await;

            let mut lines = Vec::new();
            for (&fingerprint, watcher) in readers.reading_mut() {
                let mut batch = Vec::new();
                read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                    .await
                    .unwrap();
                checkpoints.record_read(
                    watcher.generation(),
                    watcher.get_file_position(),
                    batch.last().map(|line| line.end_offset),
                );
                for line in batch {
                    checkpoints.acknowledge_reader(line.generation, line.end_offset);
                    lines.push(line.text);
                }
            }
            passes.push(lines);
        }

        assert_eq!(
            passes,
            [vec!["header", "delivered"], vec!["short"], vec!["tail"]],
            "the copy must resume after the records already read from the original"
        );
        let current_reader = readers
            .all_values()
            .find(|watcher| watcher.path == current)
            .expect("the short replacement must remain tracked");
        assert!(!current_reader.retired);
        assert!(checkpoints.reader_needs_fingerprint(current_reader.generation()));
    }

    #[tokio::test]
    async fn full_pass_keeps_an_active_watcher_findable_during_a_partial_rewrite() {
        // Regression test for a bug found in review: the full pass marks every watcher unfindable up
        // front, and its fingerprint-failure handling only rescued *idle* watchers. An active file
        // rewritten in place, observed before its new prefix hashes, therefore stayed
        // `findable == false` -- which `read_line` reads as "deleted" -- and a later completed
        // fingerprint started a second watcher on the same path, duplicating records.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"original line\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(watcher.is_active(), "test setup requires an active watcher");
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        // Truncate and rewrite with no complete line yet: fingerprinting fails with UnexpectedEof.
        std::fs::write(&path, b"partial").unwrap();
        assert_eq!(
            file_server
                .fingerprinter
                .fingerprint_or_emit(
                    &path,
                    &mut file_source_common::KnownSmallFiles::default(),
                    &NoopEmitter
                )
                .await,
            None,
            "test setup requires the rewritten prefix to be unfingerprintable"
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        assert!(
            file_server
                .discover(
                    &mut fp_map,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await
                .keep_notify_discovery
        );

        assert_eq!(fp_map.len(), 1, "no second watcher may be created");
        let watcher = fp_map.values().next().unwrap();
        assert!(
            watcher.file_findable(),
            "an active watcher whose rewrite has not hashed yet must stay findable, or read_line              treats the file as deleted"
        );
        assert_eq!(
            watcher.get_file_position(),
            0,
            "the reader must have been reset, not left inside the discarded content"
        );
    }

    #[tokio::test]
    async fn duplicate_fingerprint_defers_an_untracked_path_to_the_full_pass() {
        // Regression test for a bug found in review: `FirstLinesChecksum` gives two files with the
        // same first line one `FileFingerprint`, and only one of them can occupy that key. An event
        // for the *other* file used to resolve the fingerprint, find the first file's watcher, and
        // silently do nothing -- the path lookup sat in an `else if` a fingerprint hit skipped.
        //
        // The map state here is the one the server can actually reach: a single `Fingerprinter` with
        // one strategy means every key is of the same kind, so the colliding second file is simply
        // not tracked. It must therefore be handed to the full glob pass, which is what discovers
        // and inserts it -- not silently dropped.
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.log");
        let second = directory.path().join("second.log");
        // Identical fingerprinted prefix (one line), so both files fingerprint the same.
        std::fs::write(&first, b"shared first line\n").unwrap();
        std::fs::write(&second, b"shared first line\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let shared_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &first,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("first.log must fingerprint");
        assert_eq!(
            file_server
                .fingerprinter
                .fingerprint_or_emit(
                    &second,
                    &mut file_source_common::KnownSmallFiles::default(),
                    &NoopEmitter
                )
                .await,
            Some(shared_id),
            "test setup requires both files to share one fingerprint"
        );

        // Only `first.log` is tracked; it owns the shared key.
        let first_watcher = FileWatcher::new(
            first.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let mut fp_map = ReaderRegistry::from([(shared_id, first_watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();

        let accounted = file_server
            .discover_changed_paths(
                &HashSet::from([second.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        assert!(
            !accounted,
            "an event for a file that collides on the fingerprint but is not tracked must demand              the full glob pass, not be silently dropped"
        );
        assert_eq!(
            fp_map.len(),
            1,
            "the targeted pass must not attach the event to the colliding watcher"
        );
        assert_eq!(
            fp_map.values().next().unwrap().path,
            first,
            "the tracked watcher must still be the one it was"
        );
    }

    #[tokio::test]
    async fn a_copied_archive_matching_the_current_fingerprint_keeps_its_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"delivered\npending\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), old_generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, 1, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch[0].text, b"delivered"[..]);
        let saved_position = watcher.get_file_position();
        checkpoints.record_read(old_generation, saved_position, Some(saved_position));
        checkpoints.acknowledge_reader(old_generation, saved_position);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::copy(&current, &archive).unwrap();
        let archive_file = std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap();
        archive_file
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = readers
            .get(&file_id)
            .expect("the fingerprint stays tracked");
        assert_eq!(watcher.path, archive);
        assert_eq!(
            watcher.get_file_position(),
            saved_position,
            "the copied archive must resume at the original reader's saved position"
        );
        assert_eq!(
            checkpoints.get(file_id),
            Some(saved_position),
            "the replacement generation must keep the original checkpoint"
        );
        let mut emitted = Vec::new();
        for (fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, *fingerprint, &mut batch, 1024, |_| {})
                .await
                .unwrap();
            emitted.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(
            emitted,
            vec![Bytes::from_static(b"pending")],
            "the copied tail must be emitted once across all readers"
        );
    }

    #[tokio::test]
    async fn copy_handoff_completes_the_displaced_checkpoint_generation() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"header\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let old_generation = watcher.generation();
        let checkpoint_directory = tempfile::tempdir().unwrap();
        let checkpointer = Checkpointer::new(checkpoint_directory.path());
        let checkpoints = checkpointer.view();
        checkpoints.register_reader(Some(file_id), old_generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        let first_end = first_batch.last().unwrap().end_offset;
        checkpoints.record_read(old_generation, watcher.get_file_position(), Some(first_end));
        checkpoints.acknowledge_reader(old_generation, first_end);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::write(&archive, b"header\ncopy-tail\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let mut copied_lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                batch.last().map(|line| line.end_offset),
            );
            for line in &batch {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
            }
            copied_lines.extend(batch);
        }
        let copied_end = copied_lines.last().unwrap().end_offset;
        assert_eq!(
            copied_lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"copy-tail"[..]]
        );

        checkpoints.remove_expired_before(Utc::now() + chrono::Duration::seconds(61));
        assert_eq!(checkpointer.write_checkpoints().await.unwrap(), 1);
        let mut restored = Checkpointer::new(checkpoint_directory.path());
        restored.read_checkpoints(None).await;

        assert_eq!(
            restored.view().get(file_id),
            Some(copied_end),
            "the persisted state must advance after the displaced generation expires"
        );
    }

    /// A reader that continues from records another reader emitted inherits what was acknowledged
    /// for them, not merely emitted, and receives the acknowledgements that arrive later.
    #[tokio::test]
    async fn resumed_reader_persists_only_what_its_predecessor_delivered() {
        #[derive(Clone, Copy, Debug)]
        enum Resume {
            /// The archive is discovered while the original is still being read.
            Copy,
            /// The original was rewritten before its archive was discovered.
            CopyTruncate,
        }

        for resume in [Resume::Copy, Resume::CopyTruncate] {
            for (first_delivered, second_delivered, expected) in [
                (true, false, Some(6)),
                (true, true, Some(13)),
                (false, true, Some(13)),
                (false, false, None),
            ] {
                let case = format!("{resume:?}, {first_delivered}, {second_delivered}");
                let directory = tempfile::tempdir().unwrap();
                let current = directory.path().join("app.log");
                let archive = directory.path().join("app.log.1");
                std::fs::write(&current, b"first\nsecond\n").unwrap();

                let paths_provider = crate::paths_provider::Glob::new(
                    &[directory.path().join("app.log*")],
                    &[],
                    glob::MatchOptions::default(),
                    NoopEmitter,
                )
                .unwrap();
                let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
                server.ignore_checkpoints = false;
                let mut small = file_source_common::KnownSmallFiles::default();
                let file_id = fingerprint(&mut server, &current).await;
                let checkpoint_directory = tempfile::tempdir().unwrap();
                let checkpointer = Checkpointer::new(checkpoint_directory.path());
                let checkpoints = checkpointer.view();
                let mut readers = ReaderRegistry::new();
                let wakeup = NotifyWakeup::default();
                let _ = server
                    .discover(&mut readers, &mut small, &checkpoints, None, &wakeup)
                    .await;
                let watcher = readers.get_mut(&file_id).unwrap();
                let generation = watcher.generation();
                let mut lines = Vec::new();
                read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                    .await
                    .unwrap();
                checkpoints.record_read(generation, watcher.get_file_position(), Some(13));
                if first_delivered {
                    checkpoints.acknowledge_reader(generation, 6);
                }

                std::fs::copy(&current, &archive).unwrap();
                if matches!(resume, Resume::CopyTruncate) {
                    std::fs::write(&current, b"new\n").unwrap();
                }
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&archive)
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
                    .unwrap();
                for _ in 0..2 {
                    let _ = server
                        .discover(&mut readers, &mut small, &checkpoints, None, &wakeup)
                        .await;
                }
                let resumed = readers.get(&file_id).expect("the archive must be tracked");
                assert_eq!(resumed.path, archive, "{case}");
                assert_eq!(resumed.get_file_position(), 13, "{case}");

                // The second record's status only arrives once the archive has taken over.
                if second_delivered {
                    checkpoints.acknowledge_reader(generation, 13);
                } else {
                    checkpoints.finalize_reader(generation, 13);
                }
                checkpoints.remove_expired_before(Utc::now() + chrono::Duration::seconds(61));
                checkpointer.write_checkpoints().await.unwrap();
                let mut restored = Checkpointer::new(checkpoint_directory.path());
                restored.read_checkpoints(None).await;
                assert_eq!(restored.view().get(file_id), expected, "{case}");
            }
        }
    }

    /// Opening the archive is asynchronous, so the reader it resumes can expire meanwhile.
    #[tokio::test]
    async fn resumed_reader_keeps_unacknowledged_records_when_its_predecessor_expires() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("app.log.1");
        std::fs::write(&archive, b"first\nsecond\n").unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&archive),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let file_id = fingerprint(&mut server, &archive).await;
        let checkpoint_directory = tempfile::tempdir().unwrap();
        let checkpointer = Checkpointer::new(checkpoint_directory.path());
        let checkpoints = checkpointer.view();
        let previous = file_source_common::next_owner_generation();
        checkpoints.register_reader(Some(file_id), previous, 0);
        checkpoints.record_read(previous, 13, Some(13));
        checkpoints.acknowledge_reader(previous, 6);
        checkpoints.finalize_reader(previous, 13);
        checkpoints.finish_reader(previous, 13);

        let start = checkpoints.get_start(file_id, true);
        let after_expiry = Utc::now() + chrono::Duration::seconds(61);
        checkpoints.remove_expired_before(after_expiry);
        assert_eq!(checkpoints.get_start(file_id, true), None);
        let mut readers = ReaderRegistry::new();
        server
            .watch_new_file(archive, file_id, start, &mut readers, &checkpoints, false)
            .await;
        let resumed = readers.get(&file_id).expect("the archive must be tracked");
        assert_eq!(resumed.get_file_position(), 13);
        assert_eq!(
            checkpoints.get_reader_position(resumed.generation()),
            Some(13),
            "another copy must not read the records again"
        );

        checkpointer.write_checkpoints().await.unwrap();
        let mut restored = Checkpointer::new(checkpoint_directory.path());
        restored.read_checkpoints(None).await;
        assert_eq!(restored.view().get(file_id), Some(6));

        checkpoints.finish_reader(resumed.generation(), 13);
        checkpoints.remove_expired_before(after_expiry + chrono::Duration::seconds(61));
        assert_eq!(
            checkpoints.get_start(file_id, true),
            None,
            "no acknowledgement is left to wait for"
        );
    }

    #[tokio::test]
    async fn ignoring_checkpoints_keeps_live_progress_for_copy_handoff() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"delivered\nshared-tail\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        assert!(server.ignore_checkpoints);
        let mut small = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        server
            .watch_new_file(
                current.clone(),
                file_id,
                checkpoints.get_start(file_id, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;
        let watcher = readers.get_mut(&file_id).unwrap();
        let generation = watcher.generation();
        let mut first_batch = Vec::new();
        read_watcher_batch(watcher, file_id, &mut first_batch, 1, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch[0].text, b"delivered"[..]);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            Some(first_batch[0].end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_batch[0].end_offset);
        assert_eq!(
            checkpoints.get_reader_position(generation),
            Some(b"delivered\n".len() as u64),
            "ignore_checkpoints must not prevent tracking live reader progress"
        );

        std::fs::copy(&current, &archive).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let copied = readers
            .get(&file_id)
            .expect("the copied reader remains tracked");
        assert_eq!(copied.path, archive);
        assert_eq!(copied.get_file_position(), b"delivered\n".len() as u64);
        let mut emitted: Vec<_> = first_batch.into_iter().map(|line| line.text).collect();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            emitted.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(
            emitted,
            vec![
                Bytes::from_static(b"delivered"),
                Bytes::from_static(b"shared-tail")
            ]
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "The regression keeps both copy handoffs and their emitted-boundary assertions together."
    )]
    async fn successive_copy_handoffs_resume_from_selected_reader_progress() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let first_copy = directory.path().join("app.log.1");
        let second_copy = directory.path().join("app.log.2");
        let contents = b"header\nfirst\nsecond\n";
        std::fs::write(&current, contents).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut first_line = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_line, 1, |_| {})
            .await
            .unwrap();
        assert_eq!(first_line[0].text, b"header"[..]);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            Some(first_line[0].end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_line[0].end_offset);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::copy(&current, &first_copy).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first_copy)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(readers.get(&file_id).unwrap().path, first_copy);

        let mut copied_lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                batch.last().map(|line| line.end_offset),
            );
            for line in &batch {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
            }
            copied_lines.extend(batch);
        }
        assert_eq!(
            copied_lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"first"[..], &b"second"[..]]
        );

        std::fs::copy(&first_copy, &second_copy).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&second_copy)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(120)),
            )
            .unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let selected = readers
            .get(&file_id)
            .expect("the fingerprint stays tracked");
        assert_eq!(selected.path, second_copy);
        assert_eq!(selected.get_file_position(), contents.len() as u64);

        let mut replayed = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            replayed.extend(batch);
        }
        assert!(
            replayed.is_empty(),
            "a later copy must resume at the selected reader's emitted boundary"
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "The test keeps gzip copy handoff setup and its unread-range assertion together."
    )]
    async fn gzip_copy_handoff_resumes_after_the_acknowledged_prefix() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1.gz");
        let original = b"delivered\nunread-one\nunread-two\n";
        std::fs::write(&current, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("app.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 1,
            },
            1024,
            true,
        );
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut first_line = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_line, 1, |_| {})
            .await
            .unwrap();
        assert_eq!(first_line.len(), 1);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            first_line.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_line[0].end_offset);
        let checkpoint = first_line[0].end_offset;
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        let mut encoder = GzipEncoder::new(&original[..]);
        let mut compressed = Vec::new();
        encoder.read_to_end(&mut compressed).await.unwrap();
        std::fs::write(&archive, compressed).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        assert_eq!(
            server
                .fingerprinter
                .fingerprint_or_emit(&archive, &mut known_small_files, &NoopEmitter)
                .await,
            Some(file_id),
            "checksum discovery must identify the gzip copy as the same content"
        );

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let copied = readers
            .get(&file_id)
            .expect("the copy handoff stays tracked");
        assert_eq!(copied.path, archive);
        assert_eq!(copied.get_file_position(), checkpoint);

        let mut lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            lines.extend(batch);
        }
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"unread-one"[..], &b"unread-two"[..]],
            "the gzip copy must decode the shared unread range exactly once"
        );
    }

    #[tokio::test]
    async fn copytruncate_rekey_resumes_an_unread_gzip_archive() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1.gz");
        let original = b"old-header\narchive-one\narchive-two\n";
        let replacement = b"new-header\ncurrent-one\n";
        std::fs::write(&current, original).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("app.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 1,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut small, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        // Leave the original reader undrained until its compressed archive is discovered.
        let watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), watcher.generation(), 0);
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        let mut encoder = GzipEncoder::new(&original[..]);
        let mut compressed = Vec::new();
        encoder.read_to_end(&mut compressed).await.unwrap();
        std::fs::write(&current, replacement).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert!(
            !readers.contains_key(&old_key),
            "copytruncate must rekey the unread current reader before its archive appears"
        );

        std::fs::write(&archive, compressed).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(readers.get(&old_key).unwrap().path, archive);

        let mut lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            lines.extend(batch.into_iter().map(|line| line.text.to_vec()));
        }
        lines.sort();
        let mut expected = [
            b"old-header".to_vec(),
            b"archive-one".to_vec(),
            b"archive-two".to_vec(),
            b"new-header".to_vec(),
            b"current-one".to_vec(),
        ];
        expected.sort();
        assert_eq!(
            lines, expected,
            "the unread archive and rewritten current file must each emit once"
        );
    }

    #[tokio::test]
    async fn copied_skipped_gzip_reader_stays_skipped() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("a-current.gz");
        let archive = directory.path().join("z-archive.gz");
        let mut encoder = GzipEncoder::new(&b"ignored backlog\n"[..]);
        let mut compressed = Vec::new();
        encoder.read_to_end(&mut compressed).await.unwrap();
        std::fs::write(&source, &compressed).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.gz")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.read_from = ReadFrom::End;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 1,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&source, &mut small, &NoopEmitter)
            .await
            .expect("the skipped gzip file must fingerprint");
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();
        server
            .watch_new_file(
                source.clone(),
                key,
                checkpoints.get_start(key, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;
        assert!(readers[&key].gzip_read_skipped());

        std::fs::copy(&source, &archive).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        assert_eq!(
            server
                .fingerprinter
                .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
                .await,
            Some(key),
            "checksum discovery must identify the gzip copy as the same content"
        );
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let archive_reader = readers
            .get_mut(&key)
            .expect("the skipped copy must retain its fingerprint");
        assert_eq!(archive_reader.path, archive);
        assert!(
            archive_reader.read_line().await.unwrap().raw_line.is_none(),
            "copy handoff must not decode a deliberately skipped gzip backlog"
        );
        assert!(archive_reader.gzip_read_skipped());
    }

    #[tokio::test]
    async fn a_restarted_reader_publishes_its_current_gzip_skip_state() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut compressed = Vec::new();
            GzipEncoder::new(data)
                .read_to_end(&mut compressed)
                .await
                .unwrap();
            compressed
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let old_key = FileFingerprint::FirstLinesChecksum(1);
        let new_key = FileFingerprint::FirstLinesChecksum(2);
        let resumes_gzip = |checkpoints: &CheckpointsView| {
            checkpoints
                .get_start(new_key, true)
                .map(|start| start.resume_gzip)
        };

        for (rewrite, still_skipped) in [
            (encode(b"new gzip\n").await, true),
            (b"new plain\n".to_vec(), false),
        ] {
            std::fs::write(&path, encode(b"skipped backlog\n").await).unwrap();
            let mut watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::End,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            let checkpoints = CheckpointsView::default();
            checkpoints.register_reader(Some(old_key), watcher.generation(), 0);
            checkpoints.set_reader_gzip_read_skipped(watcher.generation(), true);

            std::fs::write(&path, rewrite).unwrap();
            watcher.restart_after_rewrite().await.unwrap();
            assert_eq!(watcher.gzip_read_skipped(), still_skipped);
            restart_watcher_checkpoint(&mut watcher, &checkpoints, new_key);

            assert_eq!(resumes_gzip(&checkpoints), Some(!still_skipped));
        }
    }

    #[tokio::test]
    async fn ignoring_checkpoints_keeps_live_progress_for_a_new_watcher() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log.1");
        std::fs::write(&path, b"delivered\nunread\n").unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        assert!(server.ignore_checkpoints);
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .expect("the archive must fingerprint");
        let checkpoints = CheckpointsView::default();
        let preserved = file_source_common::next_owner_generation();
        checkpoints.register_reader(Some(key), preserved, 0);
        checkpoints.record_read(preserved, 10, Some(10));
        checkpoints.acknowledge_reader(preserved, 10);

        let mut readers = ReaderRegistry::new();
        server
            .watch_new_file(
                path,
                key,
                checkpoints.get_start(key, true),
                &mut readers,
                &checkpoints,
                false,
            )
            .await;

        assert_eq!(
            readers[&key].get_file_position(),
            10,
            "ignore_checkpoints concerns persisted positions, not live reader progress"
        );
    }

    #[tokio::test]
    async fn a_file_skipped_by_ignore_older_does_not_position_another_with_its_fingerprint() {
        #[derive(Clone, Copy, Debug)]
        enum FreshFile {
            OpenedLast,
            OpenedFirst,
            AppearsLater,
        }

        /// Run over a file skipped by `ignore_older` and a fresh one that share their first line,
        /// and return the emitted lines.
        async fn run(order: FreshFile, checkpoint: Option<u64>) -> Vec<Bytes> {
            let directory = tempfile::tempdir().unwrap();
            let data_dir = tempfile::tempdir().unwrap();
            let skipped = directory.path().join("skipped.log");
            let fresh = directory.path().join("fresh.log");
            let write_fresh = || std::fs::write(&fresh, b"header\nfresh\n").unwrap();

            // Startup opens files in creation order.
            if matches!(order, FreshFile::OpenedFirst) {
                write_fresh();
                sleep(Duration::from_millis(20)).await;
            }
            std::fs::write(
                &skipped,
                b"header\nan old record, longer than the fresh file\n",
            )
            .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&skipped)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
            if matches!(order, FreshFile::OpenedLast) {
                sleep(Duration::from_millis(20)).await;
                write_fresh();
            }

            let paths_provider = crate::paths_provider::Glob::new(
                &[directory.path().join("*.log")],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
            server.ignore_checkpoints = false;
            server.ignore_before = calculate_ignore_before(Some(60));
            server.glob_minimum_cooldown = Duration::from_millis(20);
            if let Some(position) = checkpoint {
                let mut small = file_source_common::KnownSmallFiles::default();
                let key = server
                    .fingerprinter
                    .fingerprint_or_emit(&skipped, &mut small, &NoopEmitter)
                    .await
                    .unwrap();
                let previous = Checkpointer::new(data_dir.path());
                previous.view().register_reader_from_checkpoint(
                    Some(key),
                    file_source_common::next_owner_generation(),
                    position,
                );
                previous.write_checkpoints().await.unwrap();
            }

            let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (result, ()) = futures::future::join(
                server.run(
                    CollectSink(Arc::clone(&lines)),
                    Box::pin(sleep(Duration::from_millis(600))),
                    Box::pin(sleep(Duration::from_millis(600))),
                    Checkpointer::new(data_dir.path()),
                ),
                async {
                    if matches!(order, FreshFile::AppearsLater) {
                        sleep(Duration::from_millis(200)).await;
                        write_fresh();
                    }
                },
            )
            .await;
            result.unwrap();
            let lines = lines.lock().unwrap();
            lines.iter().map(|line| line.text.clone()).collect()
        }

        let expected = [Bytes::from_static(b"header"), Bytes::from_static(b"fresh")];
        for order in [
            FreshFile::OpenedLast,
            FreshFile::OpenedFirst,
            FreshFile::AppearsLater,
        ] {
            assert_eq!(run(order, None).await, expected, "{order:?}");
            assert_eq!(
                run(order, Some(7)).await,
                expected[1..],
                "{order:?}, resuming from a checkpoint"
            );
        }
    }

    #[tokio::test]
    async fn a_file_skipped_by_ignore_older_keeps_its_persisted_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"read\nunread\n").unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        // Every file is older than a cutoff in the future.
        server.ignore_before = Some(Utc::now() + chrono::Duration::hours(1));
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let checkpointer = Checkpointer::new(data_dir.path());
        let checkpoints = checkpointer.view();
        let mut readers = ReaderRegistry::new();
        let start = Some(StartPosition {
            position: 5,
            acknowledged: 5,
            durable: true,
            resume_gzip: false,
            resumed_from: None,
        });
        server
            .watch_new_file(path, key, start, &mut readers, &checkpoints, true)
            .await;
        assert_eq!(readers[&key].get_file_position(), 12);
        checkpointer.write_checkpoints().await.unwrap();

        let mut restored = Checkpointer::new(data_dir.path());
        restored.read_checkpoints(None).await;
        assert_eq!(
            restored.view().get(key),
            Some(5),
            "the skipped records were never read"
        );
    }

    #[tokio::test]
    async fn a_displaced_startup_reader_does_not_pin_the_persisted_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint_directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("a.log");
        let second = directory.path().join("b.log");
        std::fs::write(&first, b"same\nlines\n").unwrap();
        std::fs::write(&second, b"same\nlines\n").unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            &[first.clone(), second.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&first, &mut small, &NoopEmitter)
            .await
            .expect("the copies must fingerprint");
        let checkpointer = Checkpointer::new(checkpoint_directory.path());
        let checkpoints = checkpointer.view();
        let mut readers = ReaderRegistry::new();
        for path in [first, second.clone()] {
            server
                .watch_new_file(
                    path,
                    key,
                    checkpoints.get_start(key, true),
                    &mut readers,
                    &checkpoints,
                    true,
                )
                .await;
        }
        let survivor = &readers[&key];
        assert_eq!(survivor.path, second);
        checkpoints.record_read(survivor.generation(), 5, Some(5));
        checkpoints.acknowledge_reader(survivor.generation(), 5);
        checkpointer.write_checkpoints().await.unwrap();

        let mut restored = Checkpointer::new(checkpoint_directory.path());
        restored.read_checkpoints(None).await;
        assert_eq!(
            restored
                .view()
                .get_start(key, true)
                .map(|start| start.position),
            Some(5),
            "the displaced reader emitted nothing and must not hold the checkpoint at zero"
        );
    }

    #[tokio::test]
    async fn archive_first_rotation_restarts_a_same_fingerprint_replacement_at_zero() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"header\narchive-tail\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[archive.clone(), current.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), old_generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, 1, |_| {})
            .await
            .unwrap();
        let first_end = first_batch.last().unwrap().end_offset;
        checkpoints.record_read(old_generation, watcher.get_file_position(), Some(first_end));
        checkpoints.acknowledge_reader(old_generation, first_end);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::rename(&current, &archive).unwrap();
        std::fs::write(&current, b"header\nreplacement\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&current)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let replacement = readers
            .get(&file_id)
            .expect("the fingerprint remains tracked");
        assert_eq!(replacement.path, current);
        assert_eq!(
            replacement.get_file_position(),
            0,
            "the replacement must start at zero after the old reader moves to its archive"
        );

        let mut lines = Vec::new();
        let mut replacement_lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                batch.last().map(|line| line.end_offset),
            );
            for line in &batch {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
                if Path::new(&line.filename) == current {
                    replacement_lines.push(line.text.clone());
                }
            }
            lines.extend(batch);
        }
        assert_eq!(
            replacement_lines,
            vec![
                Bytes::from_static(b"header"),
                Bytes::from_static(b"replacement")
            ],
            "the same-fingerprint replacement must emit from its first record"
        );
        assert!(lines.iter().any(|line| line.text == b"archive-tail"[..]));
    }

    #[tokio::test]
    async fn a_relocated_reader_does_not_copy_handoff_on_a_later_discovery_pass() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"header\narchive-tail").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[archive.clone(), current.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch.len(), 1);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            first_batch.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(generation, first_batch[0].end_offset);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::rename(&current, &archive).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(readers.get(&file_id).unwrap().path, archive);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"\n"))
            .unwrap();
        std::fs::write(&current, b"header\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&current)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let mut current_lines = Vec::new();
        let mut archive_lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            for line in batch {
                if Path::new(&line.filename) == current {
                    current_lines.push(line.text);
                } else if Path::new(&line.filename) == archive {
                    archive_lines.push(line.text);
                }
            }
        }

        assert_eq!(current_lines, vec![Bytes::from_static(b"header")]);
        assert_eq!(archive_lines, vec![Bytes::from_static(b"archive-tail")]);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "The rotation and gzip-copy handoff need one end-to-end discovery sequence."
    )]
    #[tokio::test]
    async fn relocated_reader_hands_off_to_gzip_copy_without_replaying_delivered_records() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn gzip(contents: &[u8]) -> Vec<u8> {
            let mut encoded = Vec::new();
            GzipEncoder::new(contents)
                .read_to_end(&mut encoded)
                .await
                .unwrap();
            encoded
        }

        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        let gzip_copy = directory.path().join("app.log.1.gz");
        let contents = b"delivered\nundelivered\n";
        std::fs::write(&current, contents).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone(), gzip_copy.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), generation, 0);
        let mut delivered = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut delivered, 9, |_| {})
            .await
            .unwrap();
        assert_eq!(
            delivered
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"delivered"[..]]
        );
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            delivered.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(generation, delivered[0].end_offset);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::rename(&current, &archive).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert_eq!(readers.get(&file_id).unwrap().path, archive);

        std::fs::write(&gzip_copy, gzip(contents).await).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&gzip_copy)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();
        let copied_fingerprint = server
            .fingerprinter
            .fingerprint_or_emit(&gzip_copy, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the gzip copy must fingerprint");
        assert_eq!(copied_fingerprint, file_id);

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(archive.exists(), "the original archive must remain present");
        let copied_reader = readers
            .get(&file_id)
            .expect("the copy keeps the fingerprint");
        assert_eq!(copied_reader.path, gzip_copy);
        assert!(copied_reader.is_gzip());
        assert_eq!(
            copied_reader.get_file_position(),
            b"delivered\n".len() as u64
        );

        let mut drained = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            drained.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(drained, vec![Bytes::from_static(b"undelivered")]);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "The handoff scenario keeps setup, discovery and assertions together."
    )]
    #[tokio::test]
    async fn copied_reader_resumes_at_the_last_emitted_record_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"delivered\nhalf").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), old_generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(
            first_batch
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"delivered"[..]]
        );
        assert_eq!(watcher.get_file_position(), b"delivered\nhalf".len() as u64);
        assert_eq!(watcher.emitted_position, b"delivered\n".len() as u64);
        checkpoints.record_read(
            old_generation,
            watcher.get_file_position(),
            first_batch.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(old_generation, first_batch[0].end_offset);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::write(&archive, b"delivered\nhalf\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let copied_reader = readers
            .get(&file_id)
            .expect("the fingerprint stays tracked");
        assert_eq!(copied_reader.path, archive);
        assert_eq!(
            copied_reader.get_file_position(),
            b"delivered\n".len() as u64,
            "the copy must resume where the last complete record ended"
        );

        let mut lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                batch.last().map(|line| line.end_offset),
            );
            for line in &batch {
                checkpoints.acknowledge_reader(line.generation, line.end_offset);
            }
            lines.extend(batch);
        }
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"half"[..]],
            "the incomplete record must be completed once without replaying delivered data"
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&current)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"\n"))
            .unwrap();
        std::fs::write(&archive, b"replacement\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + Duration::from_secs(60)),
            )
            .unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let reopened = readers
            .get(&file_id)
            .expect("the original path is reopened after the copy changes fingerprint");
        assert_eq!(reopened.path, current);
        assert_eq!(
            reopened.get_file_position(),
            b"delivered\nhalf\n".len() as u64,
            "the original resumes after the successor copy's progress"
        );
        let mut reopened_lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            reopened_lines.extend(
                batch
                    .into_iter()
                    .filter(|line| Path::new(&line.filename) == current),
            );
        }
        assert!(
            reopened_lines.is_empty(),
            "reopening the original must not replay the partial record or emit an empty record"
        );
    }

    #[tokio::test]
    async fn copytruncate_archive_resumes_at_emitted_boundary_after_current_path_is_rekeyed_first()
    {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&current, b"delivered\nhalf").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[current.clone(), archive.clone()],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&current, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the current file must fingerprint");
        let mut watcher = FileWatcher::new(
            current.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, 0);
        let mut first_batch = Vec::new();
        read_watcher_batch(&mut watcher, old_key, &mut first_batch, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(first_batch.len(), 1);
        assert_eq!(watcher.get_file_position(), b"delivered\nhalf".len() as u64);
        assert_eq!(watcher.emitted_position, b"delivered\n".len() as u64);
        checkpoints.record_read(
            old_generation,
            watcher.get_file_position(),
            first_batch.last().map(|line| line.end_offset),
        );
        checkpoints.acknowledge_reader(old_generation, first_batch[0].end_offset);
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::write(&archive, b"delivered\nhalf\n").unwrap();
        std::fs::write(&current, b"replacement\n").unwrap();

        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let archive_reader = readers
            .get(&old_key)
            .expect("the copied archive must retain the old fingerprint");
        assert_eq!(archive_reader.path, archive);
        assert_eq!(
            archive_reader.get_file_position(),
            b"delivered\n".len() as u64,
            "the preserved reader must resume at its last emitted record boundary"
        );

        let mut lines = Vec::new();
        for (&fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            lines.extend(batch);
        }
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![&b"replacement"[..], &b"half"[..]],
            "the rewritten current file and copied archive must both emit their unread records"
        );
    }

    #[tokio::test]
    async fn targeted_pass_defers_a_vanished_active_path_to_the_full_pass() {
        // Regression test for a bug found in review (and explicitly noted as untested): a queued
        // modification event can be processed after its file is gone. `fingerprint_or_emit` then
        // returns `None` and `update_path` fails, but the branch still called `mark_found` and
        // reported the path accounted for -- skipping the full pass and leaving the active watcher
        // attached to the old inode until the backstop.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(watcher.is_active(), "the watcher must still be active");

        // The file disappears before the queued event is processed.
        std::fs::remove_file(&path).unwrap();

        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        assert!(
            !file_server
                .discover_changed_paths(
                    &HashSet::from([path.clone()]),
                    &mut fp_map,
                    &mut known_small_files,
                    &CheckpointsView::default(),
                )
                .await,
            "a vanished path must demand the full pass rather than be marked found"
        );
    }

    #[tokio::test]
    async fn targeted_pass_rekeys_an_in_place_rewrite() {
        // Regression test for a bug found in review: an in-place rewrite (`copytruncate`, or an app
        // rewriting its own log) changes the first line `FirstLinesChecksum` hashes. The watcher
        // stayed under its old `fp_map` key, so emitted lines were checkpointed under an identity the
        // file no longer had, and the next full pass did not recognise the new fingerprint as tracked
        // and started a second watcher on the same path.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"original first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let original_key = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(original_key, watcher)]);

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(original_key), fp_map[&original_key].generation(), 15);

        // Rewrite in place with a different first line: same path, new fingerprint.
        std::fs::write(&path, b"rewritten first\n").unwrap();
        let new_key = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the rewritten file must fingerprint");
        assert_ne!(
            original_key, new_key,
            "test setup requires the rewrite to change the fingerprint"
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        assert!(
            fp_map.contains_key(&new_key),
            "the watcher must now be keyed by the fingerprint the file actually has"
        );
        assert!(
            !fp_map.contains_key(&original_key),
            "the stale key must be gone, or the full pass adds a second watcher for this path"
        );
        assert_eq!(
            fp_map.len(),
            1,
            "exactly one watcher must remain for the one file"
        );
        assert_eq!(
            checkpoints.get(new_key),
            Some(0),
            "an in-place rewrite restarts the reader, so the checkpoint must follow it to zero --              persisting the pre-rewrite offset would make a restart skip the rewritten content"
        );
        assert_eq!(
            watcher_position_after(&fp_map, new_key),
            Some(0),
            "the reader itself must have restarted"
        );
    }

    #[tokio::test]
    async fn targeted_incomplete_rewrite_keeps_the_previous_fingerprint_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let saved_position = watcher.get_file_position();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(file_id), watcher.generation(), saved_position);
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);

        std::fs::write(&path, b"new\n").unwrap();
        assert!(
            !file_server
                .discover_changed_paths(
                    &HashSet::from([path]),
                    &mut readers,
                    &mut known_small_files,
                    &checkpoints,
                )
                .await,
            "an incomplete rewrite must still request the full pass"
        );

        assert_eq!(
            readers.get(&file_id).unwrap().get_file_position(),
            0,
            "the current reader must restart on the incomplete rewritten content"
        );
        assert_eq!(
            checkpoints.get(file_id),
            Some(saved_position),
            "the old fingerprint must retain its checkpoint for a copied archive"
        );
    }

    /// Regression test for a bug found in review: the second-rewrite check lived inside
    /// `restart_after_rewrite`, but every discovery branch tested `rewind_pending()` first and
    /// skipped the call, so it never ran in production. Driving `discover_changed_paths` is the
    /// point of this test -- calling the watcher directly passes either way.
    #[tokio::test]
    async fn a_second_rewrite_before_the_first_fingerprints_rewinds_through_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();

        // First rewrite, still too short to fingerprint: the reader is rewound onto it and reads it.
        std::fs::write(&path, b"alpha\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;
        let watcher = fp_map.values_mut().next().unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(
            watcher.get_file_position() > 0,
            "the first rewrite must have been read"
        );

        // A second rewrite lands before the first ever fingerprinted: different content, still too
        // short, and deliberately LONGER than the first so no size comparison can see it. The
        // prefix not continuing the one rewound for is the only remaining signal.
        std::fs::write(&path, b"beta-is-longer\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert_eq!(
            watcher.get_file_position(),
            0,
            "a second rewrite must reposition the reader, or its content is spliced onto the first"
        );
        let line = watcher.read_line().await.unwrap().raw_line;
        assert_eq!(
            line.map(|line| line.bytes),
            Some(Bytes::from_static(b"beta-is-longer")),
            "the reader must be on the newest rewrite"
        );
    }

    /// Regression test for a bug found in review: a *second* rewrite that arrives already complete
    /// looks like the first one having grown -- both are "the fingerprint succeeded under a new
    /// key". Only the prefix separates them, so the completed outcome must carry one too.
    #[tokio::test]
    async fn a_second_rewrite_that_completes_rewinds_rather_than_splicing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();

        // First rewrite, too short to fingerprint: the reader is rewound onto it and reads it.
        std::fs::write(&path, b"alpha\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;
        let watcher = fp_map.values_mut().next().unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(watcher.get_file_position() > 0, "the first rewrite is read");

        // A different rewrite, arriving already long enough to fingerprint. Had `alpha\n` simply
        // grown a second line the reader would be correctly positioned, so the distinction is
        // exactly that this content does not begin with what was rewound for.
        std::fs::write(&path, b"gamma\ndelta\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert_eq!(
            watcher.get_file_position(),
            0,
            "a different rewrite completing must reposition the reader, not splice onto the old tail"
        );
    }

    #[tokio::test]
    async fn a_one_byte_rewrite_prefix_detects_a_following_rewrite() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut readers = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();

        std::fs::write(&path, b"x").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut readers,
                &mut known_small_files,
                &checkpoints,
            )
            .await;
        assert!(
            readers
                .get_mut(&file_id)
                .unwrap()
                .read_line()
                .await
                .unwrap()
                .raw_line
                .is_none(),
            "the one-byte rewrite is an unterminated partial record"
        );

        std::fs::write(&path, b"y\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path]),
                &mut readers,
                &mut known_small_files,
                &checkpoints,
            )
            .await;
        let line = readers
            .get_mut(&file_id)
            .unwrap()
            .read_line()
            .await
            .unwrap()
            .raw_line
            .expect("the newest rewrite must produce a line");
        assert_eq!(line.bytes, Bytes::from_static(b"y"));
    }

    #[tokio::test]
    async fn a_completed_rewrite_does_not_rewind_a_reader_that_already_restarted() {
        // The reader is rewound while the rewrite is still incomplete, reads from it, and only then
        // does the fingerprint complete. Rewinding again there replays what it emitted.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();

        // Rewritten to one line: incomplete, so the reader is rewound.
        std::fs::write(&path, b"new\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;
        let watcher = fp_map.values_mut().next().unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let position_after_reading = watcher.get_file_position();
        assert!(
            position_after_reading > 0,
            "the rewritten line must be read"
        );

        // The author completes the second line: the fingerprint now succeeds under a new key.
        std::fs::write(&path, b"new\nmore\n").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert!(
            watcher.get_file_position() >= position_after_reading,
            "completing the rewrite rewound the reader again, replaying the line it already emitted"
        );
    }

    #[tokio::test]
    async fn a_full_pass_reopens_an_active_watcher_whose_path_was_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"old\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        // Two lines required, so the short replacement below cannot fingerprint.
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        std::fs::write(&path, b"old\nsecond\n").unwrap();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(watcher.is_active(), "test setup requires an active watcher");
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        // Atomically replaced by a *different* inode holding a too-short prefix.
        let replacement = directory.path().join("replacement.tmp");
        std::fs::write(&replacement, b"brand new\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert!(
            watcher.path_has_tracked_identity().await,
            "the watcher must have been reopened onto the replacement, not left on the old inode"
        );
    }

    /// A replacement can be yielded before the rotated archive in one glob pass. The replacement
    /// takes the old watcher after its descriptor is drained, while the archive is then a new path
    /// under the old fingerprint. It must resume at the drained offset rather than replaying the
    /// tail that was already emitted during the handoff.
    #[allow(
        clippy::too_many_lines,
        reason = "Scenario tests keep setup, actions and assertions in one place."
    )]
    #[tokio::test]
    async fn a_rotated_archive_resumes_after_the_drain_without_duplicate_lines() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&path, b"old-header\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.ignore_checkpoints = false;

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let old_position = watcher.get_file_position();
        let old_generation = watcher.generation();
        let mut fp_map = ReaderRegistry::from([(old_file_id, watcher)]);
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_file_id), old_generation, old_position);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"stranded\n"))
            .unwrap();
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"new-header\n").unwrap();
        let replacement_file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the replacement must fingerprint");
        assert_ne!(old_file_id, replacement_file_id);

        let mut lines = Vec::new();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        for (&file_id, watcher) in fp_map.reading_mut() {
            read_watcher_batch(watcher, file_id, &mut lines, usize::MAX, |_| {})
                .await
                .unwrap();
            checkpoints.record_read(
                watcher.generation(),
                watcher.get_file_position(),
                lines
                    .last()
                    .filter(|line| line.generation == watcher.generation())
                    .map(|line| line.end_offset),
            );
        }
        let stranded: Vec<_> = lines
            .iter()
            .filter(|line| line.text == b"stranded"[..])
            .collect();
        assert_eq!(
            stranded.len(),
            1,
            "the old inode's tail must be emitted exactly once"
        );
        assert!(fp_map.contains_key(&replacement_file_id));
        let (_, archive_watcher) = fp_map
            .reading_mut()
            .find(|(file_id, _)| **file_id == old_file_id)
            .expect("the archive must retain its opened reader");
        let archive_position = archive_watcher.get_file_position();
        assert_eq!(
            archive_position,
            std::fs::metadata(&archive).unwrap().len(),
            "the archive watcher must resume after the drained tail"
        );
        assert_eq!(
            checkpoints.get_acknowledged(old_file_id),
            Some(old_position),
            "the unacknowledged drain must not be persisted as already delivered"
        );
        checkpoints.acknowledge_reader(old_generation, archive_position);
        assert_eq!(
            checkpoints.get_acknowledged(old_file_id),
            Some(archive_position),
            "the drained generation's acknowledgement must advance the durable position"
        );
    }

    #[tokio::test]
    async fn a_repeatedly_failing_fingerprint_restarts_the_reader_only_once() {
        // A file rewritten to fewer lines than `FirstLinesChecksum` needs fails to fingerprint on
        // *every* discovery pass. Restarting the reader each time re-emits what it already consumed.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        file_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();

        std::fs::write(&path, b"new\n").unwrap();

        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let watcher = fp_map.values_mut().next().unwrap();
        let mut lines = Vec::new();
        while let Ok(RawLineResult {
            raw_line: Some(line),
            ..
        }) = watcher.read_line().await
        {
            lines.push(line.bytes);
        }
        assert_eq!(lines.len(), 1, "the rewritten line is read once: {lines:?}");
        let position_after_reading = watcher.get_file_position();

        // Later passes must leave the reader where it is; the fingerprint still fails.
        for pass in 0..3 {
            let _ = file_server
                .discover(
                    &mut fp_map,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await;
            let watcher = fp_map.values_mut().next().unwrap();
            assert_eq!(
                watcher.get_file_position(),
                position_after_reading,
                "pass {pass} rewound the reader, so the line it already emitted is emitted again"
            );
        }
    }

    #[tokio::test]
    async fn targeted_pass_restarts_the_reader_after_an_in_place_rewrite() {
        // Regression test for a bug found in review: rekeying moved the map key and checkpoint but
        // left the reader at its old offset with its old buffer. After a `copytruncate`-style rewrite
        // the reader would seek past EOF -- losing everything until the file grew past the old
        // offset -- or splice the rewritten bytes onto the tail of the discarded content.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"old one\nold two\nold three\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let original_key = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        // Read the original content so the reader sits at a non-zero offset.
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(
            watcher.get_file_position() > 0,
            "test setup requires a non-zero read offset"
        );
        let mut fp_map = ReaderRegistry::from([(original_key, watcher)]);

        // Truncate and rewrite in place: same inode, new first line, and *shorter* than the old
        // offset -- the case where resuming would seek past EOF and lose the rewrite entirely.
        std::fs::write(&path, b"new\n").unwrap();

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        let watcher = fp_map.values_mut().next().expect("one watcher remains");
        assert_eq!(
            watcher.get_file_position(),
            0,
            "the reader must start the rewritten file over"
        );
        assert_eq!(
            watcher
                .read_line()
                .await
                .unwrap()
                .raw_line
                .expect("the rewritten content must be readable")
                .bytes,
            "new",
            "the rewritten content must be read, not skipped past"
        );
    }

    #[tokio::test]
    async fn rekey_watcher_moves_the_watcher_and_its_checkpoint() {
        // `update_key` has existed on the checkpointer since #5215 (2020) but had no caller after
        // its one-off checksum migration was removed. Rekeying needs exactly it: the `fp_map` key is
        // what `Line::file_id` carries downstream and what the checkpointer persists under.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"line\n").unwrap();

        let old_key = FileFingerprint::DevInode(1, 1);
        let new_key = FileFingerprint::DevInode(2, 2);
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        // Read so the position is non-zero: that marks this as a file that was *appended* to, whose
        // reader stays where it is -- as opposed to one restarted by an in-place rewrite, covered by
        // `rekey_watcher_zeroes_the_checkpoint_for_a_restarted_reader`.
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(watcher.get_file_position() > 0);
        let mut fp_map = ReaderRegistry::from([(old_key, watcher)]);

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), fp_map[&old_key].generation(), 42);

        assert!(rekey_watcher(&mut fp_map, &checkpoints, old_key, new_key));
        assert!(
            fp_map.contains_key(&new_key),
            "the watcher must be reachable under its new identity"
        );
        assert!(
            !fp_map.contains_key(&old_key),
            "the stale key must not keep a second entry for the same file"
        );
        assert_eq!(
            checkpoints.get(new_key),
            Some(42),
            "an appended-to file keeps its reader position, so its checkpoint must follow unchanged"
        );
        assert_eq!(
            checkpoints.get(old_key),
            None,
            "the stale checkpoint must not linger under the old identity"
        );
    }

    #[tokio::test]
    async fn completing_a_rewritten_fingerprint_publishes_the_reset_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"replacement\n").unwrap();
        let mut watcher = FileWatcher::new(
            path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(key), old_generation, 100);
        watcher.reconcile_rewrite(true, None).await.unwrap();
        finish_watcher_fingerprint(&mut watcher, &checkpoints, key);
        assert_ne!(watcher.generation(), old_generation);
        assert_eq!(checkpoints.get_acknowledged(key), Some(0));
        checkpoints.acknowledge_reader(old_generation, 200);
        assert_eq!(checkpoints.get_acknowledged(key), Some(0));
        assert!(
            !watcher.take_reader_restarted(),
            "the reset must not wait for the discovery epilogue"
        );
    }

    #[tokio::test]
    async fn provisional_reader_sweep_stays_unkeyed_until_checksum_completes() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"content\n").unwrap();
        let mut watcher = FileWatcher::new(
            path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let (device, inode) = watcher.identity().unwrap();
        let identity_key = FileFingerprint::DevInode(device, inode);
        let old_fingerprint = FileFingerprint::FirstLinesChecksum(1);
        let completed_fingerprint = FileFingerprint::FirstLinesChecksum(2);
        let original_generation = watcher.generation();
        let checkpointer = Checkpointer::new(data_dir.path());
        let checkpoints = checkpointer.view();
        checkpoints.register_reader_from_checkpoint(Some(old_fingerprint), original_generation, 0);

        let provisional_generation = watcher.take_new_generation();
        checkpoints.replace_reader(
            ReaderCheckpoint {
                fingerprint: old_fingerprint,
                generation: original_generation,
                position: 0,
            },
            None,
            provisional_generation,
            0,
        );
        assert!(checkpoints.reader_needs_fingerprint(provisional_generation));

        watcher.restart_after_rewrite().await.unwrap();
        assert!(watcher.take_reader_restarted());
        restart_watcher_checkpoint(&mut watcher, &checkpoints, identity_key);
        let restarted_generation = watcher.generation();
        assert!(checkpoints.reader_needs_fingerprint(restarted_generation));
        assert_eq!(checkpoints.get(identity_key), None);

        checkpointer.write_checkpoints().await.unwrap();
        let persisted = std::fs::read_to_string(data_dir.path().join("checkpoints.json")).unwrap();
        assert!(
            !persisted.contains("dev_inode"),
            "the synthesized identity key must not be persisted"
        );

        finish_watcher_fingerprint(&mut watcher, &checkpoints, completed_fingerprint);
        assert!(!checkpoints.reader_needs_fingerprint(watcher.generation()));
        assert_eq!(checkpoints.get(identity_key), None);
        assert_eq!(checkpoints.get(completed_fingerprint), Some(0));
    }

    #[tokio::test]
    async fn a_new_reader_resumes_and_advances_a_persisted_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let previous = Checkpointer::new(directory.path());
        previous.view().register_reader_from_checkpoint(
            Some(key),
            file_source_common::next_owner_generation(),
            6,
        );
        assert_eq!(previous.write_checkpoints().await.unwrap(), 1);

        let mut resumed = Checkpointer::new(directory.path());
        resumed.read_checkpoints(None).await;
        let checkpoints = resumed.view();
        let mut readers = ReaderRegistry::new();
        server
            .watch_new_file(
                path,
                key,
                checkpoints.get_start(key, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;
        let reader = readers.get_mut(&key).unwrap();
        assert_eq!(reader.get_file_position(), 6);
        let mut lines = Vec::new();
        read_watcher_batch(reader, key, &mut lines, 1024, |_| {})
            .await
            .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, b"second"[..]);
        checkpoints.acknowledge_reader(lines[0].generation, lines[0].end_offset);
        assert_eq!(resumed.write_checkpoints().await.unwrap(), 1);
        assert_eq!(resumed.write_checkpoints().await.unwrap(), 1);

        let mut restarted = Checkpointer::new(directory.path());
        restarted.read_checkpoints(None).await;
        assert_eq!(restarted.view().get(key), Some(13));
    }

    #[tokio::test]
    async fn an_unread_gzip_file_is_read_after_a_checkpoint_restart() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        let directory = tempfile::tempdir().unwrap();
        let checkpoint_directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log.gz");
        let original = b"first\nsecond\n";
        let mut encoder = GzipEncoder::new(&original[..]);
        let mut compressed = Vec::new();
        encoder.read_to_end(&mut compressed).await.unwrap();
        std::fs::write(&path, compressed).unwrap();

        let paths = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut first_server = test_file_server(paths, directory.path().to_path_buf());
        first_server.ignore_checkpoints = false;
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = first_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let first_checkpointer = Checkpointer::new(checkpoint_directory.path());
        let mut first_readers = ReaderRegistry::new();
        first_server
            .watch_new_file(
                path.clone(),
                key,
                first_checkpointer.view().get_start(key, true),
                &mut first_readers,
                &first_checkpointer.view(),
                true,
            )
            .await;
        assert_eq!(first_readers.len(), 1);
        first_checkpointer.write_checkpoints().await.unwrap();

        let paths = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut restarted_server = test_file_server(paths, directory.path().to_path_buf());
        restarted_server.ignore_checkpoints = false;
        let mut restored = Checkpointer::new(checkpoint_directory.path());
        restored.read_checkpoints(None).await;
        let checkpoints = restored.view();
        let mut readers = ReaderRegistry::new();
        restarted_server
            .watch_new_file(
                path,
                key,
                checkpoints.get_start(key, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;

        let mut lines = Vec::new();
        for (fingerprint, watcher) in readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, *fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            lines.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(
            lines,
            vec![Bytes::from_static(b"first"), Bytes::from_static(b"second")]
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "The test follows an incomplete gzip rewrite through a persisted restart."
    )]
    async fn an_unacknowledged_gzip_rewrite_is_read_after_checkpoint_restart() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut encoder = GzipEncoder::new(data);
            let mut compressed = Vec::new();
            encoder.read_to_end(&mut compressed).await.unwrap();
            compressed
        }

        let directory = tempfile::tempdir().unwrap();
        let checkpoint_directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log.gz");
        std::fs::write(&path, b"old-header\nold-tail\n").unwrap();
        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        server.ignore_checkpoints = false;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the original two-line file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let checkpointer = Checkpointer::new(checkpoint_directory.path());
        let checkpoints = checkpointer.view();
        checkpoints.register_reader(Some(old_key), generation, 0);
        let mut delivered = Vec::new();
        read_watcher_batch(&mut watcher, old_key, &mut delivered, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(delivered.len(), 2);
        checkpoints.record_read(
            generation,
            watcher.get_file_position(),
            delivered.last().map(|line| line.end_offset),
        );
        for line in &delivered {
            checkpoints.acknowledge_reader(line.generation, line.end_offset);
        }
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);
        checkpointer.write_checkpoints().await.unwrap();

        std::fs::write(&path, encode(b"new-header\n").await).unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let provisional = readers.get(&old_key).unwrap().generation();
        assert!(checkpoints.reader_needs_fingerprint(provisional));

        std::fs::write(&path, encode(b"new-header\nnew-tail\n").await).unwrap();
        let new_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the completed gzip rewrite must fingerprint");
        assert_ne!(new_key, old_key);
        let _ = server
            .discover(
                &mut readers,
                &mut known_small_files,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let rewritten = readers.get(&new_key).unwrap();
        assert!(!checkpoints.reader_needs_fingerprint(rewritten.generation()));
        checkpointer.write_checkpoints().await.unwrap();

        let mut restored = Checkpointer::new(checkpoint_directory.path());
        restored.read_checkpoints(None).await;
        let restored_checkpoints = restored.view();
        assert_eq!(restored_checkpoints.get_start(new_key, true), None);
        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut restarted_server = test_file_server(paths_provider, directory.path().to_path_buf());
        restarted_server.ignore_checkpoints = false;
        restarted_server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut restarted_readers = ReaderRegistry::new();
        restarted_server
            .watch_new_file(
                path,
                new_key,
                restored_checkpoints.get_start(new_key, true),
                &mut restarted_readers,
                &restored_checkpoints,
                true,
            )
            .await;
        let mut lines = Vec::new();
        for (fingerprint, watcher) in restarted_readers.reading_mut() {
            let mut batch = Vec::new();
            read_watcher_batch(watcher, *fingerprint, &mut batch, usize::MAX, |_| {})
                .await
                .unwrap();
            lines.extend(batch.into_iter().map(|line| line.text));
        }
        assert_eq!(
            lines,
            vec![
                Bytes::from_static(b"new-header"),
                Bytes::from_static(b"new-tail")
            ],
            "a reset gzip file must start at the beginning when no record was acknowledged"
        );
    }

    #[tokio::test]
    async fn targeted_pass_does_not_restart_a_gzip_reader_on_a_size_comparison() {
        // Regression test for a bug found in review: the rewrite check compares the reader's
        // position with the file's on-disk size, but for a gzip watcher the position counts
        // *decoded* bytes while the size is *compressed* bytes. Any ordinary compressible file then
        // looks truncated, and restarting it decodes from byte zero and re-emits every record
        // already sent.
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
            out
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log.gz");
        // Highly compressible: decoded length far exceeds the compressed size on disk, which is
        // exactly the shape that tripped the comparison.
        let decoded = "a".repeat(4096) + "\n";
        std::fs::write(&path, encode(decoded.as_bytes()).await).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.gz")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &path,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("the gzip file must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            8192,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        assert!(watcher.is_gzip(), "test setup requires a gzip watcher");
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let position_before = watcher.get_file_position();
        assert!(
            position_before > std::fs::metadata(&path).unwrap().len(),
            "test setup requires the decoded position to exceed the compressed size"
        );

        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let checkpoints = CheckpointsView::default();
        file_server
            .discover_changed_paths(
                &HashSet::from([path.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
            )
            .await;

        let watcher = fp_map.values().next().expect("the watcher remains");
        assert_eq!(
            watcher.get_file_position(),
            position_before,
            "a gzip watcher must not be restarted by a decoded-vs-compressed size comparison"
        );
    }

    #[tokio::test]
    async fn reading_an_appended_gzip_member_advances_the_raw_size_baseline() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
            out
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log.gz");
        let first = encode(b"first\n").await;
        std::fs::write(&path, &first).unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();

        let file_id = FileFingerprint::DevInode(0, 0);
        let mut lines = Vec::new();
        read_watcher_batch(&mut watcher, file_id, &mut lines, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(lines[0].text, b"first"[..]);
        watcher.deactivate().await;

        let mut grown = first.clone();
        grown.extend_from_slice(&encode(b"second\n").await);
        std::fs::write(&path, &grown).unwrap();
        assert!(watcher.check_for_new_data().await.unwrap());
        watcher.reactivate().await.unwrap();
        read_watcher_batch(&mut watcher, file_id, &mut lines, usize::MAX, |_| {})
            .await
            .unwrap();
        assert_eq!(lines[1].text, b"second"[..]);

        let rewritten = encode(b"rewritten-to-a-middling-length\n").await;
        assert!(rewritten.len() > first.len() && rewritten.len() < grown.len());
        std::fs::write(&path, &rewritten).unwrap();
        assert!(
            watcher.shrank_below_reader().await.shrank,
            "the read batch must retain the larger raw-size high-water mark"
        );
    }

    #[tokio::test]
    async fn rekey_watcher_keeps_its_position_for_oldest_first() {
        // Regression test for a bug found in review: `fp_map`'s order is read priority under
        // `oldest_first`, and `shift_remove` + `insert` moved a rekeyed watcher to the tail -- so a
        // newer file drained before an older one that happened to be rewritten.
        let directory = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, b"x\n").unwrap();
            async move {
                FileWatcher::new(
                    path,
                    ReadFrom::Beginning,
                    None,
                    1024,
                    Bytes::from_static(b"\n"),
                    true,
                )
                .await
                .unwrap()
            }
        };
        let oldest = FileFingerprint::DevInode(1, 1);
        let middle = FileFingerprint::DevInode(2, 2);
        let newest = FileFingerprint::DevInode(3, 3);
        let mut fp_map = ReaderRegistry::from([
            (oldest, make("a.log").await),
            (middle, make("b.log").await),
            (newest, make("c.log").await),
        ]);

        let rekeyed = FileFingerprint::DevInode(9, 9);
        let reader_id = fp_map.reader_id(&middle).unwrap();
        let checkpoints = CheckpointsView::default();
        assert!(rekey_watcher(&mut fp_map, &checkpoints, middle, rekeyed));
        assert_eq!(fp_map.reader_id(&rekeyed), Some(reader_id));
        assert_eq!(fp_map.reader_id(&middle), None);

        let order: Vec<FileFingerprint> = fp_map.keys().copied().collect();
        assert_eq!(
            order,
            vec![oldest, rekeyed, newest],
            "a rekeyed watcher must keep its position, not move to the tail"
        );
    }

    /// Regression test for a bug found in review: `watch_new_file` inserted a watcher without
    /// registering it as the owner of its fingerprint, so `update` refused every checkpoint it
    /// produced and a restart reread the whole file.
    #[tokio::test]
    async fn a_newly_watched_file_owns_its_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .clone()
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the file must fingerprint");

        let mut fp_map = ReaderRegistry::new();
        let checkpoints = CheckpointsView::default();
        let stale = FileFingerprint::DevInode(u64::MAX, u64::MAX);
        assert_ne!(stale, file_id);
        file_server
            .watch_new_file(
                path.clone(),
                stale,
                checkpoints.get_start(stale, true),
                &mut fp_map,
                &checkpoints,
                false,
            )
            .await;
        assert_eq!(
            fp_map.len(),
            0,
            "a fingerprint from a different file must not claim this reader"
        );
        assert_eq!(checkpoints.get(stale), None);
        file_server
            .watch_new_file(
                path.clone(),
                file_id,
                checkpoints.get_start(file_id, true),
                &mut fp_map,
                &checkpoints,
                false,
            )
            .await;

        let watcher = fp_map.get(&file_id).expect("the watcher must be installed");
        checkpoints.acknowledge_reader(watcher.generation(), 6);
        assert_eq!(
            checkpoints.get(file_id),
            Some(6),
            "a newly watched file must be able to record its progress"
        );
    }

    #[tokio::test]
    async fn duplicate_startup_paths_keep_one_checkpoint_generation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\nsecond\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let file_id = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .expect("the file must fingerprint");
        let checkpoints = CheckpointsView::default();
        let mut readers = ReaderRegistry::new();

        server
            .watch_new_file(
                path.clone(),
                file_id,
                checkpoints.get_start(file_id, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;
        let first_generation = readers.get(&file_id).unwrap().generation();
        server
            .watch_new_file(
                path,
                file_id,
                checkpoints.get_start(file_id, true),
                &mut readers,
                &checkpoints,
                true,
            )
            .await;

        let reader = readers.get(&file_id).unwrap();
        assert_eq!(
            reader.generation(),
            first_generation,
            "the same inode must not create another startup generation"
        );
        checkpoints.acknowledge_reader(reader.generation(), 6);
        assert_eq!(
            checkpoints.get(file_id),
            Some(6),
            "a discarded duplicate must not pin the persisted position"
        );
    }

    /// Regression test for a bug found in review: a reset to zero under an *unchanged* fingerprint
    /// left the generation alone, so an acknowledgement sent before the reset still matched and
    /// wound the checkpoint back past it -- resuming a restart inside content already discarded.
    #[test]
    fn a_reset_under_the_same_fingerprint_retires_the_previous_generation() {
        let checkpoints = CheckpointsView::default();
        let file_id = FileFingerprint::FirstLinesChecksum(1);

        let before_reset = file_source_common::next_owner_generation();
        checkpoints.register_reader(Some(file_id), before_reset, 500);

        // The reader is repositioned onto new content under the same fingerprint, as a truncation
        // or a same-name replacement does.
        let after_reset = file_source_common::next_owner_generation();
        checkpoints.restart_reader(file_id, before_reset, after_reset);

        // An acknowledgement for a line read before the reset.
        checkpoints.acknowledge_reader(before_reset, 500);
        assert_eq!(
            checkpoints.get(file_id),
            Some(0),
            "an acknowledgement from before the reset must not wind the checkpoint back"
        );

        checkpoints.acknowledge_reader(after_reset, 12);
        assert_eq!(
            checkpoints.get(file_id),
            Some(12),
            "the reader that owns the new content records normally"
        );
    }

    #[tokio::test]
    async fn rekey_watcher_zeroes_the_checkpoint_for_a_restarted_reader() {
        // Regression test for a bug found in review: after an in-place rewrite the reader restarts at
        // zero, but `update_key` carried the *pre-rewrite* offset onto the new fingerprint. A restart
        // before new content arrived would then resume at that stale offset and skip the beginning of
        // the rewritten file.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"line\n").unwrap();

        let old_key = FileFingerprint::DevInode(1, 1);
        let new_key = FileFingerprint::DevInode(2, 2);
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        // A *genuine* restart, not merely a zero offset: an unread watcher also sits at zero, and
        // `rekey_watcher` must carry its resumed checkpoint over rather than discarding it.
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        std::fs::write(&path, b"rewritten\n").unwrap();
        watcher
            .restart_after_rewrite()
            .await
            .expect("restart must succeed");
        assert_eq!(watcher.get_file_position(), 0);
        let mut fp_map = ReaderRegistry::from([(old_key, watcher)]);

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), fp_map[&old_key].generation(), 42);

        assert!(rekey_watcher(&mut fp_map, &checkpoints, old_key, new_key));
        assert_eq!(
            checkpoints.get(new_key),
            Some(0),
            "a restarted reader must not leave a pre-rewrite offset persisted"
        );
    }

    #[tokio::test]
    async fn rekey_watcher_refuses_to_evict_a_colliding_owner() {
        // Two files can share one `FirstLinesChecksum` (identical first lines). Rekeying onto an
        // occupied key would evict the watcher that legitimately owns it, losing its reader and its
        // position, so the collision must be refused and left to the full pass.
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.log");
        let second = directory.path().join("second.log");
        std::fs::write(&first, b"a\n").unwrap();
        std::fs::write(&second, b"b\n").unwrap();

        let stale_key = FileFingerprint::DevInode(1, 1);
        let occupied_key = FileFingerprint::DevInode(2, 2);
        let make = |path: PathBuf| async move {
            FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                true,
            )
            .await
            .unwrap()
        };
        let mut fp_map = ReaderRegistry::from([
            (stale_key, make(first.clone()).await),
            (occupied_key, make(second.clone()).await),
        ]);
        let checkpoints = CheckpointsView::default();

        assert!(
            !rekey_watcher(&mut fp_map, &checkpoints, stale_key, occupied_key),
            "rekeying onto an occupied fingerprint must be refused"
        );
        assert_eq!(
            fp_map
                .get(&occupied_key)
                .map(|watcher| watcher.path.clone()),
            Some(second),
            "the colliding owner must keep its entry"
        );
        assert!(
            fp_map.contains_key(&stale_key),
            "the refused watcher must be left where it was, not dropped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_untracked_alias_uses_the_included_spelling_for_remove_after() {
        let directory = tempfile::tempdir().unwrap();
        let included = directory.path().join("app.log");
        let alias = directory.path().join("alias.log");
        std::fs::write(&included, b"partial").unwrap();
        std::os::unix::fs::symlink(&included, &alias).unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            std::slice::from_ref(&included),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut fp_map = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        file_server
            .discover_changed_paths(
                &HashSet::from([alias.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        let identity = included.canonicalize().unwrap();
        assert_eq!(
            known_small_files.removal_path(&identity),
            Some(included.as_path()),
            "remove_after must use the included target spelling, not its unconfigured alias"
        );
    }

    #[tokio::test]
    async fn expired_small_file_is_revalidated_and_discovered_after_it_completes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"partial").unwrap();
        assert_small_file_is_read_after_it_completes(&directory, &path, None).await;
    }

    /// The expired alias is the spelling checked first; the file behind it must be checked too.
    #[cfg(unix)]
    #[tokio::test]
    async fn expired_small_file_is_revalidated_after_its_alias_disappears() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap().join("app.log");
        std::fs::write(&path, b"partial").unwrap();
        let alias = path.with_file_name("alias.log");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert_small_file_is_read_after_it_completes(&directory, &path, Some(alias)).await;
    }

    /// Complete the short file at `path`, and remove its `alias`, before `remove_after` expires and
    /// without another discovery pass.
    async fn assert_small_file_is_read_after_it_completes(
        directory: &tempfile::TempDir,
        path: &Path,
        alias: Option<PathBuf>,
    ) {
        let includes: Vec<_> = std::iter::once(path.to_owned())
            .chain(alias.clone())
            .collect();
        let paths_provider = crate::paths_provider::Glob::new(
            &includes,
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let checksum_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let emitter = ChecksumFailedCounter(Arc::clone(&checksum_failures));
        let mut server =
            test_file_server_with_emitter(paths_provider, directory.path().to_path_buf(), emitter);
        server.remove_after = Some(Duration::from_millis(250));
        server.glob_minimum_cooldown = Duration::from_secs(3600);
        server.idle_timeout = None;

        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (checkpoint_tx, checkpoint_rx) = tokio::sync::oneshot::channel::<()>();
        let shutdown = Arc::new(std::sync::Mutex::new(Some((shutdown_tx, checkpoint_tx))));
        let shutdown_on_line = Arc::clone(&shutdown);
        let complete_path = path.to_owned();
        let complete_and_fallback_shutdown = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                while checksum_failures.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("initial short-file fingerprint should be observed");

            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(alias) = alias {
                std::fs::remove_file(alias).unwrap();
            }
            std::fs::write(&complete_path, b"now-valid\n").unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            if let Some((shutdown_tx, checkpoint_tx)) = shutdown.lock().unwrap().take() {
                let _shutdown_result = shutdown_tx.send(());
                let _checkpoint_result = checkpoint_tx.send(());
            }
        });

        let checkpoint_dir = tempfile::tempdir().unwrap();
        let sink = CollectSink(Arc::clone(&output)).with(move |batch: Vec<Line>| {
            if batch.iter().any(|line| line.text == b"now-valid"[..])
                && let Some((shutdown_tx, checkpoint_tx)) = shutdown_on_line.lock().unwrap().take()
            {
                let _shutdown_result = shutdown_tx.send(());
                let _checkpoint_result = checkpoint_tx.send(());
            }
            futures::future::ready(Ok::<_, std::convert::Infallible>(batch))
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            server.run(
                sink,
                futures::FutureExt::map(shutdown_rx, |_| ()),
                futures::FutureExt::map(checkpoint_rx, |_| ()),
                Checkpointer::new(checkpoint_dir.path()),
            ),
        )
        .await
        .expect("file server should stop after the test shutdown")
        .unwrap();
        complete_and_fallback_shutdown.await.unwrap();

        assert!(path.exists(), "a completed file must not be unlinked");
        assert!(
            output
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.text == b"now-valid"[..]),
            "the completed file must be discovered and read without waiting for the backstop"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_pass_records_the_configured_spelling_for_a_short_file() {
        // A backend like FSEvents reports a symlinked include's canonical target. Fingerprinting under
        // that spelling would make it the one `remove_after` may unlink -- a file outside the include,
        // possibly shared -- so the watcher's configured path is used instead.
        let directory = tempfile::tempdir().unwrap();
        let target_dir = directory.path().join("physical");
        std::fs::create_dir(&target_dir).unwrap();
        let target = target_dir.join("app.log");
        std::fs::write(&target, b"complete\n").unwrap();

        let link_dir = directory.path().join("logs");
        std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        let configured = link_dir.join("app.log");

        let paths_provider = crate::paths_provider::Glob::new(
            &[link_dir.join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        // Tracked under the configured (symlinked) spelling.
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&configured, &mut known_small_files, &NoopEmitter)
            .await
            .expect("the complete file must fingerprint");
        let watcher = FileWatcher::new(
            configured.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);

        // Rewritten to an unterminated record, so it now lands in `known_small_files`.
        std::fs::write(&target, b"partial").unwrap();

        // The event names the *canonical target*, as FSEvents would.
        file_server
            .discover_changed_paths(
                &HashSet::from([target.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        let canonical_identity = target.canonicalize().unwrap();
        if let Some(removal_path) = known_small_files.removal_path(&canonical_identity) {
            assert_ne!(
                removal_path,
                canonical_identity.as_path(),
                "remove_after must never be handed the canonical target of a symlinked include"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_pass_ignores_paths_outside_the_include_rules() {
        // Regression test for a bug found in review: notify watches whole directories, so events
        // name files the include/exclude rules leave out. Fingerprinting such a path put it into
        // `known_small_files` when short or unterminated, and `remove_after` then deleted a file the
        // user had explicitly excluded.
        let directory = tempfile::tempdir().unwrap();
        let included = directory.path().join("app.log");
        let excluded = directory.path().join("secret.txt");
        std::fs::write(&included, b"line\n").unwrap();
        // No trailing delimiter: this is exactly the shape that lands in `known_small_files`.
        std::fs::write(&excluded, b"short").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let mut fp_map = ReaderRegistry::new();
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        file_server
            .discover_changed_paths(
                &HashSet::from([excluded.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        assert!(
            known_small_files.is_empty(),
            "an excluded path must never enter known_small_files, or remove_after deletes it: {known_small_files:?}"
        );

        // The included file, by contrast, is still processed normally.
        std::fs::write(&included, b"partial").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([included.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;
        assert_eq!(
            known_small_files.len(),
            1,
            "an included short file must still be tracked"
        );
    }

    #[tokio::test]
    async fn targeted_outside_glob_reader_is_fingerprinted_without_remove_after_enrollment() {
        let directory = tempfile::tempdir().unwrap();
        let included = directory.path().join("app.log");
        let archive = directory.path().join("app.log.1");
        std::fs::write(&included, b"initial\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let checksum_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let emitter = ChecksumFailedCounter(Arc::clone(&checksum_failures));
        let mut file_server =
            test_file_server_with_emitter(paths_provider, directory.path().to_path_buf(), emitter);
        file_server.remove_after = Some(Duration::ZERO);

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let mut watcher = idle_test_reader(included.clone()).await;
        watcher.set_file_findable(false);
        std::fs::rename(&included, &archive).unwrap();
        std::fs::write(&included, b"replacement\n").unwrap();

        let key = FileFingerprint::DevInode(0, 0);
        let mut readers = ReaderRegistry::from([(key, watcher)]);
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_removed_paths([archive.clone()]);
        file_server
            .poll_idle_watchers(&mut readers, &mut Vec::new(), &wakeup)
            .await;
        assert!(readers.get(&key).unwrap().path_is_outside_glob());

        std::fs::write(&archive, b"partial").unwrap();
        file_server
            .discover_changed_paths(
                &HashSet::from([archive.clone()]),
                &mut readers,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;
        assert!(
            checksum_failures.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the outside-glob reader must still be fingerprinted"
        );
        assert!(
            known_small_files.is_empty(),
            "an incomplete outside-glob fingerprint must not enter remove_after tracking"
        );

        // This is the same expiry/unlink decision `run` makes for remove_after = 0.
        for (_, removal_path) in known_small_files.expired(Duration::ZERO) {
            tokio::fs::remove_file(removal_path).await.unwrap();
        }
        assert!(archive.exists(), "remove_after must preserve the archive");
        assert!(included.exists(), "the replacement must remain untouched");
    }

    #[tokio::test]
    async fn targeted_pass_checks_each_batch_path_against_its_own_canonical_form() {
        // Regression test for a bug found in review: a debounced batch carries several paths at once.
        // Matching a watcher by asking "is this path anywhere in the batch" (`NotifyWakeup::names`)
        // made any watcher match any path in the batch, so an untracked path B riding along with a
        // tracked path A was treated as accounted for and the full glob pass was skipped -- leaving
        // B unread until the reconciliation backstop.
        let directory = tempfile::tempdir().unwrap();
        let tracked = directory.path().join("tracked.log");
        let untracked = directory.path().join("untracked.log");
        std::fs::write(&tracked, b"tracked\n").unwrap();
        std::fs::write(&untracked, b"brand new\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let tracked_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &tracked,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("tracked.log must fingerprint");
        let watcher = FileWatcher::new(
            tracked.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let mut fp_map = ReaderRegistry::from([(tracked_id, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        // Both paths in one batch: the tracked one must not vouch for the untracked one.
        assert!(
            !file_server
                .discover_changed_paths(
                    &HashSet::from([tracked.clone(), untracked.clone()]),
                    &mut fp_map,
                    &mut known_small_files,
                    &CheckpointsView::default(),
                )
                .await,
            "an untracked path in a multi-path batch must still demand a full glob pass"
        );
    }

    #[tokio::test]
    async fn targeted_pass_defers_to_a_full_pass_for_an_untracked_path() {
        // Regression test for a bug found in review: some notify backends report a brand-new file as
        // `Modify(Data)` with no create event. The targeted pass fingerprinted such a path, found it
        // under neither a tracked fingerprint nor a tracked name, and did nothing -- leaving the file
        // unread until `reconcile_interval` fired. It must instead report that a full glob pass is
        // still owed.
        let directory = tempfile::tempdir().unwrap();
        let tracked = directory.path().join("tracked.log");
        let untracked = directory.path().join("untracked.log");
        std::fs::write(&tracked, b"tracked\n").unwrap();
        std::fs::write(&untracked, b"brand new\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        let tracked_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &tracked,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("tracked.log must fingerprint");
        let watcher = FileWatcher::new(
            tracked.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        let mut fp_map = ReaderRegistry::from([(tracked_id, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([tracked.clone()]);
        wakeup.resolve_canonical_paths().await;
        assert!(
            file_server
                .discover_changed_paths(
                    &HashSet::from([tracked.clone()]),
                    &mut fp_map,
                    &mut known_small_files,
                    &CheckpointsView::default(),
                )
                .await,
            "a tracked path needs no full pass"
        );

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([untracked.clone()]);
        wakeup.resolve_canonical_paths().await;
        assert!(
            !file_server
                .discover_changed_paths(
                    &HashSet::from([untracked.clone()]),
                    &mut fp_map,
                    &mut known_small_files,
                    &CheckpointsView::default(),
                )
                .await,
            "an untracked path must demand a full glob pass so the new file is picked up"
        );
    }

    #[tokio::test]
    async fn targeted_pass_matches_a_watcher_through_its_canonical_alias() {
        // Regression test for a bug found in review: the targeted notify pass compared only the raw
        // event path, while the full pass also consults the canonical paths `NotifyWakeup` resolved.
        // When a file is tracked under one spelling and notify reports another that canonicalizes to
        // the same file, neither side of `matches_path` agreed and the watcher was never nudged --
        // sustained events on the alias kept taking this targeted path, deferring appended data.
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("app.log");
        std::fs::write(&real, b"first\n").unwrap();

        // An alias spelling of the same file that `absolutize` alone cannot reconcile with the
        // event path, so only canonical comparison connects the two. A symlink is the shape the bug
        // was reported for; Windows needs elevation to create one, so a UNC-prefixed path -- the
        // same situation of a distinct raw path with an identical canonical form -- is used there.
        #[cfg(unix)]
        let alias = {
            let alias = directory.path().join("alias.log");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            alias
        };
        #[cfg(windows)]
        let alias = PathBuf::from(format!(
            r"\\?\{}",
            real.to_str().expect("temp path must be valid UTF-8")
        ));
        assert_ne!(alias, real, "the alias must be a distinct raw path");
        assert_eq!(
            std::fs::canonicalize(&alias).unwrap(),
            std::fs::canonicalize(&real).unwrap(),
            "the alias must canonicalize to the same file"
        );

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());

        // The watcher is created on the alias spelling, so `watcher.path` is the alias while the
        // event below names the real path.
        let mut watcher = FileWatcher::new(
            alias.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(
            !watcher.should_read(),
            "test setup requires the watcher to be mid-EOF-backoff"
        );

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&real)
            .unwrap();
        file.write_all(b"second\n").unwrap();
        file.flush().unwrap();

        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(
                &real,
                &mut file_source_common::KnownSmallFiles::default(),
                &NoopEmitter,
            )
            .await
            .expect("app.log must fingerprint");
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let mut known_small_files = file_source_common::KnownSmallFiles::default();

        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([real.clone()]);
        wakeup.resolve_canonical_paths().await;

        file_server
            .discover_changed_paths(
                &HashSet::from([real.clone()]),
                &mut fp_map,
                &mut known_small_files,
                &CheckpointsView::default(),
            )
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert!(
            watcher.should_read(),
            "a watcher held under an alias spelling must be nudged by an event naming the same file"
        );
    }

    #[tokio::test]
    async fn full_discovery_notify_event_wakes_a_quiet_active_watcher() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"first\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .expect("app.log must fingerprint");
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        assert!(
            !watcher.should_read(),
            "the test needs an active reader in EOF backoff"
        );
        let generation = watcher.generation();
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(
            Some(file_id),
            generation,
            fp_map[&file_id].get_file_position(),
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"second\n"))
            .unwrap();
        let mut wakeup = NotifyWakeup::default();
        wakeup.mark_all();
        let _ = file_server
            .discover(
                &mut fp_map,
                &mut known_small_files,
                &checkpoints,
                None,
                &wakeup,
            )
            .await;

        assert!(
            fp_map[&file_id].should_read(),
            "full discovery must clear EOF/quiet throttling when the wakeup names this file"
        );
    }

    #[tokio::test]
    async fn notify_event_reopens_same_name_replacement_with_unchanged_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"old line\nold tail\n").unwrap();

        let paths_provider = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut file_server = test_file_server(paths_provider, directory.path().to_path_buf());
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            true,
        )
        .await
        .unwrap();
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        assert!(watcher.read_line().await.unwrap().raw_line.is_some());
        assert!(watcher.read_line().await.unwrap().raw_line.is_none());
        watcher.deactivate().await;

        let old_metadata = std::fs::metadata(&path).unwrap();
        let replacement_path = directory.path().join("replacement.tmp");
        // Keep the first fingerprint line, size, and mtime unchanged. Only the inode and the
        // later line differ, which is exactly the collision that size/mtime-only polling misses.
        std::fs::write(&replacement_path, b"old line\nnew tail\n").unwrap();
        let replacement = std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement_path)
            .unwrap();
        replacement
            .set_modified(old_metadata.modified().unwrap())
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&replacement_path, &path).unwrap();
        let new_metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(old_metadata.len(), new_metadata.len());
        assert_eq!(
            old_metadata.modified().unwrap(),
            new_metadata.modified().unwrap()
        );

        let mut known_small_files = file_source_common::KnownSmallFiles::default();
        let file_id = file_server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut known_small_files, &NoopEmitter)
            .await
            .unwrap();
        let mut fp_map = ReaderRegistry::from([(file_id, watcher)]);
        let checkpoints = CheckpointsView::default();
        let mut wakeup = NotifyWakeup::default();
        wakeup.add_paths([path.clone()]);
        assert!(
            file_server
                .discover(
                    &mut fp_map,
                    &mut known_small_files,
                    &checkpoints,
                    None,
                    &wakeup,
                )
                .await
                .keep_notify_discovery
        );
        let mut lines = Vec::new();
        file_server
            .poll_idle_watchers(&mut fp_map, &mut lines, &wakeup)
            .await;

        let watcher = fp_map.values_mut().next().unwrap();
        assert!(watcher.is_active());
        let line = watcher
            .read_line()
            .await
            .unwrap()
            .raw_line
            .expect("replacement contents should be read after the notify event");
        assert_eq!(line.bytes.as_ref(), b"old line");
        let line = watcher
            .read_line()
            .await
            .unwrap()
            .raw_line
            .expect("the replacement tail should also be read");
        assert_eq!(line.bytes.as_ref(), b"new tail");
    }

    /// Like `NoopEmitter`, but records the most recent `files_open`/`files_idle` gauge values so
    /// a test can observe whether `FileServer` ever moved a watcher to `Idle`.
    #[derive(Clone)]
    struct OpenIdleCountingEmitter {
        open: Arc<std::sync::atomic::AtomicUsize>,
        idle: Arc<std::sync::atomic::AtomicUsize>,
        open_emissions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl file_source_common::FileSourceInternalEvents for OpenIdleCountingEmitter {
        fn emit_file_added(&self, _path: &Path) {}
        fn emit_file_resumed(&self, _path: &Path, _file_position: u64) {}
        fn emit_file_watch_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_unwatched(
            &self,
            _path: &Path,
            _reached_eof: bool,
            _bytes_unread: Option<u64>,
        ) {
        }
        fn emit_file_deleted(&self, _path: &Path) {}
        fn emit_file_delete_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_fingerprint_read_error(&self, _path: &Path, _error: std::io::Error) {}
        fn emit_file_checkpointed(&self, _count: usize, _duration: Duration) {}
        fn emit_file_checksum_failed(&self, _path: &Path) {}
        fn emit_file_checkpoint_write_error(&self, _error: std::io::Error) {}
        fn emit_files_open(&self, count: usize) {
            self.open.store(count, std::sync::atomic::Ordering::SeqCst);
            self.open_emissions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn emit_files_idle(&self, count: usize) {
            self.idle.store(count, std::sync::atomic::Ordering::SeqCst);
        }
        fn emit_path_globbing_failed(&self, _path: &Path, _error: &std::io::Error) {}
        fn emit_file_line_too_long(&self, _buf: &bytes::BytesMut, _max_size: usize, _size: usize) {}
    }

    /// A `Sink<Vec<Line>>` that just appends everything it's given to a shared `Vec`, for
    /// collecting `FileServer::run`'s output in a test without pulling in a full downstream
    /// pipeline. `futures-util`'s own channel-based sinks aren't guaranteed available here (this
    /// crate depends on `futures-util` with default features disabled), so this is a minimal
    /// hand-rolled implementation instead.
    #[derive(Clone)]
    struct CollectSink(Arc<std::sync::Mutex<Vec<Line>>>);

    impl Sink<Vec<Line>> for CollectSink {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Vec<Line>) -> Result<(), Self::Error> {
            self.0.lock().unwrap().extend(item);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn rotation_drain_reports_oversized_lines_even_at_eof() {
        for contents in [b"oversized\nok\n".as_slice(), b"oversized\n".as_slice()] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.log");
            std::fs::write(&path, contents).unwrap();
            let mut watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                4,
                Bytes::from_static(b"\n"),
                true,
            )
            .await
            .unwrap();
            std::fs::rename(&path, dir.path().join("archive")).unwrap();
            std::fs::write(&path, b"new\n").unwrap();
            let mut discarded = 0;
            let mut lines = Vec::new();
            watcher.retired = true;
            watcher.mark_found();
            read_watcher_batch(
                &mut watcher,
                FileFingerprint::DevInode(1, 1),
                &mut lines,
                1024,
                |_| discarded += 1,
            )
            .await
            .unwrap();
            assert_eq!(discarded, 1);
            assert!(lines.iter().all(|line| line.text == b"ok"[..]));
        }
    }

    #[tokio::test]
    async fn empty_records_consume_the_read_budget() {
        for delimiter in [b"\n".as_slice(), b"\r\n".as_slice()] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("app.log");
            std::fs::write(&path, delimiter.repeat(10)).unwrap();
            let mut watcher = FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::copy_from_slice(delimiter),
                false,
            )
            .await
            .unwrap();
            watcher.retired = true;
            watcher.mark_found();
            let key = FileFingerprint::FirstLinesChecksum(1);
            let mut total_lines = 0;
            while !watcher.dead() {
                let mut batch = Vec::new();
                let consumed = read_watcher_batch(&mut watcher, key, &mut batch, 2, |_| {})
                    .await
                    .unwrap();
                assert!(consumed <= 2 + delimiter.len());
                assert!(
                    batch.len() <= 3,
                    "blank lines must not bypass the scheduling budget"
                );
                assert!(batch.iter().all(|line| line.text.is_empty()));
                total_lines += batch.len();
            }
            assert_eq!(total_lines, 10);
        }
    }

    #[tokio::test]
    async fn oversized_records_yield_without_pretending_to_reach_eof() {
        for delimiter in [b"\n".as_slice(), b"\r\n".as_slice()] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("app.log");
            let mut record = b"oversized".to_vec();
            record.extend_from_slice(delimiter);
            let mut contents = record.repeat(20);
            contents.extend_from_slice(b"ok");
            contents.extend_from_slice(delimiter);
            std::fs::write(&path, &contents).unwrap();
            let mut watcher = FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                4,
                Bytes::copy_from_slice(delimiter),
                false,
            )
            .await
            .unwrap();
            watcher.retired = true;
            watcher.mark_found();
            let key = FileFingerprint::FirstLinesChecksum(1);
            for _ in 0..20 {
                let mut batch = Vec::new();
                let mut discarded = 0;
                let consumed =
                    read_watcher_batch(&mut watcher, key, &mut batch, 8, |_| discarded += 1)
                        .await
                        .unwrap();
                assert_eq!(consumed, record.len());
                assert_eq!(discarded, 1);
                assert!(batch.is_empty());
                assert!(!watcher.reached_eof());
                assert!(!watcher.dead());
                assert_eq!(watcher.emitted_position, 0);
            }
            let mut batch = Vec::new();
            read_watcher_batch(&mut watcher, key, &mut batch, 8, |_| {
                panic!("all oversized records were already reported")
            })
            .await
            .unwrap();
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].text, b"ok"[..]);
            assert_eq!(batch[0].start_offset, (20 * record.len()) as u64);
            assert_eq!(watcher.get_file_position(), contents.len() as u64);
            assert!(watcher.dead());
        }
    }

    #[tokio::test]
    async fn shutdown_drains_each_opened_inode_after_two_short_rotations() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"header\nbaseline\nfirst-tail\nsecond-tail\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            std::slice::from_ref(&path),
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.max_read_bytes = 1;
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        for _ in 0..2 {
            watcher.read_line().await.unwrap().raw_line.unwrap();
        }
        let first_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(key), first_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(key, watcher)]);
        for (archive, contents) in [
            ("first", b"middle".as_slice()),
            ("second", b"latest\ncomplete\n".as_slice()),
        ] {
            std::fs::rename(&path, directory.path().join(archive)).unwrap();
            std::fs::write(&path, contents).unwrap();
            let _ = server
                .discover(
                    &mut readers,
                    &mut small,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await;
        }
        assert_eq!(readers.len(), 3, "all opened inodes must survive discovery");
        assert_eq!(readers.retired_ids().len(), 2);
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        server
            .drain_retired_readers(
                &mut readers,
                &checkpoints,
                &mut CollectSink(Arc::clone(&output)),
            )
            .await
            .unwrap();
        let output = output.lock().unwrap();
        assert_eq!(
            output
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![
                b"first-tail".as_slice(),
                b"second-tail".as_slice(),
                b"middle".as_slice()
            ]
        );
        assert_eq!(output[0].generation, first_generation);
        assert_eq!(output[1].generation, first_generation);
        assert_ne!(output[2].generation, first_generation);
        for line in output.iter().rev() {
            checkpoints.acknowledge_reader(line.generation, line.end_offset);
        }
        assert_eq!(
            checkpoints.get_acknowledged(key),
            Some(output[1].end_offset)
        );
        assert_eq!(readers.values().next().unwrap().get_file_position(), 0);
    }

    #[tokio::test]
    async fn shutdown_respects_oldest_first_before_a_retired_reader() {
        for oldest_first in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let paths = crate::paths_provider::Glob::new(
                &[directory.path().join("*.log")],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths, directory.path().to_path_buf());
            server.oldest_first = oldest_first;
            server.max_read_bytes = 1;
            let mut readers = ReaderRegistry::new();
            for (index, contents) in [
                b"older-one\nolder-two\n".as_slice(),
                b"retired\n".as_slice(),
                b"newest\n".as_slice(),
            ]
            .into_iter()
            .enumerate()
            {
                let path = directory.path().join(format!("{index}.log"));
                std::fs::write(&path, contents).unwrap();
                readers.insert(
                    FileFingerprint::FirstLinesChecksum(index as u64),
                    FileWatcher::new(
                        path,
                        ReadFrom::Beginning,
                        None,
                        1024,
                        Bytes::from_static(b"\n"),
                        false,
                    )
                    .await
                    .unwrap(),
                );
            }
            readers.retire(FileFingerprint::FirstLinesChecksum(1));
            let output = Arc::new(std::sync::Mutex::new(Vec::new()));
            server
                .drain_retired_readers(
                    &mut readers,
                    &CheckpointsView::default(),
                    &mut CollectSink(Arc::clone(&output)),
                )
                .await
                .unwrap();
            {
                let collected = output.lock().unwrap();
                let expected = if oldest_first {
                    vec![
                        b"older-one".as_slice(),
                        b"older-two".as_slice(),
                        b"retired".as_slice(),
                    ]
                } else {
                    vec![b"retired".as_slice()]
                };
                assert_eq!(
                    collected
                        .iter()
                        .map(|line| line.text.as_ref())
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    readers
                        .get(&FileFingerprint::FirstLinesChecksum(2))
                        .unwrap()
                        .get_file_position(),
                    0
                );
                assert!(
                    !readers
                        .get(&FileFingerprint::FirstLinesChecksum(0))
                        .unwrap()
                        .dead()
                );
                // A second shutdown pass has no pending retired reader and must not read other files.
            }
            let before = output.lock().unwrap().len();
            server
                .drain_retired_readers(
                    &mut readers,
                    &CheckpointsView::default(),
                    &mut CollectSink(Arc::clone(&output)),
                )
                .await
                .unwrap();
            assert_eq!(output.lock().unwrap().len(), before);
        }
    }

    #[tokio::test]
    async fn shutdown_bounds_a_retired_reader_while_it_keeps_growing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"x\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.max_read_bytes = 1;

        let key = FileFingerprint::FirstLinesChecksum(1);
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let generation = watcher.generation();
        let mut readers = ReaderRegistry::from([(key, watcher)]);
        assert!(readers.retire(key));
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(key), generation, 0);

        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let append_path = path.clone();
        let mut sink = CollectSink(Arc::clone(&output)).with(move |batch: Vec<Line>| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&append_path)
                .unwrap();
            std::io::Write::write_all(&mut file, b"x\n").unwrap();
            futures::future::ready(Ok::<_, std::convert::Infallible>(batch))
        });
        server
            .drain_retired_readers(&mut readers, &checkpoints, &mut sink)
            .await
            .unwrap();

        let output = output.lock().unwrap();
        assert_eq!(output.len(), 64, "shutdown must stop at its batch budget");
        assert_eq!(checkpoints.get_acknowledged(key), Some(0));
        let retired_id = readers.retired_ids()[0];
        let watcher = readers.get_by_id_mut(retired_id).unwrap();
        assert!(!watcher.dead(), "the reader still has an unread tail");
        assert_eq!(
            watcher.get_file_position(),
            output.last().unwrap().end_offset
        );
        assert!(watcher.get_file_position() < std::fs::metadata(&path).unwrap().len());
    }

    #[tokio::test]
    async fn shutdown_finishes_later_retired_readers_already_at_eof_after_budget_exhaustion() {
        let directory = tempfile::tempdir().unwrap();
        let busy_path = directory.path().join("a-busy.log");
        let eof_path = directory.path().join("b-eof.log");
        std::fs::write(&busy_path, b"x\n".repeat(100)).unwrap();
        std::fs::write(&eof_path, b"finished-tail").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.max_read_bytes = 1;

        let busy_key = FileFingerprint::FirstLinesChecksum(1);
        let eof_key = FileFingerprint::FirstLinesChecksum(2);
        let busy = FileWatcher::new(
            busy_path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let eof = FileWatcher::new(
            eof_path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let busy_generation = busy.generation();
        let eof_generation = eof.generation();
        let mut readers = ReaderRegistry::from([(busy_key, busy), (eof_key, eof)]);
        let eof_id = readers.reader_id(&eof_key).unwrap();
        assert!(readers.retire(busy_key));
        assert!(readers.retire(eof_key));
        let eof_reader = readers.get_by_id_mut(eof_id).unwrap();
        assert!(eof_reader.read_line().await.unwrap().raw_line.is_none());
        assert!(eof_reader.reached_eof());

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(busy_key), busy_generation, 0);
        checkpoints.register_reader(Some(eof_key), eof_generation, 0);
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        server
            .drain_retired_readers(
                &mut readers,
                &checkpoints,
                &mut CollectSink(Arc::clone(&output)),
            )
            .await
            .unwrap();

        let eof_reader = readers.get_by_id_mut(eof_id).unwrap();
        assert!(eof_reader.retired);
        assert!(eof_reader.reached_eof());
        assert!(
            !eof_reader.dead(),
            "without a read batch, the reader must not discard a possibly appended partial line"
        );
        let output = output.lock().unwrap();
        assert!(
            output.iter().all(|line| line.generation != eof_generation),
            "an EOF observation alone must not flush a partial line after the budget is spent"
        );
        assert_eq!(checkpoints.get_acknowledged(eof_key), Some(0));
    }

    #[tokio::test]
    async fn shutdown_oldest_first_error_does_not_finish_a_later_eof_reader() {
        let directory = tempfile::tempdir().unwrap();
        let broken_path = directory.path().join("a-broken.gz");
        let eof_path = directory.path().join("b-eof.log");
        // A gzip magic header followed by an invalid stream makes the older reader fail while
        // decoding, before shutdown reaches the already-EOF newer reader.
        std::fs::write(&broken_path, b"\x1f\x8b\x08\x00not a deflate stream").unwrap();
        std::fs::write(&eof_path, b"complete\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.oldest_first = true;

        let broken_key = FileFingerprint::FirstLinesChecksum(1);
        let eof_key = FileFingerprint::FirstLinesChecksum(2);
        let broken = FileWatcher::new(
            broken_path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let eof = FileWatcher::new(
            eof_path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let broken_generation = broken.generation();
        let eof_generation = eof.generation();
        let mut readers = ReaderRegistry::from([(broken_key, broken), (eof_key, eof)]);
        let eof_id = readers.reader_id(&eof_key).unwrap();
        assert!(readers.retire(eof_key));

        let eof_reader = readers.get_by_id_mut(eof_id).unwrap();
        assert!(eof_reader.read_line().await.unwrap().raw_line.is_some());
        assert!(eof_reader.read_line().await.unwrap().raw_line.is_none());
        assert!(eof_reader.reached_eof());

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(broken_key), broken_generation, 0);
        checkpoints.register_reader(Some(eof_key), eof_generation, 0);
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        server
            .drain_retired_readers(
                &mut readers,
                &checkpoints,
                &mut CollectSink(Arc::clone(&output)),
            )
            .await
            .unwrap();

        assert_eq!(
            checkpoints.get(eof_key),
            Some(0),
            "an older read error must prevent finishing a newer EOF generation"
        );
        assert!(output.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn shutdown_bounds_oldest_first_predecessors_before_a_retired_reader() {
        let directory = tempfile::tempdir().unwrap();
        let older_path = directory.path().join("a-older.log");
        let retired_path = directory.path().join("b-retired.log");
        std::fs::write(&older_path, b"x\n").unwrap();
        std::fs::write(&retired_path, b"retired\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.oldest_first = true;
        server.max_read_bytes = 1;

        let older_key = FileFingerprint::FirstLinesChecksum(1);
        let retired_key = FileFingerprint::FirstLinesChecksum(2);
        let older = FileWatcher::new(
            older_path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let retired = FileWatcher::new(
            retired_path,
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let older_generation = older.generation();
        let retired_generation = retired.generation();
        let mut readers = ReaderRegistry::from([(older_key, older), (retired_key, retired)]);
        assert!(readers.retire(retired_key));
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(older_key), older_generation, 0);
        checkpoints.register_reader(Some(retired_key), retired_generation, 0);

        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let append_path = older_path.clone();
        let mut sink = CollectSink(Arc::clone(&output)).with(move |batch: Vec<Line>| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&append_path)
                .unwrap();
            std::io::Write::write_all(&mut file, b"x\n").unwrap();
            futures::future::ready(Ok::<_, std::convert::Infallible>(batch))
        });
        server
            .drain_retired_readers(&mut readers, &checkpoints, &mut sink)
            .await
            .unwrap();

        let output = output.lock().unwrap();
        assert_eq!(
            output.len(),
            64,
            "shutdown must stop at its shared batch budget"
        );
        assert!(output.iter().all(|line| line.text == b"x"[..]));
        assert_eq!(checkpoints.get_acknowledged(retired_key), Some(0));
        let retired_id = readers.retired_ids()[0];
        assert_eq!(
            readers
                .get_by_id_mut(retired_id)
                .unwrap()
                .get_file_position(),
            0,
            "oldest-first shutdown must not pass the continuously written predecessor"
        );
    }

    #[tokio::test]
    async fn a_matching_fingerprint_cannot_replace_a_different_open_inode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"header\nold-tail\n").unwrap();
        let mut fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 1,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let key = fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut old = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        old.read_line().await.unwrap().raw_line.unwrap();
        let identity = old.identity().unwrap();
        assert!(
            fingerprinter
                .fingerprint_matches_identity(&path, Some(key), identity)
                .await
        );
        std::fs::rename(&path, directory.path().join("archive")).unwrap();
        std::fs::write(&path, b"header\nnew-tail\n").unwrap();
        assert!(
            !fingerprinter
                .fingerprint_matches_identity(&path, Some(key), identity)
                .await
        );
        assert!(old.update_path_if_same_identity(path).await.is_err());
        assert_eq!(old.identity(), Some(identity));
        assert_eq!(
            old.read_line().await.unwrap().raw_line.unwrap().bytes,
            b"old-tail"[..]
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Scenario tests keep setup, actions and assertions in one place."
    )]
    #[tokio::test]
    async fn a_retired_short_reader_can_finish_its_fingerprint_at_an_archive_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"original\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let original = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(original), watcher.generation(), 0);
        let mut readers = ReaderRegistry::from([(original, watcher)]);

        std::fs::rename(&path, directory.path().join("first")).unwrap();
        std::fs::write(&path, b"middle").unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        let middle_generation = readers.get(&original).unwrap().generation();
        assert!(checkpoints.reader_needs_fingerprint(middle_generation));

        let hidden_archive = directory.path().join("second");
        std::fs::rename(&path, &hidden_archive).unwrap();
        std::fs::write(&path, b"latest\n").unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        // The writer completes the old inode only after it has rotated a second time.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&hidden_archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"\n"))
            .unwrap();
        let archive = directory.path().join("middle.log");
        std::fs::rename(hidden_archive, &archive).unwrap();
        let middle = server
            .fingerprinter
            .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;
        assert!(!checkpoints.reader_needs_fingerprint(middle_generation));
        assert_eq!(checkpoints.get_acknowledged(middle), Some(0));
        let restored = readers
            .get(&middle)
            .expect("a bound included archive must be restored to the discovery index");
        assert_eq!(restored.path, archive);
        assert!(!restored.retired);
        assert_eq!(
            readers.len(),
            3,
            "discovering an archive must not create a duplicate reader"
        );

        let mut lines = Vec::new();
        read_watcher_batch(
            readers.get_mut(&middle).unwrap(),
            middle,
            &mut lines,
            1024,
            |_| {},
        )
        .await
        .unwrap();
        let line = lines
            .iter()
            .find(|line| line.generation == middle_generation)
            .unwrap();
        assert_eq!(line.text, b"middle"[..]);
        assert_eq!(line.file_id, middle);
        checkpoints.acknowledge_reader(line.generation, line.end_offset);
        assert_eq!(checkpoints.get_acknowledged(middle), Some(7));
        assert_eq!(checkpoints.get_acknowledged(original), Some(0));
    }

    #[tokio::test]
    async fn included_idle_archive_remains_tracked_after_late_appends() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        std::fs::write(&path, b"old-header\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        watcher.read_line().await.unwrap().raw_line.unwrap();
        watcher.deactivate().await;
        assert!(watcher.is_idle());
        let old_identity = watcher.identity().unwrap();
        let old_generation = watcher.generation();

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"new-header\nnew-tail\n").unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"late-tail\n"))
            .unwrap();
        let discovered_paths = server.paths_provider.paths();
        assert_eq!(
            discovered_paths.first(),
            Some(&path),
            "the replacement is discovered before the archive"
        );

        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = readers
            .get_mut(&old_key)
            .expect("an included archive must retain its discovery key");
        assert_eq!(watcher.path, archive);
        assert!(
            watcher.is_active(),
            "the idle archive reader must be reopened"
        );
        assert!(!watcher.retired);
        assert_eq!(watcher.identity(), Some(old_identity));

        let mut lines = Vec::new();
        read_watcher_batch(watcher, old_key, &mut lines, 1024, |_| {})
            .await
            .unwrap();
        assert_eq!(
            lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<_>>(),
            vec![b"late-tail".as_slice()]
        );
        assert!(!watcher.dead());
    }

    #[tokio::test]
    async fn included_idle_archive_resets_its_checkpoint_if_truncated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        std::fs::write(&path, b"old-header\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        watcher.read_line().await.unwrap().raw_line.unwrap();
        assert_eq!(watcher.get_file_position(), 11);
        watcher.deactivate().await;
        let old_generation = watcher.generation();

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&archive, b"rewritten\n").unwrap();
        std::fs::write(&path, b"new-header\nnew-tail\n").unwrap();
        let rewritten_key = server
            .fingerprinter
            .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
            .await
            .unwrap();
        assert_ne!(rewritten_key, old_key);

        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = readers
            .get_mut(&rewritten_key)
            .expect("a rebound included archive must be restored");
        assert_eq!(watcher.path, archive);
        assert!(!watcher.retired);
        assert_eq!(watcher.get_file_position(), 0);
        assert_ne!(watcher.generation(), old_generation);
        assert_eq!(checkpoints.get_acknowledged(old_key), None);
        assert_eq!(checkpoints.get_acknowledged(rewritten_key), Some(0));
    }

    #[tokio::test]
    async fn included_active_archive_resets_its_checkpoint_if_truncated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        std::fs::write(&path, b"old-header\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        watcher.read_line().await.unwrap().raw_line.unwrap();
        assert!(
            watcher.is_active(),
            "the reader must stay active for this path"
        );
        assert_eq!(watcher.get_file_position(), 11);
        let old_generation = watcher.generation();

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&archive, b"rewritten\n").unwrap();
        std::fs::write(&path, b"new-header\nnew-tail\n").unwrap();
        let rewritten_key = server
            .fingerprinter
            .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
            .await
            .unwrap();
        assert_ne!(rewritten_key, old_key);

        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = readers
            .get_mut(&rewritten_key)
            .expect("a rebound included archive must be restored");
        assert_eq!(watcher.path, archive);
        assert!(!watcher.retired);
        assert!(watcher.is_active());
        assert_eq!(watcher.get_file_position(), 0);
        assert_ne!(watcher.generation(), old_generation);
        assert_eq!(checkpoints.get_acknowledged(old_key), None);
        assert_eq!(checkpoints.get_acknowledged(rewritten_key), Some(0));
    }

    /// Neither the size nor the format shows this rewrite, only the fingerprint does.
    #[tokio::test]
    async fn included_archive_is_read_from_the_start_after_a_larger_rewrite() {
        for (idle, rewritten, complete) in [
            (false, b"new-a\nnew-b\n".as_slice(), true),
            (true, b"new-a\nnew-b\n", true),
            (false, b"new-a without its end", false),
            (true, b"new-a without its end", false),
        ] {
            let case = format!("idle={idle}, complete={complete}");
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("a-current.log");
            let archive = directory.path().join("z-archive.log");
            std::fs::write(&path, b"old\n").unwrap();
            let paths = crate::paths_provider::Glob::new(
                &[directory.path().join("*.log")],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths, directory.path().to_path_buf());
            let mut small = file_source_common::KnownSmallFiles::default();
            let old_key = fingerprint(&mut server, &path).await;
            let mut watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            watcher.read_line().await.unwrap().raw_line.unwrap();
            if idle {
                watcher.deactivate().await;
            }
            let identity = watcher.identity().unwrap();
            let checkpoints = CheckpointsView::default();
            checkpoints.register_reader(Some(old_key), watcher.generation(), 4);
            let mut readers = ReaderRegistry::from([(old_key, watcher)]);

            std::fs::rename(&path, &archive).unwrap();
            std::fs::write(&archive, rewritten).unwrap();
            std::fs::write(&path, b"current\n").unwrap();
            let _ = server
                .discover(
                    &mut readers,
                    &mut small,
                    &checkpoints,
                    None,
                    &NotifyWakeup::default(),
                )
                .await;

            assert!(!readers.contains_key(&old_key), "{case}");
            assert_eq!(checkpoints.get_acknowledged(old_key), None, "{case}");
            let (_, watcher) = readers
                .reading_mut()
                .find(|(_, watcher)| watcher.identity() == Some(identity))
                .expect("the archive must keep its reader");
            assert_eq!(watcher.retired, !complete, "{case}");
            assert_eq!(
                checkpoints.reader_needs_fingerprint(watcher.generation()),
                !complete,
                "{case}"
            );
            let mut lines = Vec::new();
            read_watcher_batch(watcher, old_key, &mut lines, 1024, |_| {})
                .await
                .unwrap();
            let first_line = lines.first().map(|line| line.text.as_ref());
            let expected = rewritten.split(|byte| *byte == b'\n').next();
            assert_eq!(first_line, expected, "{case}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_symlink_matched_by_a_wildcard_leaves_coverage_incomplete() {
        for (include, target, covered) in [
            ("logs/*/*.log", "../data/current", false),
            ("logs/**/*.log", "../data/current", false),
            // Nothing matches behind these links yet.
            ("logs/*/*.log", "../data/empty", false),
            ("logs/*/nested/*.log", "../data/empty", false),
            ("logs/**/*.log", "../data/empty", false),
            ("logs/*/*.log", "../data/missing", false),
            ("logs/**/*.log", "../data/missing", false),
            // Links in the literal part of a pattern have watches of their own.
            ("logs/link/*.log", "../data/current", true),
            ("logs/link/*/*.log", "../data/current", true),
            ("logs/link/**/*.log", "../data/current", true),
            ("data/v1/*/*.log", "../data/current", true),
            // A wildcard also matches files, and no directory is reached through this link.
            ("logs/*/*.log", "../data/v1/app.log", true),
            ("logs/**/*.log", "../data/v1/app.log", true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            std::fs::create_dir_all(root.join("data/v1/nested")).unwrap();
            std::fs::create_dir(root.join("data/empty")).unwrap();
            std::fs::create_dir(root.join("logs")).unwrap();
            std::fs::write(root.join("data/v1/app.log"), b"first\n").unwrap();
            std::fs::write(root.join("data/v1/nested/app.log"), b"second\n").unwrap();
            std::os::unix::fs::symlink("v1", root.join("data/current")).unwrap();
            let link = root.join("logs/link");
            std::os::unix::fs::symlink(target, &link).unwrap();

            let pattern = root.join(include);
            let mut discovery = NotifyDiscovery::new(std::slice::from_ref(&pattern), &NoopEmitter)
                .await
                .unwrap();
            let paths = crate::paths_provider::Glob::new(
                &[pattern],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths, root.to_path_buf());
            let mut readers = ReaderRegistry::new();
            let mut small = file_source_common::KnownSmallFiles::default();
            let checkpoints = CheckpointsView::default();
            let wakeup = NotifyWakeup::default();
            let _ = server
                .discover(
                    &mut readers,
                    &mut small,
                    &checkpoints,
                    Some(&mut discovery),
                    &wakeup,
                )
                .await;
            assert_eq!(
                !discovery.has_uncovered_roots(),
                covered,
                "{include} with {target}"
            );

            if !covered {
                std::fs::remove_file(&link).unwrap();
                let _ = server
                    .discover(
                        &mut readers,
                        &mut small,
                        &checkpoints,
                        Some(&mut discovery),
                        &wakeup,
                    )
                    .await;
                assert!(!discovery.has_uncovered_roots(), "{include} with {target}");
            }
        }
    }

    #[tokio::test]
    async fn rewritten_skipped_gzip_archive_gets_a_new_checkpoint_generation() {
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
            out
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.gz");
        let archive = directory.path().join("z-archive.gz");
        let original = encode(&b"old backlog line\n".repeat(4096)).await;
        let replacement = encode(b"new archive generation\n").await;
        assert!(replacement.len() < original.len());
        std::fs::write(&path, original).unwrap();

        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.gz")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Checkpoint(128),
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(watcher.get_file_position(), 128);
        assert!(
            watcher.read_line().await.unwrap().raw_line.is_none(),
            "the checkpointed gzip backlog must remain skipped"
        );
        let old_generation = watcher.generation();

        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        // Discovery sees the replacement path first, retiring the old reader, then finds the
        // rewritten gzip inode at its archive path and must reset that reader's checkpoint.
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&archive, replacement).unwrap();
        std::fs::write(&path, b"current generation\n").unwrap();
        let rewritten_key = server
            .fingerprinter
            .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
            .await
            .unwrap();
        assert_ne!(rewritten_key, old_key);
        assert_eq!(server.paths_provider.paths().first(), Some(&path));

        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let watcher = readers
            .get_mut(&rewritten_key)
            .expect("a rebound included archive must be restored");
        let rewritten_generation = watcher.generation();
        assert_eq!(watcher.path, archive);
        assert!(!watcher.retired);
        assert!(watcher.is_active());
        assert_eq!(watcher.get_file_position(), 0);
        assert_ne!(rewritten_generation, old_generation);
        assert!(
            watcher.read_line().await.unwrap().raw_line.is_none(),
            "reconciliation must reset the checkpoint without decoding skipped gzip history"
        );

        assert_eq!(
            checkpoints.get_acknowledged(old_key),
            None,
            "the rewritten archive must not retain the old content's checkpoint"
        );
        assert_eq!(checkpoints.get_acknowledged(rewritten_key), Some(0));
        assert!(
            !checkpoints.reader_needs_fingerprint(rewritten_generation),
            "the new generation should be bound to the confirmed archive fingerprint"
        );
    }

    #[tokio::test]
    async fn truncated_retired_reader_waits_for_a_confirmed_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a-current.log");
        let archive = directory.path().join("z-archive.log");
        std::fs::write(&path, b"old-header-one\nold-header-two\nold-tail\n").unwrap();
        let paths = crate::paths_provider::Glob::new(
            &[directory.path().join("*.log")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();
        let mut server = test_file_server(paths, directory.path().to_path_buf());
        server.fingerprinter = Fingerprinter::new(
            file_source_common::FingerprintStrategy::FirstLinesChecksum {
                ignored_header_bytes: 0,
                lines: 2,
            },
            1024,
            true,
        );
        let mut small = file_source_common::KnownSmallFiles::default();
        let old_key = server
            .fingerprinter
            .fingerprint_or_emit(&path, &mut small, &NoopEmitter)
            .await
            .unwrap();
        let mut watcher = FileWatcher::new(
            path.clone(),
            ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        while watcher.read_line().await.unwrap().raw_line.is_some() {}
        let old_identity = watcher.identity().unwrap();
        let old_generation = watcher.generation();
        let checkpoints = CheckpointsView::default();
        checkpoints.register_reader(Some(old_key), old_generation, watcher.get_file_position());
        let mut readers = ReaderRegistry::from([(old_key, watcher)]);

        // Rotation exposes an archive whose inode is still tracked, then truncates that inode to
        // fewer lines than the checksum strategy needs. Its old fingerprint must not be reused.
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&archive, b"tiny\n").unwrap();
        std::fs::write(&path, b"current-one\ncurrent-two\n").unwrap();
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        let retired_id = RetiredIdentityIndex::default()
            .find(&readers, old_identity)
            .unwrap();
        let watcher = readers.get_by_id_mut(retired_id).unwrap();
        let rewritten_generation = watcher.generation();
        assert_ne!(rewritten_generation, old_generation);
        assert_eq!(watcher.get_file_position(), 0);
        assert!(checkpoints.reader_needs_fingerprint(rewritten_generation));
        assert_eq!(checkpoints.get_acknowledged(old_key), None);

        // Once the archive has enough complete lines, the same generation binds to its actual
        // fingerprint, not to the checkpoint key from the discarded content.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&archive)
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"late-second-line\n"))
            .unwrap();
        let rewritten_key = server
            .fingerprinter
            .fingerprint_or_emit(&archive, &mut small, &NoopEmitter)
            .await
            .unwrap();
        assert_ne!(rewritten_key, old_key);
        let _ = server
            .discover(
                &mut readers,
                &mut small,
                &checkpoints,
                None,
                &NotifyWakeup::default(),
            )
            .await;

        assert!(!checkpoints.reader_needs_fingerprint(rewritten_generation));
        assert_eq!(checkpoints.get_acknowledged(old_key), None);
        assert_eq!(checkpoints.get_acknowledged(rewritten_key), Some(0));
    }

    #[tokio::test]
    async fn oldest_first_rotation_waits_for_the_older_backlog() {
        for older_contents in [
            b"older\nolder\nolder\nolder\n".as_slice(),
            b"\n\n\n\n\n\n\n\n".as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let older = dir.path().join("a.log");
            let newer = dir.path().join("z.log");
            std::fs::write(&older, older_contents).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            std::fs::write(&newer, b"newer\nnewer\n").unwrap();
            let paths = crate::paths_provider::Glob::new(
                &[dir.path().join("*.log")],
                &[],
                glob::MatchOptions::default(),
                NoopEmitter,
            )
            .unwrap();
            let mut server = test_file_server(paths, dir.path().to_path_buf());
            server.oldest_first = true;
            server.max_read_bytes = 4;
            server.glob_minimum_cooldown = Duration::ZERO;
            server.idle_timeout = None;
            let collected = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let (checkpoint_tx, checkpoint_rx) = tokio::sync::oneshot::channel::<()>();
            let mut shutdown = Some((shutdown_tx, checkpoint_tx));
            let mut rotated = false;
            let sink = CollectSink(Arc::clone(&collected)).with(move |batch: Vec<Line>| {
                if !batch.is_empty() && !rotated {
                    std::fs::rename(&newer, newer.with_extension("archive")).unwrap();
                    std::fs::write(&newer, b"replacement\n").unwrap();
                    rotated = true;
                }
                if batch.iter().any(|line| line.text == b"replacement"[..]) {
                    let (data, checkpoint) = shutdown.take().unwrap();
                    data.send(()).unwrap();
                    checkpoint.send(()).unwrap();
                }
                futures::future::ready(Ok::<_, std::convert::Infallible>(batch))
            });
            tokio::time::timeout(
                Duration::from_secs(10),
                server.run(
                    sink,
                    futures::FutureExt::map(shutdown_rx, |_| ()),
                    futures::FutureExt::map(checkpoint_rx, |_| ()),
                    Checkpointer::new(dir.path()),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let got = collected
                .lock()
                .unwrap()
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>();
            let mut expected = if older_contents.starts_with(b"\n") {
                vec![Bytes::new(); 8]
            } else {
                vec![Bytes::from_static(b"older"); 4]
            };
            expected.extend(["newer", "newer", "replacement"].map(Bytes::from));
            assert_eq!(got, expected);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Scenario tests keep setup, actions and assertions in one place."
    )]
    #[tokio::test]
    async fn idle_gzip_watcher_resumes_appended_member_after_idle_close() {
        // End-to-end regression test: a gzip watcher reads member 1, goes idle (handle closed)
        // after `idle_timeout`, then member 2 is appended. Reactivation must read only member 2,
        // not lose it and not replay member 1.
        use async_compression::tokio::bufread::GzipEncoder;
        use tokio::io::AsyncReadExt as _;

        use crate::paths_provider::Glob;

        async fn encode(data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
            out
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("idle_gzip.gz");
        std::fs::write(&path, encode(b"first\n").await).unwrap();

        let paths_provider = Glob::new(
            &[dir.path().join("*.gz")],
            &[],
            glob::MatchOptions::default(),
            NoopEmitter,
        )
        .unwrap();

        let checkpoint_dir = tempfile::tempdir().unwrap();
        let checkpointer =
            file_source_common::checkpointer::Checkpointer::new(checkpoint_dir.path());

        let idle_timeout = Duration::from_millis(50);
        let emitter = OpenIdleCountingEmitter {
            open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            idle: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            open_emissions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let file_server = FileServer {
            paths_provider,
            max_read_bytes: 1024 * 1024,
            ignore_checkpoints: true,
            read_from: ReadFrom::Beginning,
            ignore_before: None,
            max_line_bytes: 1024,
            line_delimiter: Bytes::from_static(b"\n"),
            data_dir: checkpoint_dir.path().to_path_buf(),
            glob_minimum_cooldown: Duration::from_millis(20),
            fingerprinter: file_source_common::Fingerprinter::new(
                file_source_common::FingerprintStrategy::FirstLinesChecksum {
                    ignored_header_bytes: 0,
                    lines: 1,
                },
                1024,
                true,
            ),
            oldest_first: false,
            remove_after: None,
            emitter: emitter.clone(),
            rotate_wait: Duration::from_secs(3600),
            discovery_mode: FileDiscoveryMode::PollingOnly,
            reconcile_interval: Duration::from_secs(3600),
            idle_timeout: Some(idle_timeout),
        };

        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = CollectSink(Arc::clone(&lines));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (checkpointer_shutdown_tx, checkpointer_shutdown_rx) =
            tokio::sync::oneshot::channel::<()>();

        let run_handle = tokio::spawn(file_server.run(
            sink,
            futures::FutureExt::map(shutdown_rx, |_| ()),
            futures::FutureExt::map(checkpointer_shutdown_rx, |_| ()),
            checkpointer,
        ));

        // Wait for the member to be read, confirming the watcher actually started up correctly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if !lines.lock().unwrap().is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the gzip member to be read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Wait for the watcher to be idle-closed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if emitter.idle.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the watcher to go idle"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            emitter.open.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a skipped gzip backlog must not be reported as an open file"
        );

        // Append member 2 after the handle has been closed.
        let mut combined = encode(b"first\n").await;
        combined.extend_from_slice(&encode(b"second\n").await);
        std::fs::write(&path, &combined).unwrap();

        // Only "second" should show up; "first" must not be replayed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let got: Vec<String> = lines
                .lock()
                .unwrap()
                .iter()
                .map(|l| String::from_utf8_lossy(&l.text).into_owned())
                .collect();
            if got.iter().any(|l| l == "second") {
                assert_eq!(got, vec!["first".to_string(), "second".to_string()]);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the appended gzip member to be read; got {got:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        drop(shutdown_tx);
        drop(checkpointer_shutdown_tx);
        run_handle.await.expect("file_server task panicked").ok();
    }
}
