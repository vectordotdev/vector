use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    time::Duration,
};

use async_compression::tokio::bufread::GzipEncoder;
use bytes::Bytes;
use file_source_common::{
    Checkpointer, Clock, FileFingerprint, FingerprintStrategy, Fingerprinter, MonotonicInstant,
    ReadFrom,
};
use proptest::prelude::*;
use tokio::io::AsyncReadExt as _;

use crate::{
    file_server::{FileServer, FileServerState, Line},
    scheduler::{
        AdaptiveEventScheduler, AdaptiveSchedulerConfig, FsEventSource, LegacyPollingScheduler,
        NoopFsEventSource, ReadScheduler,
    },
};

use super::{
    action::{DstConfig, NUM_SLOTS, SimAction},
    clock::SimClock,
    emitter::RecordingEmitter,
    fs::{EventDelivery, FsStats, SimFileSystem, SimPathsProvider},
};

/// Quiescent summary returned by a completed DST run for lockstep differential comparison.
#[derive(Debug)]
pub struct DstOutcome {
    /// Delivered lines per stream `ino`.
    pub delivered_by_ino: BTreeMap<u64, Vec<String>>,
    /// Streams that were unlinked/moved outside glob (or partially-checkpointed gzip)
    /// across a `Restart`, or expired `rotate_wait_secs`, where earlier draining can
    /// legitimately deliver more lines.
    pub lost_across_restart_inos: HashSet<u64>,
    /// Streams that experienced an unpersisted restart or transient `EACCES` reopen.
    pub allow_replay_inos: HashSet<u64>,
    /// Final sorted list of paths remaining in `SimFileSystem`.
    pub final_paths: Vec<PathBuf>,
    /// Cumulative filesystem operation counters.
    #[allow(dead_code)]
    pub fs_stats: FsStats,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum StreamCompleteness {
    #[default]
    Complete,
    /// Unlinked or moved outside the watched glob before `FileServer` ever discovered it.
    UnfindableBeforeDiscovery,
    /// Unlinked or moved outside the watched glob before a `Restart`.
    LostAcrossRestart,
    /// Unfindable file exceeded `rotate_wait_secs` while still having unread lines.
    ExpiredRotateWait,
}

#[derive(Default)]
struct StreamModel {
    /// Complete non-oversized lines written to this stream, in order.
    expected_lines: Vec<String>,
    /// Incomplete bytes written without a trailing `\n` yet.
    pending_partial: String,
    /// Total newlines written (including oversized lines), used to determine
    /// whether `FirstLinesChecksum { lines }` threshold was reached.
    total_newlines: usize,
    /// Total uncompressed bytes written to this stream.
    bytes_written: u64,
    /// Uncompressed byte offset immediately after the last non-oversized expected line.
    expected_end_offset: u64,
    /// Highest `end_offset` ever delivered for this stream (persists across restarts
    /// so replay counts never mask unread suffixes).
    max_end_offset: u64,
    completeness: StreamCompleteness,
    /// True if THIS specific stream experienced an unpersisted restart or
    /// transient `EACCES` reopen, allowing at-least-once redelivery for this
    /// stream without relaxing verification on unrelated streams.
    allow_replay: bool,
}

#[derive(Clone)]
struct SlotEntry {
    path: PathBuf,
    ino: u64,
    is_symlink: bool,
    is_gzip: bool,
}

/// Deterministic simulation runner executing a `proptest`-generated [`SimAction`]
/// trace against [`FileServerState`] + [`SimFileSystem`] + [`SimClock`].
pub struct DstRunner<
    S: ReadScheduler = LegacyPollingScheduler,
    Ev: FsEventSource = NoopFsEventSource,
> {
    config: DstConfig,
    clock: SimClock,
    fs: SimFileSystem,
    emitter: RecordingEmitter,
    checkpointer: Checkpointer<SimFileSystem, SimClock>,
    state:
        Option<FileServerState<SimPathsProvider, RecordingEmitter, SimFileSystem, SimClock, S, Ev>>,
    make_scheduler: Box<dyn Fn(&DstConfig) -> S + Send>,
    make_event_source: Box<dyn Fn(&SimFileSystem) -> Ev + Send>,
    active_slots: Vec<Option<SlotEntry>>,
    /// Rotated files that remain inside `/logs/*` and can still receive appends.
    rotated_in_glob: Vec<(PathBuf, u64)>,
    /// Files moved outside `/logs/*` or unlinked (cannot be re-opened after `Restart`),
    /// mapped to the monotonic timestamp when they became unfindable.
    unfindable_since: HashMap<u64, MonotonicInstant>,
    /// Paths currently marked unreadable (`EACCES`).
    unreadable_paths: HashSet<PathBuf>,
    models: BTreeMap<u64, StreamModel>,
    /// Delivered lines per stream across the entire run (may include at-least-once
    /// redeliveries after an unacked or crashed-checkpoint restart).
    delivered_by_ino: HashMap<u64, Vec<String>>,
    /// Per-stream `end_offset` high-water mark within the *current* server epoch
    /// (must be strictly monotonic within an epoch).
    epoch_offset_by_ino: HashMap<u64, u64>,
    /// Mapping from `FileFingerprint` -> `ino` learned from tagged lines or `DevInode`.
    fp_to_ino: HashMap<FileFingerprint, u64>,
    /// Lines emitted by `FileServer` that have not yet been acknowledged into `CheckpointsView`:
    /// `(ino, file_id, end_offset)`.
    pending_acks: Vec<(u64, FileFingerprint, u64)>,
    /// Stream `ino`s that have delivered/acked lines since their last durable `CheckpointFlush`.
    dirty_streams: HashSet<u64>,
    line_counter: u64,
    rot_counter: u64,
}

impl DstRunner<LegacyPollingScheduler, NoopFsEventSource> {
    pub async fn new(config: DstConfig) -> Self {
        Self::new_with(
            config,
            EventDelivery::Normal,
            |_| LegacyPollingScheduler::default(),
            |_| NoopFsEventSource,
        )
        .await
    }
}

impl<S: ReadScheduler, Ev: FsEventSource> DstRunner<S, Ev> {
    #[cfg(test)]
    pub fn fs(&self) -> &SimFileSystem {
        &self.fs
    }

    pub async fn new_with(
        config: DstConfig,
        delivery: EventDelivery,
        make_scheduler: impl Fn(&DstConfig) -> S + Send + 'static,
        make_event_source: impl Fn(&SimFileSystem) -> Ev + Send + 'static,
    ) -> Self {
        let clock = SimClock::new();
        let fs = SimFileSystem::new(clock.clone());
        fs.set_max_bytes_per_read(config.max_bytes_per_read);
        fs.set_event_delivery(delivery);
        let emitter = RecordingEmitter::new();
        let mut checkpointer =
            Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
        let server = build_server(&fs, emitter.clone(), &config);
        let scheduler = make_scheduler(&config);
        let event_source = make_event_source(&fs);
        let state = FileServerState::init_with_scheduler(
            server,
            &mut checkpointer,
            fs.clone(),
            clock.clone(),
            scheduler,
            event_source,
        )
        .await;

        Self {
            config,
            clock,
            fs,
            emitter,
            checkpointer,
            state: Some(state),
            make_scheduler: Box::new(make_scheduler),
            make_event_source: Box::new(make_event_source),
            active_slots: vec![None; NUM_SLOTS],
            rotated_in_glob: Vec::new(),
            unfindable_since: HashMap::new(),
            unreadable_paths: HashSet::new(),
            models: BTreeMap::new(),
            delivered_by_ino: HashMap::new(),
            epoch_offset_by_ino: HashMap::new(),
            fp_to_ino: HashMap::new(),
            pending_acks: Vec::new(),
            dirty_streams: HashSet::new(),
            line_counter: 0,
            rot_counter: 0,
        }
    }

    fn min_fingerprint_lines(&self) -> usize {
        match self.config.strategy {
            FingerprintStrategy::DevInode => 0,
            FingerprintStrategy::FirstLinesChecksum { lines, .. } => lines,
        }
    }

    async fn drain_step(&mut self) -> Result<usize, TestCaseError> {
        let mut batch = Vec::new();
        let state = self.state.as_mut().expect("server running");
        let _ = state.step(&mut batch).await;
        let delivered = batch.len();
        let mut bytes_per_file: HashMap<u64, usize> = HashMap::new();
        let max_per_tick = self
            .config
            .max_read_bytes
            .saturating_add(self.config.max_line_bytes);
        for line in batch {
            let text = String::from_utf8(line.text.to_vec())
                .map_err(|e| TestCaseError::fail(format!("invalid utf8: {e}")))?;
            let ino = self.resolve_line_ino(&line, &text)?;
            self.pending_acks.push((ino, line.file_id, line.end_offset));
            self.dirty_streams.insert(ino);

            let entry = bytes_per_file.entry(ino).or_insert(0);
            *entry = entry.saturating_add(text.len());
            prop_assert!(
                *entry <= max_per_tick,
                "ino={}: per-tick read budget exceeded ({} > {})",
                ino,
                *entry,
                max_per_tick
            );

            // Within a single server epoch (no restart), offsets for a stream must never go backward.
            if let Some(&prev_end) = self.epoch_offset_by_ino.get(&ino) {
                prop_assert!(
                    line.end_offset >= prev_end,
                    "ino={}: offset regressed within epoch ({} < {})",
                    ino,
                    line.end_offset,
                    prev_end
                );
            }
            self.epoch_offset_by_ino.insert(ino, line.end_offset);
            if let Some(model) = self.models.get_mut(&ino) {
                model.max_end_offset = model.max_end_offset.max(line.end_offset);
            }
            self.delivered_by_ino.entry(ino).or_default().push(text);
        }

        // If any unfindable file has now exceeded `rotate_wait_secs` while still
        // having unread expected lines (tracked via replay-independent byte offsets),
        // `FileServer::step` legitimately expired its watcher.
        let now = self.clock.now();
        let rotate_wait = Duration::from_secs(self.config.rotate_wait_secs);
        for (&ino, &since) in &self.unfindable_since {
            if now.saturating_duration_since(since) >= rotate_wait
                && let Some(model) = self.models.get_mut(&ino)
                && model.completeness == StreamCompleteness::Complete
                && model.max_end_offset < model.expected_end_offset
            {
                model.completeness = StreamCompleteness::ExpiredRotateWait;
            }
        }
        Ok(delivered)
    }

    fn resolve_line_ino(&mut self, line: &Line, text: &str) -> Result<u64, TestCaseError> {
        if let FileFingerprint::DevInode(_, ino) = line.file_id {
            self.fp_to_ino.entry(line.file_id).or_insert(ino);
            return Ok(ino);
        }
        if let Some(ino) = text
            .strip_prefix("ino=")
            .and_then(|rest| rest.split(':').next())
            .and_then(|id| id.parse::<u64>().ok())
        {
            self.fp_to_ino.entry(line.file_id).or_insert(ino);
            return Ok(ino);
        }
        if let Some(&ino) = self.fp_to_ino.get(&line.file_id) {
            return Ok(ino);
        }
        Err(TestCaseError::fail(format!(
            "could not attribute line {text:?} (fp={:?}) to any stream",
            line.file_id
        )))
    }

    fn ack_pending(&mut self) {
        let state = self.state.as_ref().expect("server running");
        for (_ino, file_id, end_offset) in self.pending_acks.drain(..) {
            state.checkpoints().update(file_id, end_offset);
        }
    }

    fn ensure_plain_slot(&mut self, slot: usize) -> Option<(PathBuf, u64)> {
        if let Some(entry) = &self.active_slots[slot] {
            if entry.is_gzip {
                return None;
            }
            return Some((entry.path.clone(), entry.ino));
        }
        let path = PathBuf::from(format!("/logs/slot_{slot}.log"));
        let ino = self.fs.create_file(&path);
        self.active_slots[slot] = Some(SlotEntry {
            path: path.clone(),
            ino,
            is_symlink: false,
            is_gzip: false,
        });
        self.models.entry(ino).or_default();
        Some((path, ino))
    }

    fn finish_partial(&mut self, path: &PathBuf, ino: u64) {
        let model = self.models.get_mut(&ino).unwrap();
        if !model.pending_partial.is_empty() {
            self.fs.append_bytes(path, b"\n");
            model.bytes_written += 1;
            model.expected_end_offset = model.bytes_written;
            let completed = std::mem::take(&mut model.pending_partial);
            model.expected_lines.push(completed);
            model.total_newlines += 1;
        }
    }

    fn append_line_to_stream(&mut self, path: &PathBuf, ino: u64) {
        let model = self.models.get_mut(&ino).unwrap();
        self.line_counter += 1;
        let payload = if model.pending_partial.is_empty() {
            format!("ino={ino}:seq={}", self.line_counter)
        } else {
            format!("_cont_{}", self.line_counter)
        };
        let bytes = format!("{payload}\n");
        self.fs.append_bytes(path, bytes.as_bytes());
        model.bytes_written += bytes.len() as u64;
        model.expected_end_offset = model.bytes_written;
        let full_line = format!("{}{payload}", model.pending_partial);
        model.pending_partial.clear();
        model.expected_lines.push(full_line);
        model.total_newlines += 1;
    }

    async fn create_gzip_in_slot(&mut self, slot: usize, members: u8) {
        if self.active_slots[slot].is_some() {
            return;
        }
        self.rot_counter += 1;
        let path = PathBuf::from(format!("/logs/slot_{slot}_{}.gz", self.rot_counter));
        let ino = self.fs.create_file(&path);
        let mut expected = Vec::new();
        let mut compressed = Vec::new();
        let mut total_plain_bytes = 0u64;
        for m in 0..members {
            let mut member_plain = String::new();
            // Write 2 lines per member so even `FirstLinesChecksum { lines: 2 }` fingerprints it.
            for k in 0..2 {
                self.line_counter += 1;
                let line = format!("ino={ino}:gz_m{m}_l{k}_seq={}", self.line_counter);
                member_plain.push_str(&line);
                member_plain.push('\n');
                expected.push(line);
            }
            total_plain_bytes += member_plain.len() as u64;
            let mut out = Vec::new();
            GzipEncoder::new(member_plain.as_bytes())
                .read_to_end(&mut out)
                .await
                .unwrap();
            compressed.extend_from_slice(&out);
        }
        self.fs.append_bytes(&path, &compressed);
        self.models.insert(
            ino,
            StreamModel {
                total_newlines: expected.len(),
                expected_lines: expected,
                pending_partial: String::new(),
                bytes_written: total_plain_bytes,
                expected_end_offset: total_plain_bytes,
                max_end_offset: 0,
                completeness: StreamCompleteness::Complete,
                allow_replay: false,
            },
        );
        self.active_slots[slot] = Some(SlotEntry {
            path,
            ino,
            is_symlink: false,
            is_gzip: true,
        });
    }

    async fn rotate_slot(&mut self, slot: usize, outside_glob: bool) -> Result<(), TestCaseError> {
        let Some(entry) = self.active_slots[slot].take() else {
            return Ok(());
        };
        if entry.is_symlink || entry.is_gzip || self.unreadable_paths.contains(&entry.path) {
            self.active_slots[slot] = Some(entry);
            return Ok(());
        }
        self.finish_partial(&entry.path, entry.ino);
        if outside_glob {
            // Ensure discovery before moving outside the glob so the watcher has an open fd.
            self.clock.advance(Duration::from_secs(1));
            self.drain_step().await?;
        }
        self.rot_counter += 1;
        let rotated = if outside_glob {
            PathBuf::from(format!("/archive/slot_{slot}.log.{}", self.rot_counter))
        } else {
            PathBuf::from(format!("/logs/slot_{slot}.log.{}", self.rot_counter))
        };
        self.fs.rename_file(&entry.path, &rotated).unwrap();
        if outside_glob {
            self.unfindable_since.insert(entry.ino, self.clock.now());
            if self.models[&entry.ino].total_newlines < self.min_fingerprint_lines() {
                self.models.get_mut(&entry.ino).unwrap().completeness =
                    StreamCompleteness::UnfindableBeforeDiscovery;
            }
        } else {
            self.rotated_in_glob.push((rotated, entry.ino));
        }
        let new_ino = self.fs.create_file(&entry.path);
        self.active_slots[slot] = Some(SlotEntry {
            path: entry.path,
            ino: new_ino,
            is_symlink: false,
            is_gzip: false,
        });
        self.models.entry(new_ino).or_default();
        Ok(())
    }

    async fn symlink_rotate_slot(&mut self, slot: usize) -> Result<(), TestCaseError> {
        if let Some(entry) = &self.active_slots[slot]
            && (!entry.is_symlink || self.unreadable_paths.contains(&entry.path))
        {
            return Ok(());
        }
        if let Some(old) = self.active_slots[slot].take() {
            self.finish_partial(&old.path, old.ino);
            // Ensure discovery before retargeting symlink away from old target.
            self.clock.advance(Duration::from_secs(1));
            self.drain_step().await?;
            // Old target lives under `/targets/...` (outside `/logs/*`).
            self.unfindable_since.insert(old.ino, self.clock.now());
            if self.models[&old.ino].total_newlines < self.min_fingerprint_lines() {
                self.models.get_mut(&old.ino).unwrap().completeness =
                    StreamCompleteness::UnfindableBeforeDiscovery;
            }
        }
        self.rot_counter += 1;
        let link = PathBuf::from(format!("/logs/sym_{slot}.log"));
        let target = PathBuf::from(format!("/targets/sym_{slot}_{}.log", self.rot_counter));
        let ino = self.fs.create_file(&target);
        self.fs.set_symlink(&link, &target);
        self.models.entry(ino).or_default();
        self.active_slots[slot] = Some(SlotEntry {
            path: link,
            ino,
            is_symlink: true,
            is_gzip: false,
        });
        Ok(())
    }

    async fn restart_server(&mut self, step_idx: usize) -> Result<(), TestCaseError> {
        // Only streams with unpersisted/unacked lines may replay after restart.
        for &ino in &self.dirty_streams {
            if let Some(model) = self.models.get_mut(&ino) {
                model.allow_replay = true;
            }
        }
        self.pending_acks.clear();
        self.state = None;
        prop_assert_eq!(
            self.fs.active_open_handles(),
            0,
            "step={}: fd leak after FileServer drop",
            step_idx
        );

        // Any file that is unlinked or moved outside `/logs/*` cannot be re-opened by
        // a brand-new FileServer process.
        for &ino in self.unfindable_since.keys() {
            if let Some(model) = self.models.get_mut(&ino)
                && model.completeness != StreamCompleteness::UnfindableBeforeDiscovery
            {
                model.completeness = StreamCompleteness::LostAcrossRestart;
            }
        }

        self.epoch_offset_by_ino.clear();
        let mut new_cp =
            Checkpointer::new_with(&PathBuf::from("/data"), self.fs.clone(), self.clock.clone());
        let new_server = build_server(&self.fs, self.emitter.clone(), &self.config);
        let scheduler = (self.make_scheduler)(&self.config);
        let event_source = (self.make_event_source)(&self.fs);
        self.state = Some(
            FileServerState::init_with_scheduler(
                new_server,
                &mut new_cp,
                self.fs.clone(),
                self.clock.clone(),
                scheduler,
                event_source,
            )
            .await,
        );

        // Gzip files with an existing recovered checkpoint are opened as `FileReader::Null`
        // on restart (pinned by `zoo_gzip_partial_checkpoint_restart_drops_remainder`).
        let cp_view = new_cp.view();
        let recovered_inos: HashSet<u64> = self
            .fp_to_ino
            .iter()
            .filter_map(|(&fp, &ino)| cp_view.get(fp).map(|_| ino))
            .collect();
        for entry in self.active_slots.iter().flatten() {
            if entry.is_gzip
                && recovered_inos.contains(&entry.ino)
                && let Some(model) = self.models.get_mut(&entry.ino)
            {
                model.completeness = StreamCompleteness::LostAcrossRestart;
            }
        }

        self.checkpointer = new_cp;
        Ok(())
    }

    fn append_empty_line_in_slot(&mut self, slot: usize) {
        if let Some(entry) = &self.active_slots[slot]
            && !entry.is_gzip
        {
            let (path, ino) = (entry.path.clone(), entry.ino);
            let model = self.models.get_mut(&ino).unwrap();
            // Only emit empty lines after at least 1 tagged line so the stream's
            // fingerprint is already mapped to `ino`, and not mid-partial-line.
            if !model.expected_lines.is_empty() && model.pending_partial.is_empty() {
                self.fs.append_bytes(&path, b"\n");
                model.bytes_written += 1;
                model.expected_end_offset = model.bytes_written;
                model.expected_lines.push(String::new());
                model.total_newlines += 1;
            }
        }
    }

    fn append_partial_in_slot(&mut self, slot: usize) {
        const CONTINUATION_HEADROOM: usize = 24;
        if let Some(entry) = &self.active_slots[slot]
            && !entry.is_gzip
            && !self.unreadable_paths.contains(&entry.path)
        {
            let (path, ino) = (entry.path.clone(), entry.ino);
            let model = self.models.get_mut(&ino).unwrap();
            let is_first = model.pending_partial.is_empty();
            let chunk = if is_first {
                format!("ino={ino}:part={}", self.line_counter + 1)
            } else {
                "_mid".to_string()
            };
            // Keep partial lines below `max_line_bytes` (with headroom for `_cont_<n>`)
            // so completed partials are not discarded as oversized lines or split across EOF.
            if model.pending_partial.len() + chunk.len() + CONTINUATION_HEADROOM
                >= self.config.max_line_bytes
            {
                return;
            }
            if is_first {
                self.line_counter += 1;
            }
            self.fs.append_bytes(&path, chunk.as_bytes());
            model.bytes_written += chunk.len() as u64;
            model.pending_partial.push_str(&chunk);
        }
    }

    fn append_oversized_in_slot(&mut self, slot: usize) {
        if let Some((path, ino)) = self.ensure_plain_slot(slot) {
            let model = self.models.get_mut(&ino).unwrap();
            if model.pending_partial.is_empty() {
                self.line_counter += 1;
                let prefix = format!("ino={ino}:big={}:", self.line_counter);
                let pad_len = self.config.max_line_bytes + 32;
                let mut oversized = prefix.into_bytes();
                oversized.resize(oversized.len() + pad_len, b'X');
                oversized.push(b'\n');
                self.fs.append_bytes(&path, &oversized);
                model.bytes_written += oversized.len() as u64;
                model.total_newlines += 1;
            }
        }
    }

    async fn unlink_slot(&mut self, slot: usize) -> Result<(), TestCaseError> {
        if let Some(entry) = self.active_slots[slot].take() {
            if !entry.is_gzip {
                self.finish_partial(&entry.path, entry.ino);
            }
            if self.unreadable_paths.remove(&entry.path) {
                self.fs.set_readable(&entry.path, true);
                self.epoch_offset_by_ino.remove(&entry.ino);
            }
            self.clock.advance(Duration::from_secs(1));
            self.drain_step().await?;
            self.fs.unlink_file(&entry.path).unwrap();
            self.unfindable_since.insert(entry.ino, self.clock.now());
            if self.models[&entry.ino].total_newlines < self.min_fingerprint_lines() {
                self.models.get_mut(&entry.ino).unwrap().completeness =
                    StreamCompleteness::UnfindableBeforeDiscovery;
            }
        }
        Ok(())
    }

    async fn toggle_readable_slot(&mut self, slot: usize) {
        if let Some(entry) = &self.active_slots[slot] {
            let path = entry.path.clone();
            let ino = entry.ino;
            if self.unreadable_paths.remove(&path) {
                self.fs.set_readable(&path, true);
                self.epoch_offset_by_ino.remove(&ino);
                // Rediscover the recovered watcher immediately so a subsequent
                // `AppendPartial` + `Step` before the next glob cooldown does not
                // flush a torn line while the watcher is still marked unfindable.
                self.state
                    .as_mut()
                    .expect("server running")
                    .discover_files()
                    .await;
            } else {
                // Known bug (pinned by `zoo_transient_eacces_tears_partial_line`):
                // EACCES while a partial line is buffered causes `!file_findable()`
                // to flush the incomplete line without a newline.
                if !self.models[&ino].pending_partial.is_empty() {
                    return;
                }
                if let Some(model) = self.models.get_mut(&ino) {
                    model.allow_replay = true;
                }
                self.unreadable_paths.insert(path.clone());
                self.fs.set_readable(&path, false);
            }
        }
    }

    pub async fn execute_action(
        &mut self,
        step_idx: usize,
        action: &SimAction,
    ) -> Result<(), TestCaseError> {
        match *action {
            SimAction::AppendLine { slot } => {
                if let Some((path, ino)) = self.ensure_plain_slot(slot) {
                    self.append_line_to_stream(&path, ino);
                }
            }
            SimAction::AppendEmptyLine { slot } => self.append_empty_line_in_slot(slot),
            SimAction::AppendPartial { slot } => self.append_partial_in_slot(slot),
            SimAction::AppendOversizedLine { slot } => self.append_oversized_in_slot(slot),
            SimAction::AppendToRotated { rotated_idx } => {
                if !self.rotated_in_glob.is_empty() {
                    let idx = rotated_idx % self.rotated_in_glob.len();
                    let (path, ino) = self.rotated_in_glob[idx].clone();
                    self.append_line_to_stream(&path, ino);
                }
            }
            SimAction::CreateEmptyFile { slot } => {
                if self.active_slots[slot].is_none() {
                    let path = PathBuf::from(format!("/logs/slot_{slot}.log"));
                    let ino = self.fs.create_file(&path);
                    self.active_slots[slot] = Some(SlotEntry {
                        path,
                        ino,
                        is_symlink: false,
                        is_gzip: false,
                    });
                    self.models.entry(ino).or_default();
                }
            }
            SimAction::CreateGzipFile { slot, members } => {
                self.create_gzip_in_slot(slot, members).await;
            }
            SimAction::Rotate { slot } => self.rotate_slot(slot, false).await?,
            SimAction::RotateOutsideGlob { slot } => self.rotate_slot(slot, true).await?,
            SimAction::SymlinkRotate { slot } => self.symlink_rotate_slot(slot).await?,
            SimAction::Unlink { slot } => self.unlink_slot(slot).await?,
            SimAction::ToggleReadable { slot } => self.toggle_readable_slot(slot).await,
            SimAction::Step { advance_ms } => {
                self.clock.advance(Duration::from_millis(advance_ms));
                self.drain_step().await?;
            }
            SimAction::AdvanceClock { advance_secs } => {
                self.clock.advance(Duration::from_secs(advance_secs));
            }
            SimAction::AckPending => self.ack_pending(),
            SimAction::CheckpointFlush { crash_bytes } => {
                if let Some(n) = crash_bytes {
                    self.fs.inject_partial_write_crash(Some(n));
                    drop(self.checkpointer.write_checkpoints().await);
                    // Clear in case `write_checkpoints` was a no-op (state unchanged).
                    self.fs.inject_partial_write_crash(None);
                } else {
                    self.checkpointer
                        .write_checkpoints()
                        .await
                        .map_err(|e| TestCaseError::fail(format!("write_checkpoints: {e}")))?;
                    // Clear replay eligibility per file: any stream with no remaining
                    // unacknowledged lines now has its latest offset persisted on disk.
                    let unacked_inos: HashSet<u64> =
                        self.pending_acks.iter().map(|(ino, _, _)| *ino).collect();
                    self.dirty_streams.retain(|ino| unacked_inos.contains(ino));
                }
            }
            SimAction::Restart => self.restart_server(step_idx).await?,
            SimAction::InjectFsOverflow => self.fs.inject_event_overflow(),
        }

        // Open OS handles must never exceed active watchers (watchers using
        // `FileReader::Null` for already-checkpointed gzip files hold 0 handles).
        let state_ref = self.state.as_ref().unwrap();
        let open_count = state_ref.open_file_count();
        prop_assert!(
            self.fs.active_open_handles() <= open_count,
            "step={}: active_open_handles ({}) > open_file_count ({})",
            step_idx,
            self.fs.active_open_handles(),
            open_count
        );

        // Scheduler internal timer heap must stay strictly O(N) bounded under churn.
        let heap_limit = open_count.saturating_mul(4).max(64);
        prop_assert!(
            state_ref.scheduler_pending_timers() <= heap_limit,
            "step={}: scheduler_pending_timers ({}) exceeded O(N) bound ({})",
            step_idx,
            state_ref.scheduler_pending_timers(),
            heap_limit
        );

        // Event-source watch registrations must never leak past active watchers.
        prop_assert!(
            state_ref.watched_event_count() <= open_count,
            "step={}: watched_event_count ({}) > open_file_count ({})",
            step_idx,
            state_ref.watched_event_count(),
            open_count
        );
        Ok(())
    }

    async fn drain_until_quiescent(&mut self) -> Result<(), TestCaseError> {
        // Drain until quiescent: advance only 1ms while actively reading lines
        // (so busy rotated archives do not expire `rotate_wait` mid-drain), and
        // advance 11s only on idle steps to clear glob cooldown and the 10s idle cliff.
        let max_drain_steps = self
            .models
            .values()
            .map(|m| m.total_newlines)
            .sum::<usize>()
            .saturating_add(64);
        let mut consecutive_idle = 0usize;
        for _ in 0..max_drain_steps {
            let delivered = self.drain_step().await?;
            self.ack_pending();
            if delivered > 0 {
                consecutive_idle = 0;
                self.clock.advance(Duration::from_millis(1));
            } else {
                consecutive_idle += 1;
                if consecutive_idle >= 3 {
                    break;
                }
                self.clock.advance(Duration::from_secs(11));
            }
        }
        Ok(())
    }

    pub async fn finish_and_verify(mut self) -> Result<DstOutcome, TestCaseError> {
        // Restore readability on all files so transient EACCES recovers cleanly.
        for path in self.unreadable_paths.drain() {
            self.fs.set_readable(&path, true);
        }
        self.epoch_offset_by_ino.clear();

        // Finish any pending partial lines on active slots.
        let slots = std::mem::take(&mut self.active_slots);
        for entry in slots.into_iter().flatten() {
            if !entry.is_gzip {
                self.finish_partial(&entry.path, entry.ino);
            }
        }

        self.drain_until_quiescent().await?;

        let min_lines = self.min_fingerprint_lines();
        for (&ino, model) in &self.models {
            let got = self
                .delivered_by_ino
                .get(&ino)
                .map_or(&[][..], Vec::as_slice);
            verify_stream(ino, model, got, min_lines)?;
        }

        self.state = None;
        prop_assert_eq!(
            self.fs.active_open_handles(),
            0,
            "fd leak at end of simulation"
        );

        let lost_across_restart_inos: HashSet<u64> = self
            .models
            .iter()
            .filter(|(_, m)| {
                matches!(
                    m.completeness,
                    StreamCompleteness::LostAcrossRestart | StreamCompleteness::ExpiredRotateWait
                )
            })
            .map(|(&ino, _)| ino)
            .collect();
        let allow_replay_inos: HashSet<u64> = self
            .models
            .iter()
            .filter(|(_, m)| m.allow_replay)
            .map(|(&ino, _)| ino)
            .collect();
        let delivered_by_ino: BTreeMap<u64, Vec<String>> =
            self.delivered_by_ino.into_iter().collect();

        Ok(DstOutcome {
            delivered_by_ino,
            lost_across_restart_inos,
            allow_replay_inos,
            final_paths: self.fs.all_paths(),
            fs_stats: self.fs.stats(),
        })
    }
}

fn verify_stream(
    ino: u64,
    model: &StreamModel,
    got: &[String],
    min_lines: usize,
) -> Result<(), TestCaseError> {
    if model.total_newlines < min_lines
        || model.completeness == StreamCompleteness::UnfindableBeforeDiscovery
    {
        return Ok(());
    }

    match model.completeness {
        StreamCompleteness::UnfindableBeforeDiscovery => Ok(()),
        StreamCompleteness::LostAcrossRestart => {
            for line in got {
                prop_assert!(
                    model.expected_lines.contains(line),
                    "ino={}: unexpected line {:?} not in expected {:?}",
                    ino,
                    line,
                    model.expected_lines
                );
            }
            Ok(())
        }
        StreamCompleteness::ExpiredRotateWait => {
            if model.allow_replay {
                verify_at_least_once(ino, model, got, true)
            } else {
                prop_assert!(
                    got.len() <= model.expected_lines.len(),
                    "ino={}: delivered {} lines > expected {}",
                    ino,
                    got.len(),
                    model.expected_lines.len()
                );
                prop_assert_eq!(
                    got,
                    &model.expected_lines[..got.len()],
                    "ino={}: expired rotated file prefix diverged from ground truth",
                    ino
                );
                Ok(())
            }
        }
        StreamCompleteness::Complete => {
            if model.allow_replay {
                verify_at_least_once(ino, model, got, false)
            } else {
                prop_assert_eq!(
                    got,
                    model.expected_lines.as_slice(),
                    "ino={}: delivered lines diverged from ground truth",
                    ino
                );
                Ok(())
            }
        }
    }
}

fn verify_at_least_once(
    ino: u64,
    model: &StreamModel,
    got: &[String],
    prefix_only: bool,
) -> Result<(), TestCaseError> {
    let mut first_seen = Vec::new();
    let mut seen = HashSet::new();
    let mut empty_delivered = 0usize;
    for line in got {
        prop_assert!(
            model.expected_lines.contains(line),
            "ino={}: unexpected line {:?}",
            ino,
            line
        );
        if line.is_empty() {
            empty_delivered += 1;
        } else if seen.insert(line.clone()) {
            first_seen.push(line.clone());
        }
    }
    let expected_non_empty: Vec<String> = model
        .expected_lines
        .iter()
        .filter(|l| !l.is_empty())
        .cloned()
        .collect();
    if prefix_only {
        prop_assert!(
            first_seen.len() <= expected_non_empty.len(),
            "ino={}: delivered more unique lines than expected",
            ino
        );
        prop_assert_eq!(
            first_seen.as_slice(),
            &expected_non_empty[..first_seen.len()],
            "ino={}: expired rotated file prefix order violated",
            ino
        );
    } else {
        let expected_empty = model.expected_lines.len() - expected_non_empty.len();
        prop_assert_eq!(
            first_seen,
            expected_non_empty,
            "ino={}: at-least-once order/completeness violated",
            ino
        );
        prop_assert!(
            empty_delivered >= expected_empty,
            "ino={}: missing empty lines ({} < {})",
            ino,
            empty_delivered,
            expected_empty
        );
    }
    Ok(())
}

fn build_server(
    fs: &SimFileSystem,
    emitter: RecordingEmitter,
    config: &DstConfig,
) -> FileServer<SimPathsProvider, RecordingEmitter> {
    FileServer {
        paths_provider: fs.paths_provider(&["/logs/*"], &[]),
        max_read_bytes: config.max_read_bytes,
        ignore_checkpoints: false,
        read_from: ReadFrom::Beginning,
        ignore_before: None,
        max_line_bytes: config.max_line_bytes,
        line_delimiter: Bytes::from_static(b"\n"),
        data_dir: PathBuf::from("/data"),
        glob_minimum_cooldown: Duration::from_secs(1),
        fingerprinter: Fingerprinter::new(config.strategy.clone(), config.max_line_bytes, false),
        oldest_first: config.oldest_first,
        remove_after: config.remove_after_secs.map(Duration::from_secs),
        emitter,
        rotate_wait: Duration::from_secs(config.rotate_wait_secs),
    }
}

/// Runs a `proptest`-generated `(DstConfig, Vec<SimAction>)` scenario against
/// `FileServerState` with [`LegacyPollingScheduler`].
pub fn run_dst_scenario(config: DstConfig, actions: &[SimAction]) -> Result<(), TestCaseError> {
    run_dst_scenario_outcome(config, actions).map(|_| ())
}

/// Same as [`run_dst_scenario`], returning the quiescent [`DstOutcome`] for differential assertions.
pub fn run_dst_scenario_outcome(
    config: DstConfig,
    actions: &[SimAction],
) -> Result<DstOutcome, TestCaseError> {
    run_dst_with(
        config,
        actions,
        EventDelivery::Normal,
        |_| LegacyPollingScheduler::default(),
        |_| NoopFsEventSource,
    )
}

/// Runs a `proptest`-generated `(DstConfig, Vec<SimAction>)` scenario against
/// `FileServerState` with [`AdaptiveEventScheduler`] + [`SimFsEventSource`].
pub fn run_dst_scenario_adaptive(
    config: DstConfig,
    actions: &[SimAction],
    delivery: EventDelivery,
) -> Result<(), TestCaseError> {
    run_dst_scenario_adaptive_outcome(config, actions, delivery).map(|_| ())
}

/// Same as [`run_dst_scenario_adaptive`], returning the quiescent [`DstOutcome`] for differential assertions.
pub fn run_dst_scenario_adaptive_outcome(
    config: DstConfig,
    actions: &[SimAction],
    delivery: EventDelivery,
) -> Result<DstOutcome, TestCaseError> {
    run_dst_with(
        config,
        actions,
        delivery,
        |cfg| {
            AdaptiveEventScheduler::new(AdaptiveSchedulerConfig {
                oldest_first: cfg.oldest_first,
                ..AdaptiveSchedulerConfig::default()
            })
        },
        SimFileSystem::event_source,
    )
}

fn run_dst_with<S: ReadScheduler, Ev: FsEventSource>(
    config: DstConfig,
    actions: &[SimAction],
    delivery: EventDelivery,
    make_scheduler: impl Fn(&DstConfig) -> S + Send + 'static,
    make_event_source: impl Fn(&SimFileSystem) -> Ev + Send + 'static,
) -> Result<DstOutcome, TestCaseError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("build current-thread tokio runtime");
    rt.block_on(async move {
        let mut runner =
            DstRunner::new_with(config, delivery, make_scheduler, make_event_source).await;
        for (step_idx, action) in actions.iter().enumerate() {
            runner.execute_action(step_idx, action).await?;
        }
        runner.finish_and_verify().await
    })
}
