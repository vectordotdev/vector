mod bytes_unread;
mod experiment;
mod experiment_no_truncations;

use std::{
    collections::{HashSet, VecDeque},
    io::Write,
    path::PathBuf,
    str, thread,
};

use async_compression::tokio::bufread::GzipEncoder;
use bytes::{Bytes, BytesMut};
use quickcheck::{Arbitrary, Gen};
use tokio::{io::AsyncReadExt as _, time::Instant};

use super::{
    EOF_READ_BACKOFF_MAX, EOF_READ_BACKOFF_MIN, FileWatcher, MAX_RELOCATED_PATHS, SKIP_CHUNK_BYTES,
    SkipPrefixReader, WatcherState, identify_event_paths, is_gzipped, null_reader,
};

#[tokio::test]
async fn overflowed_relocation_history_rejects_copy_handoffs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("app.log");
    std::fs::write(&path, b"header\n").unwrap();
    let mut watcher = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .unwrap();

    for index in 0..=MAX_RELOCATED_PATHS {
        watcher.remember_relocated_path(PathBuf::from(format!("former-{index}")), None);
    }

    assert!(watcher.path_was_relocated_from(std::path::Path::new("former-0"), None, None));
}

#[tokio::test]
async fn canonical_form_matches_a_different_relocated_path_spelling() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("app.log");
    std::fs::write(&path, b"header\n").unwrap();
    let mut watcher = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .unwrap();
    let former = PathBuf::from("app.log");
    let canonical = PathBuf::from("physical/app.log");
    let alias = PathBuf::from("alias.log");
    watcher.remember_relocated_path(former, Some(canonical.clone()));

    assert!(watcher.path_was_relocated_from(&alias, Some(&canonical), None));
}

async fn gzip_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
    out
}

// Welcome.
//
// This suite of tests is structured as an interpreter of file system
// actions. You'll find two interpreters here, `experiment` and
// `experiment_no_truncations`. These differ in one key respect: the later
// does not interpret the 'truncation' instruction.
//
// What do I mean by all this? Well, what we're trying to do is validate the
// behaviour of the file_watcher in the presence of arbitrary file-system
// actions. These actions we call `FWAction`.
#[derive(Clone, Debug)]
pub enum FileWatcherAction {
    WriteLine(String),
    RotateFile,
    DeleteFile,
    TruncateFile,
    Read,
    Pause(u32),
    Exit,
}
// WriteLine writes an arbitrary line of text -- plus newline -- RotateFile
// rotates the file as a log rotator might etc etc. Our interpreter
// functions take these instructions and apply them to the system under test
// (SUT), being a file_watcher pointed at a certain directory on-disk. In
// this way we can drive the behaviour of file_watcher. Validation requires
// a model, which we scattered between the interpreters -- as the model
// varies slightly in the presence of truncation vs. not -- and FWFile.
pub struct FileWatcherFile {
    contents: Vec<u8>,
    read_idx: usize,
    previous_read_size: usize,
    reads_available: usize,
}
// FWFile mimics an actual Unix file, at least for our purposes here. The
// operations available on FWFile have to do with reading and writing lines,
// truncation and resets, which mimic a delete/create cycle on the file
// system. The function `FWFile::read_line` is the most complex and you're
// warmly encouraged to read the documentation present there.
impl FileWatcherFile {
    pub fn new() -> FileWatcherFile {
        FileWatcherFile {
            contents: vec![],
            read_idx: 0,
            previous_read_size: 0,
            reads_available: 0,
        }
    }

    pub fn reset(&mut self) {
        self.contents.clear();
        self.read_idx = 0;
        self.previous_read_size = 0;
        self.reads_available = 0;
    }

    pub fn truncate(&mut self) {
        self.reads_available = 0;
        self.contents.clear();
    }

    pub fn write_line(&mut self, input: &str) {
        self.contents.extend_from_slice(input.as_bytes());
        self.contents.push(b'\n');
        self.reads_available += 1;
    }

    /// Read a line from storage, if a line is available to be read.
    pub fn read_line(&mut self) -> Option<String> {
        // FWFile mimics a unix file being read in a buffered fashion,
        // driven by file_watcher. We _have_ to keep on top of where the
        // reader's read index -- called read_idx -- is between reads and
        // the size of the file -- called previous_read_size -- in the event
        // of truncation.
        //
        // If we detect in file_watcher that a truncation has happened then
        // the buffered reader is seeked back to 0. This is performed in
        // like kind when we reset read_idx to 0, as in the following case
        // where there are no reads available.
        if self.contents.is_empty() && self.reads_available == 0 {
            self.read_idx = 0;
            self.previous_read_size = 0;
            return None;
        }
        // Now, the above is done only when nothing has been written to the
        // FWFile or the contents have been totally removed. The trickier
        // case is where there are maybe _some_ things to be read but the
        // read_idx might be mis-set owing to truncations.
        //
        // `read_line` is performed in a line-wise fashion. start_idx
        // and end_idx are pulled apart from one another to find the
        // start and end of the line, if there's a line to be found.
        let mut end_idx;
        let start_idx;
        // Here's where we do truncation detection. When our file has
        // shrunk, restart the search at zero index. If the file is the
        // same size -- implying that it's either not changed or was
        // truncated and then filled back in before a read could occur
        // -- we return None. Else, start searching at the present
        // read_idx.
        let max = self.contents.len();
        if self.previous_read_size > max {
            self.read_idx = 0;
            start_idx = 0;
            end_idx = 0;
        } else if self.read_idx == max {
            return None;
        } else {
            start_idx = self.read_idx;
            end_idx = self.read_idx;
        }
        // Seek end_idx forward until we hit the newline character.
        while self.contents[end_idx] != b'\n' {
            end_idx += 1;
            if end_idx == max {
                return None;
            }
        }
        // Produce the read string -- minus its newline character -- and
        // set the control variables appropriately.
        let ret = str::from_utf8(&self.contents[start_idx..end_idx]).unwrap();
        self.read_idx = end_idx + 1;
        self.reads_available -= 1;
        self.previous_read_size = max;
        // There's a trick here. What happens if we _only_ read a
        // newline character. Well, that'll happen when truncations
        // cause trimmed reads and the only remaining character in the
        // line is the newline. Womp womp
        if ret.is_empty() {
            None
        } else {
            Some(ret.to_string())
        }
    }
}

impl Arbitrary for FileWatcherAction {
    fn arbitrary(g: &mut Gen) -> FileWatcherAction {
        let i: usize = *g.choose(&(0..100).collect::<Vec<_>>()).unwrap();
        match i {
            // These weights are more or less arbitrary. 'Pause' maybe
            // doesn't have a use but we keep it in place to allow for
            // variations in file-system flushes.
            0..=50 => {
                const GEN_ASCII_STR_CHARSET: &[u8] =
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
                let ln_sz = *g.choose(&(1..32).collect::<Vec<_>>()).unwrap();
                FileWatcherAction::WriteLine(
                    std::iter::repeat_with(|| *g.choose(GEN_ASCII_STR_CHARSET).unwrap())
                        .take(ln_sz)
                        .map(|v| -> char { v.into() })
                        .collect(),
                )
            }
            51..=69 => FileWatcherAction::Read,
            70..=75 => {
                let pause = *g.choose(&(1..3).collect::<Vec<_>>()).unwrap();
                FileWatcherAction::Pause(pause)
            }
            76..=85 => FileWatcherAction::RotateFile,
            86..=90 => FileWatcherAction::TruncateFile,
            91..=95 => FileWatcherAction::DeleteFile,
            _ => FileWatcherAction::Exit,
        }
    }
}

#[tokio::test]
async fn gzip_multi_stream_reads_all_members() {
    let dir = tempfile::TempDir::new().expect("could not create tempdir");
    let path = dir.path().join("multi.gz");

    // Write two separate gzip members into one file — the bug dropped the second.
    let mut bytes = gzip_encode(b"first\n").await;
    bytes.extend(gzip_encode(b"second\n").await);
    fs::write(&path, &bytes).unwrap();

    let mut fw = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        100_000,
        Bytes::from("\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let mut lines = Vec::new();
    for _ in 0..10 {
        fw.track_read_attempt();
        let result = fw.read_line().await.expect("read_line error");
        if let Some(raw) = result.raw_line {
            lines.push(String::from_utf8(raw.bytes.to_vec()).unwrap());
        }
        if lines.len() == 2 {
            break;
        }
    }

    assert_eq!(lines, vec!["first", "second"]);
}

#[tokio::test]
async fn find_renamed_path_uses_notify_destination_for_cross_directory_rotation() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("app.log");
    let archive_dir = dir.path().join("archive");
    let destination = archive_dir.join("app.log.1");
    fs::create_dir(&archive_dir).unwrap();
    fs::write(&source, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        source,
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .expect("FileWatcher::new failed");
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "first"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    fs::rename(watcher.path.clone(), &destination).unwrap();
    assert_eq!(
        watcher.find_renamed_path(None).await,
        Some(destination.clone()),
        "polling recovery must search archive subdirectories below the old parent"
    );
    let event_paths = std::iter::once(destination.clone()).collect();

    assert_eq!(
        watcher.find_renamed_path(Some(&event_paths)).await,
        Some(destination.clone()),
        "the notify rename destination must be considered even when it is outside the old parent"
    );
    let event_identities = super::identify_event_paths(&event_paths).await;
    assert_eq!(
        watcher
            .find_renamed_path_with_identities(Some(&event_identities), None)
            .await,
        Some(destination),
        "precomputed notify identities must recover the same rename destination"
    );
}

#[tokio::test]
async fn find_renamed_path_handles_a_relative_file_without_a_parent_component() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir_in(&cwd).unwrap();
    let relative_dir = dir
        .path()
        .strip_prefix(&cwd)
        .expect("temporary directory must be below cwd");
    let source = relative_dir.join("app.log");
    let destination = dir.path().join("app.log.1");
    fs::write(&source, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        source,
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .expect("FileWatcher::new failed");
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "first"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    fs::rename(&watcher.path, &destination).unwrap();

    assert_eq!(
        watcher.find_renamed_path(None).await,
        Some(destination),
        "a bare relative include such as *.log must search the current directory"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn find_renamed_path_follows_file_symlink_in_parent_scan() {
    let link_dir = tempdir().unwrap();
    let target_dir = tempdir().unwrap();
    let target = target_dir.path().join("real.log");
    let source = link_dir.path().join("app.log");
    let destination = link_dir.path().join("app.log.1");
    fs::write(&target, b"first\n").unwrap();
    std::os::unix::fs::symlink(&target, &source).unwrap();

    let mut watcher = FileWatcher::new(
        source,
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .expect("FileWatcher::new failed");
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "first"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    fs::rename(&watcher.path, &destination).unwrap();

    assert_eq!(
        watcher.find_renamed_path(None).await,
        Some(destination),
        "polling recovery must include symlinks to regular files in the parent scan"
    );
}

fn watcher_for_timing() -> FileWatcher {
    let now = Instant::now();

    FileWatcher {
        generation: file_source_common::next_owner_generation(),
        path: PathBuf::new(),
        canonical_path: None,
        findable: true,
        path_outside_glob: false,
        relocated_from: VecDeque::new(),
        relocated_from_overflowed: false,
        rename_recovery_deferred: false,
        state: WatcherState::Active {
            reader: null_reader(),
            reached_eof: false,
            last_read_attempt: now,
            last_read_success: now,
            read_retry_delay: EOF_READ_BACKOFF_MIN,
            buf: BytesMut::new(),
            forced_read: false,
        },
        file_position: 0,
        identity: None,
        reader_restarted: false,
        retired: false,
        emitted_position: 0,
        content_epoch: 0,
        last_rewind_epoch: None,
        rewound_at_len: None,
        rewound_for_prefix: None,
        gzip_read_skipped: false,
        is_gzip: false,
        gzip_raw_metadata: None,
        is_dead: false,
        last_seen: now,
        unfindable_since: None,
        max_line_bytes: 1024,
        line_delimiter: Bytes::from_static(b"\n"),
    }
}

#[tokio::test]
async fn unfindable_grace_starts_on_first_unfindable_pass() {
    let mut watcher = watcher_for_timing();
    watcher.set_file_findable(false);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let elapsed_after_first_pass = watcher.unfindable_for();

    // Repeating the discovery pass must not restart the grace period. In particular, this is
    // different from `last_seen`, which is refreshed whenever the glob finds the watcher again.
    watcher.set_file_findable(false);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        watcher.unfindable_for() > elapsed_after_first_pass,
        "an unfindable watcher must retain the timestamp of its first missed discovery"
    );

    watcher.set_file_findable(true);
    assert_eq!(
        watcher.unfindable_for(),
        std::time::Duration::ZERO,
        "a newly matched watcher must start a fresh unfindable grace period"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn path_is_absent_reports_a_dangling_symlink_as_gone() {
    // Regression test for a bug found in review: this helper first used `symlink_metadata`, which
    // succeeds for a symlink whose target was deleted. An outside-glob idle watcher reached through
    // such a link would never have its exemption cleared, so polling kept skipping it and the stale
    // watcher survived until the effectively unbounded `rotate_wait`.
    use crate::file_watcher::path_is_absent;

    let dir = tempdir().unwrap();
    let target = dir.path().join("target.log");
    let link = dir.path().join("link.log");
    fs::write(&target, b"data\n").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(!path_is_absent(&link).await, "a live symlink is not absent");

    fs::remove_file(&target).unwrap();
    assert!(
        link.symlink_metadata().is_ok(),
        "the link itself must still exist for this test to mean anything"
    );
    assert!(
        path_is_absent(&link).await,
        "a symlink whose target is gone must count as absent"
    );
}

#[tokio::test]
async fn restart_after_rewrite_rebases_the_gzip_size_baseline() {
    // Regression test for a bug found in review: `shrank_below_reader` compares against the raw size
    // recorded when the decoder was opened, and `restart_after_rewrite` left that baseline at the
    // *pre-rewrite* size. Every later append that stayed below it then looked like another rewrite,
    // restarting from byte zero and re-emitting the records in between.

    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log.gz");
    let big = "a".repeat(8192) + "\n";
    fs::write(&path, gzip_encode(big.as_bytes()).await).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        16384,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_gzip());
    while watcher.read_line().await.unwrap().raw_line.is_some() {}

    // Rewrite smaller: a genuine rewrite, which the watcher must notice and restart for.
    fs::write(&path, gzip_encode(b"small\n").await).unwrap();
    assert!(watcher.shrank_below_reader().await.shrank);
    watcher
        .restart_after_rewrite()
        .await
        .expect("restart must succeed");

    // The baseline must now describe the *rewritten* file, so this smaller-than-original file is no
    // longer reported as freshly rewritten on every subsequent event.
    assert!(
        !watcher.shrank_below_reader().await.shrank,
        "the compressed-size baseline must be rebased, or every later event re-restarts the reader"
    );
}

/// Regression test for a review finding: the gzip size baseline was only set when the reader was
/// opened, so appended members consumed since then left it below what was actually read. A later
/// truncation to between the two sizes then compared against the stale baseline and went unnoticed,
/// leaving the decoder positioned past EOF and losing the rewritten records.
#[tokio::test]
async fn the_gzip_baseline_rises_with_consumed_appends() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log.gz");
    let first = gzip_encode(b"first\n").await;
    fs::write(&path, &first).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        16384,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_gzip());
    while watcher.read_line().await.unwrap().raw_line.is_some() {}

    // A second member is appended and consumed. The file is now larger than when it was opened.
    let mut grown = first.clone();
    grown.extend_from_slice(&gzip_encode(b"second\n").await);
    fs::write(&path, &grown).unwrap();
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    let check = watcher.shrank_below_reader().await;
    assert!(!check.shrank, "growth is not a shrink");
    watcher.refresh_gzip_raw_size_baseline().await;

    // Rewritten to a size between the original and the grown one. Against the opening baseline this
    // looks like growth; against what was actually read it is a truncation.
    let rewritten = gzip_encode(b"rewritten-to-a-middling-length\n").await;
    assert!(
        rewritten.len() > first.len() && rewritten.len() < grown.len(),
        "the rewrite must land between the two sizes for this test to mean anything"
    );
    fs::write(&path, &rewritten).unwrap();

    assert!(
        watcher.shrank_below_reader().await.shrank,
        "a truncation below what the reader consumed must be detected"
    );
}

#[tokio::test]
async fn restart_after_rewrite_reprobes_a_skipped_gzip_watcher() {
    // Regression test for a bug found in review: a gzip watcher that deliberately skipped its
    // backlog (`read_from: end`, a resumed checkpoint, `ignore_older`) returned early here without
    // re-probing the format. If the rewrite replaced it with a *plain* file, the watcher kept
    // `gzip_read_skipped` and its null reader, so it never consumed the new contents -- forever, when
    // `idle_timeout` is disabled.

    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log.gz");
    fs::write(&path, gzip_encode(b"backlog\n").await).unwrap();

    // `ReadFrom::End` is what makes a gzip watcher skip its backlog.
    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::End,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(
        watcher.gzip_read_skipped,
        "test setup requires a watcher that skipped its compressed backlog"
    );

    // Still gzip: the skip must be preserved, or the backlog gets replayed.
    fs::write(&path, gzip_encode(b"still gzip\n").await).unwrap();
    watcher.restart_after_rewrite().await.expect("restart");
    assert!(
        watcher.gzip_read_skipped,
        "a still-compressed rewrite must not clear the deliberate skip"
    );

    // Rewritten as a plain file: the skip no longer applies to anything.
    fs::write(&path, b"now plain\n").unwrap();
    watcher.restart_after_rewrite().await.expect("restart");
    assert!(
        !watcher.gzip_read_skipped,
        "a rewrite to a plain file must clear the skip, or the watcher never reads again"
    );
    assert!(!watcher.is_gzip(), "the format must be re-probed");
}

#[tokio::test]
async fn active_retired_reader_restarts_when_gzip_format_changes_without_shrinking() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("active.log");
    let archive = dir.path().join("active.log.1");
    fs::write(&path, b"old\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        4096,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "old"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    let identity = watcher_identity(&watcher).unwrap();
    let old_position = watcher.get_file_position();

    // First rewrite the same inode from plain to gzip. The gzip header/trailer make this larger
    // than the four-byte plain file, so size alone does not trigger a restart.
    fs::rename(&path, &archive).unwrap();
    let compressed = gzip_encode(b"gzip generation\n").await;
    assert!(compressed.len() as u64 > old_position);
    fs::write(&archive, &compressed).unwrap();
    watcher
        .reactivate_at_path_if_same_identity(archive.clone(), identity)
        .await
        .unwrap();
    assert!(watcher.is_gzip());
    assert_eq!(watcher.get_file_position(), 0);
    assert!(watcher.take_reader_restarted());
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "gzip generation"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    assert!(watcher.rewind_pending());

    // Before the new fingerprint completes, rewrite the same inode back to plain. Make the plain
    // bytes larger than the compressed generation too, so neither shrink heuristic can explain
    // the restart. The format change must also override the pending-rewind idempotence guard.
    let plain = b"plain generation with enough bytes to exceed the compressed stream\n".repeat(8);
    assert!(plain.len() as u64 > compressed.len() as u64);
    fs::write(&archive, &plain).unwrap();
    watcher
        .reactivate_at_path_if_same_identity(archive, identity)
        .await
        .unwrap();

    assert!(!watcher.is_gzip());
    assert_eq!(watcher.get_file_position(), 0);
    assert!(watcher.take_reader_restarted());
    let line = watcher.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(
        line.bytes,
        "plain generation with enough bytes to exceed the compressed stream"
    );
}

#[tokio::test]
async fn forced_rewrite_of_skipped_gzip_reader_resets_checkpoint_but_keeps_skip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("checkpointed.log.gz");
    let archive = dir.path().join("checkpointed.log.gz.1");
    let original = gzip_encode(&b"old backlog\n".repeat(4096)).await;
    let replacement = gzip_encode(b"new gzip generation\n").await;
    assert!(replacement.len() < original.len());
    fs::write(&path, original).unwrap();

    // A gzip checkpoint is deliberately not decoded; its saved position is only meaningful for
    // the old content and must not survive an in-place rewrite of that archive.
    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(128),
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .unwrap();
    assert!(watcher.gzip_read_skipped);
    assert_eq!(watcher.get_file_position(), 128);
    let identity = watcher_identity(&watcher).unwrap();

    fs::rename(&path, &archive).unwrap();
    fs::write(&archive, replacement).unwrap();
    watcher
        .reactivate_at_path_if_same_identity(archive, identity)
        .await
        .unwrap();

    assert!(
        watcher.gzip_read_skipped,
        "the gzip backlog must remain skipped"
    );
    assert_eq!(
        watcher.get_file_position(),
        0,
        "the old checkpoint position must not be attached to rewritten content"
    );
    assert!(
        watcher.take_reader_restarted(),
        "FileServer must be told to install a fresh checkpoint generation"
    );
    assert!(
        !watcher.shrank_below_reader().await.shrank,
        "the compressed-size baseline must be rebased, or this rewrite is rediscovered each pass"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
}

#[tokio::test]
async fn active_path_reconciliation_rolls_back_path_after_a_later_error() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("active.log");
    let archive = dir.path().join("active.log.1");
    fs::write(&path, b"line\n").unwrap();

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
    assert!(watcher.reached_eof());
    let canonical_path = watcher.canonical_path().map(PathBuf::from);
    fs::rename(&path, &archive).unwrap();

    // Simulate the format probe/restart failing after update_path has accepted the alias. Dropping
    // the transaction guard must restore the path and active read state along with the content
    // bookkeeping, just as an error or task cancellation does in production.
    let result = async {
        let mut reconciliation = super::ActivePathReconciliation::new(&mut watcher);
        reconciliation
            .update_path_if_same_identity(archive.clone())
            .await?;
        assert_eq!(reconciliation.path, archive);
        assert!(!reconciliation.reached_eof());
        Err::<(), std::io::Error>(std::io::Error::other("simulated format-probe failure"))
    }
    .await;
    assert!(result.is_err());

    assert_eq!(watcher.path, path);
    assert_eq!(watcher.canonical_path().map(PathBuf::from), canonical_path);
    assert!(watcher.reached_eof());
}

#[tokio::test]
async fn shrank_below_reader_uses_compressed_size_for_gzip() {
    // Regression test for a bug found in review: guarding the rewrite check with `!is_gzip()` fixed
    // the false positive on compressible files but disabled rewrite detection for gzip entirely, so
    // an in-place rewrite of a gzip file left the decoder at the old compressed EOF and the new
    // content was lost. The recorded raw (compressed) size is the right baseline.

    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log.gz");
    // Highly compressible, so the decoded position far exceeds the compressed size -- the shape
    // that made a naive comparison report a phantom truncation.
    let big = "a".repeat(8192) + "\n";
    fs::write(&path, gzip_encode(big.as_bytes()).await).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        16384,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_gzip());
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    assert!(
        watcher.get_file_position() > fs::metadata(&path).unwrap().len(),
        "test setup requires decoded position to exceed compressed size"
    );
    assert!(
        !watcher.shrank_below_reader().await.shrank,
        "an untouched compressible file must not look truncated"
    );

    // Rewrite in place with *less* compressed data: this is a genuine rewrite.
    fs::write(&path, gzip_encode(b"small\n").await).unwrap();
    assert!(
        watcher.shrank_below_reader().await.shrank,
        "a gzip file whose compressed size shrank has been rewritten and must be detected"
    );
}

#[tokio::test]
async fn reactivate_marks_a_replacement_as_a_restart() {
    // Regression test for a bug found in review: `reactivate` rewinds to zero when the file it
    // reopens turns out to be a replacement or to have been truncated, but never reported that, and
    // `poll_idle_watchers` did not sweep checkpoints. A restart before the first line of the new
    // content was acknowledged would then resume at the old offset and skip that content's prefix.
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, b"old one\nold two\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    assert!(watcher.get_file_position() > 0);
    watcher.deactivate().await;
    assert!(watcher.is_idle());
    // Anything the earlier repositioning set is consumed, so the assertion below is about
    // reactivation alone.
    let _ = watcher.take_reader_restarted();

    // Replace the file: a new inode at the same path.
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"replacement\n").unwrap();

    watcher.reactivate().await.expect("reactivate must succeed");
    assert_eq!(
        watcher.get_file_position(),
        0,
        "a replacement must be read from the start"
    );
    assert!(
        watcher.take_reader_restarted(),
        "reactivation onto a replacement must report a restart, or the stale checkpoint survives"
    );
}

#[tokio::test]
async fn restart_after_rewrite_is_idempotent_until_the_fingerprint_completes() {
    // The guard lives here rather than in each discovery branch: four review rounds in a row found a
    // branch that restarted without checking, replaying the lines read since the first rewind.
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    std::fs::write(&path, b"first\nsecond\n").unwrap();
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

    std::fs::write(&path, b"rewritten\n").unwrap();
    watcher.restart_after_rewrite().await.unwrap();
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    let position = watcher.get_file_position();
    assert!(position > 0, "the rewritten line must have been read");

    // A second restart for the same rewrite must do nothing.
    watcher.restart_after_rewrite().await.unwrap();
    assert_eq!(
        watcher.get_file_position(),
        position,
        "restarting twice for one rewrite replays what the reader already emitted"
    );

    // Once the fingerprint completes, the next rewrite is a new one and must restart.
    watcher.fingerprint_completed();
    std::fs::write(&path, b"again\n").unwrap();
    watcher.restart_after_rewrite().await.unwrap();
    assert_eq!(
        watcher.get_file_position(),
        0,
        "a rewrite after a completed fingerprint must reposition the reader"
    );
}

#[tokio::test]
async fn restart_after_rewrite_reruns_for_a_rewrite_that_shrank_below_the_last() {
    // A rewrite landing before the previous one grew enough to fingerprint. The inode never changed,
    // so nothing raises the epoch on its own and the idempotence guard above would swallow it.
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    std::fs::write(&path, b"first\nsecond\n").unwrap();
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

    std::fs::write(&path, b"rewritten once\n").unwrap();
    watcher.restart_after_rewrite().await.unwrap();
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    assert!(watcher.get_file_position() > 0, "the rewrite must be read");

    // Shorter than the content just rewound for, and with no fingerprint in between.
    std::fs::write(&path, b"two\n").unwrap();
    watcher.restart_after_rewrite().await.unwrap();
    assert_eq!(
        watcher.get_file_position(),
        0,
        "a rewrite that shrank below the last one must reposition the reader"
    );

    let line = watcher.read_line().await.unwrap().raw_line;
    assert_eq!(
        line.map(|line| line.bytes),
        Some(Bytes::from_static(b"two")),
        "the reader must be reading the newest rewrite"
    );
}

#[tokio::test]
async fn restart_after_rewrite_resets_an_idle_offset() {
    // Regression test for a bug found in review: for an idle watcher this only forced a recheck and
    // kept the old offset. `reactivate` re-derives a reset solely from an inode change or an observed
    // shrink, so a rewrite at least as large as that offset resumed *inside* the new content and lost
    // or concatenated its prefix.
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, b"old one\nold two\nold three\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    let offset = watcher.get_file_position();
    assert!(offset > 0, "test setup requires a non-zero offset");
    watcher.deactivate().await;
    assert!(watcher.is_idle(), "test setup requires an idle watcher");

    // Rewrite in place, *larger* than the old offset: the case the shrink heuristic missed.
    fs::write(&path, b"new\n".repeat(40)).unwrap();
    assert!(
        fs::metadata(&path).unwrap().len() > offset,
        "test setup requires the rewrite to exceed the old offset"
    );

    watcher
        .restart_after_rewrite()
        .await
        .expect("restart must succeed for an idle watcher");
    assert_eq!(
        watcher.get_file_position(),
        0,
        "an idle watcher must have its offset reset, or reactivation resumes inside the rewrite"
    );
}

#[tokio::test]
async fn tracked_file_is_gone_detects_a_replacement_at_the_same_path() {
    // Regression test for a bug found in review: an idle watcher that followed a rotated file
    // outside the glob kept its `path_outside_glob` exemption when a *different* regular file later
    // occupied that path, because `path_is_absent` sees a regular file and says "still there". The
    // watcher then could not be polled by identity and was retained until the very long
    // `rotate_wait` instead of being reaped.
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, b"original\n").unwrap();

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(
        !watcher.tracked_file_is_gone().await,
        "the tracked file is still at its path"
    );

    // Replace with a different inode at the same path.
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"replacement\n").unwrap();
    assert!(
        watcher.tracked_file_is_gone().await,
        "a different inode at the path means the tracked file is gone, even though a regular          file is readable there"
    );
}

#[tokio::test]
async fn path_is_absent_reports_a_non_regular_entry_as_gone() {
    // Regression test for a bug found in review: `metadata` succeeds for a directory, so replacing
    // a tracked archive path with one left the watcher's `path_outside_glob` exemption set. It could
    // then neither be polled by identity nor reaped by the normal missing-path grace, surviving
    // until the effectively unbounded `rotate_wait`.
    use crate::file_watcher::path_is_absent;

    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    fs::write(&path, b"data\n").unwrap();
    assert!(!path_is_absent(&path).await, "a regular file is not absent");

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(
        path_is_absent(&path).await,
        "a directory standing in for the tracked file must count as absent"
    );
}

#[tokio::test]
async fn mark_found_preserves_outside_glob_but_set_file_findable_clears_it() {
    let mut watcher = watcher_for_timing();
    watcher.set_file_findable(false);
    watcher.mark_path_outside_glob();

    watcher.mark_found();
    assert!(
        watcher.path_is_outside_glob(),
        "notify discovery must not assert glob membership"
    );
    assert!(watcher.file_findable());
    assert_eq!(watcher.unfindable_for(), std::time::Duration::ZERO);

    watcher.set_file_findable(true);
    assert!(
        !watcher.path_is_outside_glob(),
        "the glob pass must clear the outside-glob exemption"
    );
}

#[tokio::test]
async fn unfindable_grace_starts_after_discovery_pass() {
    let mut watcher = watcher_for_timing();
    watcher.prepare_for_discovery();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    assert_eq!(
        watcher.unfindable_for(),
        std::time::Duration::ZERO,
        "a slow discovery pass must not consume the unfindable grace period"
    );

    watcher.finish_discovery();
    assert!(
        watcher.unfindable_for() < std::time::Duration::from_millis(100),
        "the grace period must start when discovery finishes"
    );
}

#[tokio::test]
async fn identify_event_paths_ignores_non_regular_files() {
    let directory = tempfile::tempdir().unwrap();
    let paths = HashSet::from([directory.path().to_path_buf()]);

    let identities = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        identify_event_paths(&paths),
    )
    .await
    .expect("checking a non-file notify path must not block");

    assert!(identities.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn identify_event_paths_does_not_block_on_fifo() {
    let directory = tempfile::tempdir().unwrap();
    let fifo = directory.path().join("events.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo must be available on Unix test systems");
    assert!(status.success(), "mkfifo failed with status {status}");

    let paths = HashSet::from([fifo]);
    let identities = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        identify_event_paths(&paths),
    )
    .await
    .expect("checking a FIFO notify path must not block");

    assert!(identities.is_empty());
}

fn read_retry_delay(watcher: &FileWatcher) -> std::time::Duration {
    match &watcher.state {
        WatcherState::Active {
            read_retry_delay, ..
        } => *read_retry_delay,
        WatcherState::Idle { .. } => panic!("watcher is idle, expected active"),
    }
}

#[test]
fn backs_off_after_eof() {
    let mut watcher = watcher_for_timing();

    watcher.track_read_attempt();
    watcher.track_read_eof();

    assert_eq!(read_retry_delay(&watcher), EOF_READ_BACKOFF_MIN);
    assert!(!watcher.should_read());

    thread::sleep(EOF_READ_BACKOFF_MIN);

    assert!(watcher.should_read());

    watcher.track_read_attempt();
    watcher.track_read_eof();

    assert_eq!(
        read_retry_delay(&watcher),
        EOF_READ_BACKOFF_MIN.saturating_mul(2)
    );
}

#[test]
fn caps_and_resets_eof_backoff() {
    let mut watcher = watcher_for_timing();

    for _ in 0..16 {
        watcher.track_read_attempt();
        watcher.track_read_eof();
    }

    assert_eq!(read_retry_delay(&watcher), EOF_READ_BACKOFF_MAX);

    watcher.track_read_success();

    assert_eq!(read_retry_delay(&watcher), EOF_READ_BACKOFF_MIN);
    assert!(!watcher.reached_eof());
}

#[test]
fn mark_ready_to_read_overrides_eof_backoff() {
    // Regression test for a bug found in review: a notify filesystem event naming an already-
    // tracked, still-`Active` watcher's path should let it read promptly even if it's currently
    // mid-EOF-backoff, rather than leaving it to wait out its own independent backoff timer (up
    // to `EOF_READ_BACKOFF_MAX`) despite a concrete "something changed" signal having just
    // arrived.
    let mut watcher = watcher_for_timing();

    watcher.track_read_attempt();
    watcher.track_read_eof();
    assert!(
        !watcher.should_read(),
        "sanity check: freshly backed off, should not read yet"
    );

    watcher.mark_ready_to_read();
    assert!(
        watcher.should_read(),
        "mark_ready_to_read must override EOF backoff immediately"
    );
}

#[tokio::test]
async fn mark_ready_to_read_does_not_depend_on_a_backdated_timestamp() {
    // Regression test for a bug found in review: this used to clear the throttle by back-dating
    // `last_read_attempt` by 11 seconds. `tokio`'s `Instant - Duration` panics on underflow, so the
    // panic fix fell back to *now* when the monotonic clock was younger than that -- which happens
    // when Vector starts during boot. `should_read` then rejected the very read the event forced,
    // delaying it by another throttle window. The readiness is now an explicit flag, so it holds
    // regardless of what the clock reads.
    let mut watcher = watcher_for_timing();

    // A quiet file whose last attempt is *now*: the one combination the throttle rejects, and the
    // state a back-date-to-now fallback would leave behind.
    if let WatcherState::Active {
        last_read_success,
        last_read_attempt,
        ..
    } = &mut watcher.state
    {
        *last_read_success = Instant::now() - std::time::Duration::from_secs(20);
        *last_read_attempt = Instant::now();
    } else {
        unreachable!("watcher_for_timing() always returns an Active watcher");
    }
    assert!(!watcher.should_read(), "sanity check: throttled");

    watcher.mark_ready_to_read();
    assert!(
        watcher.should_read(),
        "the forced read must not depend on being able to back-date a timestamp"
    );

    // And the timestamp itself is left alone -- nothing is faked into the past.
    if let WatcherState::Active {
        last_read_attempt, ..
    } = &watcher.state
    {
        assert!(
            last_read_attempt.elapsed() < std::time::Duration::from_secs(1),
            "mark_ready_to_read must not rewrite history to get past the throttle"
        );
    }
}

#[test]
fn mark_ready_to_read_overrides_quiet_file_throttle() {
    // Regression test for a bug found in review: `should_read` throttles a *quiet* (long since
    // successfully read) file to at most one attempt per 10 seconds, to avoid needlessly
    // hammering `read_line` on files nobody is writing to. But that throttle is meant to pace
    // *unprompted* polling -- it must not also delay a read that a genuine notify event, naming
    // this exact path, just justified. Before this fix, notify mode's "prompt wakeup" promise
    // could be defeated for up to 10 seconds by this throttle alone.
    let mut watcher = watcher_for_timing();

    // Simulate "quiet for a while, but an attempt was just made:" long past last_read_success,
    // recent last_read_attempt -- the one combination `should_read` throttles.
    if let WatcherState::Active {
        last_read_success,
        last_read_attempt,
        ..
    } = &mut watcher.state
    {
        *last_read_success = Instant::now() - std::time::Duration::from_secs(20);
        *last_read_attempt = Instant::now();
    } else {
        unreachable!("watcher_for_timing() always returns an Active watcher");
    }
    assert!(
        !watcher.should_read(),
        "sanity check: quiet file, recent attempt, should be throttled"
    );

    watcher.mark_ready_to_read();
    assert!(
        watcher.should_read(),
        "mark_ready_to_read must override the quiet-file throttle immediately"
    );
}

// --- Idle-state tests -------------------------------------------------
//
// These exercise the fix for https://github.com/vectordotdev/vector/issues/3567:
// old, fully-read files should never get an open file handle, and
// actively-open files that go quiet should have their handle closed and be
// polled cheaply instead.

use chrono::Utc;
use file_source_common::ReadFrom;
use std::fs;
use tempfile::tempdir;

/// Write a file and return an `ignore_before` timestamp that is guaranteed to
/// postdate it -- i.e. this file counts as "too old" per `ignore_older`
/// relative to the returned cutoff. We can't reliably backdate a freshly
/// written file's mtime without a filesystem-timestamp-manipulation crate
/// (not a dependency here), so instead we push `ignore_before` into the
/// future relative to the write, which is equivalent for the purposes of the
/// `too_old` comparison in `FileWatcher::new` (`modified_time < ignore_before`).
fn write_file_and_ignore_before(path: &std::path::Path, contents: &[u8]) -> chrono::DateTime<Utc> {
    fs::write(path, contents).unwrap();
    Utc::now() + chrono::Duration::seconds(60)
}

#[tokio::test]
async fn new_old_fully_read_file_starts_idle_without_opening() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("old.log");
    let contents = b"line one\nline two\n";
    let ignore_before = Some(write_file_and_ignore_before(&path, contents));

    // Checkpoint position equal to the full file size: nothing new to read.
    let checkpoint = contents.len() as u64;

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(checkpoint),
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(
        watcher.is_idle(),
        "old, fully-read file should start in the Idle state"
    );
    assert!(!watcher.is_active());
    assert_eq!(watcher.get_file_position(), checkpoint);
}

#[tokio::test]
async fn startup_idle_since_preserves_file_age() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("old.log");
    let contents = b"line one\n";
    let ignore_before = Some(write_file_and_ignore_before(&path, contents));

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let watcher = FileWatcher::new(
        path,
        ReadFrom::Checkpoint(contents.len() as u64),
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(watcher.is_idle());
    assert!(
        watcher.idle_since().expect("startup watcher must be idle")
            >= std::time::Duration::from_millis(40),
        "startup idle timer must be based on mtime, not process discovery time"
    );
}

#[tokio::test]
async fn idle_on_startup_false_keeps_old_file_active() {
    // Regression test for a bug found in review: `idle_timeout: null` is documented as
    // restoring the prior always-open behavior entirely, but the startup fast path (this same
    // scenario as `new_old_fully_read_file_starts_idle_without_opening` above) used to ignore
    // that opt-out completely -- it's a separate mechanism from the runtime `deactivate()`
    // transition that `idle_timeout` alone gates, so an `ignore_older`-excluded file would still
    // start `Idle` at discovery time regardless of `idle_timeout` being disabled. Passing
    // `idle_on_startup: false` (what `FileServer` does when `self.idle_timeout.is_none()`) must
    // skip the fast path and open the file normally instead.
    let dir = tempdir().unwrap();
    let path = dir.path().join("old_but_idle_disabled.log");
    let contents = b"line one\nline two\n";
    let ignore_before = Some(write_file_and_ignore_before(&path, contents));
    let checkpoint = contents.len() as u64;

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(checkpoint),
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        false,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(
        watcher.is_active(),
        "idle_on_startup: false must keep even an ignore_older-excluded file Active, not \
         silently start it Idle regardless of the opt-out"
    );
    assert!(!watcher.is_idle());
}

#[cfg(unix)]
#[tokio::test]
async fn reactivate_does_not_block_on_a_file_replaced_with_fifo() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("events.log");
    fs::write(&path, b"existing\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    watcher.read_line().await.unwrap();
    watcher.read_line().await.unwrap();
    watcher.deactivate().await;

    fs::remove_file(&path).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .expect("mkfifo must be available on Unix test systems");
    assert!(status.success(), "mkfifo failed with status {status}");

    assert!(watcher.check_for_new_data().await.unwrap());
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), watcher.reactivate())
        .await
        .expect("reactivating a FIFO must not wait for a writer");
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        watcher.is_idle(),
        "a non-regular replacement must not activate"
    );
}

#[tokio::test]
async fn new_old_uncompressed_file_starts_idle_regardless_of_checkpoint() {
    // For a *non-gzip* file, once it's deemed `too_old` (per `ignore_before`),
    // the pre-existing open path always seeks straight to EOF regardless of
    // any stored checkpoint -- old files are simply not read from, whether
    // there's unread data behind a stale checkpoint or not. Because that
    // outcome doesn't depend on the checkpoint at all, the fast (stat-only,
    // no-open) idle path doesn't need to match against it either: it only
    // needs to confirm the file isn't gzip (see the gzip-specific test
    // below). So even with a checkpoint well behind the actual file size, an
    // old non-gzip file should still start Idle without ever being opened,
    // parked at the file's current size (== where an open would have left
    // it).
    let dir = tempdir().unwrap();
    let path = dir.path().join("old_with_new_data.log");
    let contents = b"line one\nline two\n";
    let ignore_before = Some(write_file_and_ignore_before(&path, contents));

    // Checkpoint position well behind the actual file size.
    let checkpoint = 5u64;

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(checkpoint),
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(
        watcher.is_idle(),
        "an old, non-gzip file should start idle even with a stale checkpoint, \
         since a full open would end up at EOF regardless"
    );
    assert_eq!(watcher.get_file_position(), contents.len() as u64);
}

#[tokio::test]
async fn new_old_uncompressed_file_without_checkpoint_starts_idle() {
    // The "cold start" case: no stored checkpoint at all (e.g. first run, or
    // `ignore_checkpoints`), just `ReadFrom::Beginning`. An old, non-gzip
    // file should still start Idle without being opened -- this is what
    // keeps a large `include` glob of old files cheap even when Vector has
    // never seen them before, not just on restart with existing checkpoints.
    let dir = tempdir().unwrap();
    let path = dir.path().join("old_cold_start.log");
    let contents = b"line one\nline two\n";
    let ignore_before = Some(write_file_and_ignore_before(&path, contents));

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(
        watcher.is_idle(),
        "an old, non-gzip file with no checkpoint should still start idle"
    );
    assert!(!watcher.holds_file_handle());
    assert_eq!(watcher.get_file_position(), contents.len() as u64);

    // Regression coverage for a bug found in review: this watcher has never opened the file (it
    // took the startup fast path, so `identity` is still `None`), which must not be confused with
    // "the file was replaced" the first time it reactivates. Append new data and confirm
    // reactivation resumes from where the old content ended, rather than resetting to 0 and
    // re-sending the content `ignore_older` deliberately skipped in the first place.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(f, "line three").unwrap();
    f.flush().unwrap();
    drop(f);

    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "growth should be detected via cheap stat");
    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher.get_file_position(),
        contents.len() as u64,
        "the first reactivation of a never-opened idle watcher must resume from the \
         position recorded at discovery, not reset to 0 and re-read the old, \
         ignore_older-excluded content"
    );

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("line three".to_string()),
        "must read only the newly appended line, not re-send the old content"
    );
}

#[tokio::test]
async fn new_old_gzip_file_without_checkpoint_starts_active() {
    // Gzip is the one case the fast path must not take: an old gzip file's
    // "too old" handling starts back at position 0 (not EOF, unlike the
    // uncompressed case), which requires actually decoding the gzip header,
    // so it must go through the full open path.

    let dir = tempdir().unwrap();
    let path = dir.path().join("old.log.gz");

    let mut encoder = GzipEncoder::new(std::io::Cursor::new(b"line one\n".to_vec()));
    let mut compressed = Vec::new();
    encoder.read_to_end(&mut compressed).await.unwrap();
    let ignore_before = Some(write_file_and_ignore_before(&path, &compressed));

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(
        watcher.is_active(),
        "gzip files must always go through the full open path, even when old"
    );
    assert!(
        !watcher.holds_file_handle(),
        "skipped gzip backlog uses a null reader"
    );
}

#[tokio::test]
async fn new_file_without_ignore_before_starts_active() {
    // Sanity check: without `ignore_before` configured at all, nothing
    // should ever start idle, regardless of checkpoint/size.
    let dir = tempdir().unwrap();
    let path = dir.path().join("recent.log");
    let contents = b"only line\n";
    fs::write(&path, contents).unwrap();

    let watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(contents.len() as u64),
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(watcher.is_active());
}

#[tokio::test]
async fn deactivate_closes_handle_and_retains_checkpoint() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("goes_idle.log");
    fs::write(&path, b"hello\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());

    // Read the one line so the watcher has a real position to preserve.
    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_some());
    let position_before = watcher.get_file_position();
    assert!(position_before > 0);

    watcher.deactivate().await;

    assert!(
        watcher.is_idle(),
        "deactivate() should transition Active -> Idle"
    );
    assert_eq!(
        watcher.get_file_position(),
        position_before,
        "checkpoint position must survive deactivation"
    );
}

#[tokio::test]
async fn deactivate_does_not_hide_data_written_during_transition() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deactivate_race.log");
    fs::write(&path, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(watcher.read_line().await.unwrap().raw_line.is_some());
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());

    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "late").unwrap();
    file.flush().unwrap();

    watcher.deactivate().await;
    assert!(
        watcher.is_active(),
        "the watcher must keep its handle when data is already present during deactivation"
    );
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "late"
    );
}

#[tokio::test]
async fn deactivate_keeps_active_reader_position_for_racing_partial_line() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deactivate_partial_race.log");
    let partial = b"partial";
    fs::write(&path, partial).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file).unwrap();
    file.flush().unwrap();

    watcher.deactivate().await;
    assert!(watcher.is_active());
    assert_eq!(watcher.get_file_position(), partial.len() as u64);
    assert_eq!(
        &watcher.read_line().await.unwrap().raw_line.unwrap().bytes[..],
        partial
    );
}

#[tokio::test]
async fn deactivate_preserves_reached_eof() {
    // Regression test for a bug found in review: `reached_eof()` used to look only at
    // `WatcherState::Active`'s own flag, always reporting `false` for an `Idle` watcher.
    // `deactivate` only ever runs after EOF was reached (checked by `FileServer` before calling
    // it), so every `Idle` watcher had, by construction, reached EOF -- but that fact was lost
    // the moment the state switched, making `FileServer`'s `emit_file_unwatched` telemetry
    // misreport such watchers as abandoned mid-file when they're later reaped.
    let dir = tempdir().unwrap();
    let path = dir.path().join("reaches_eof.log");
    fs::write(&path, b"hello\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    // Read the one line, then read again to actually hit EOF.
    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_some());
    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_none());
    assert!(watcher.reached_eof(), "sanity check: watcher hit EOF");

    watcher.deactivate().await;
    assert!(watcher.is_idle());
    assert!(
        watcher.reached_eof(),
        "reached_eof() must stay true across the Active -> Idle transition"
    );
}

#[tokio::test]
async fn outside_glob_watcher_stays_alive_after_reactivation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("app.log");
    let archive = dir.path().join("app.log.1");
    fs::write(&path, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.read_line().await.unwrap().raw_line.is_some());
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    fs::rename(&path, &archive).unwrap();
    watcher.set_file_findable(false);
    watcher.update_path(archive.clone()).await.unwrap();
    watcher.mark_path_outside_glob();
    assert!(watcher.path_has_tracked_identity().await);
    let mut file = fs::OpenOptions::new().append(true).open(&archive).unwrap();
    writeln!(file, "late").unwrap();
    file.flush().unwrap();

    assert!(watcher.check_for_new_data().await.unwrap());
    watcher.reactivate().await.unwrap();
    assert_eq!(
        watcher.read_line().await.unwrap().raw_line.unwrap().bytes,
        "late"
    );
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    assert!(!watcher.dead(), "outside-glob watcher must remain tracked");
}

#[tokio::test]
async fn update_path_resets_position_for_a_different_identity() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("old.log");
    let new_path = dir.path().join("new.log");
    fs::write(&old_path, b"old content\n").unwrap();
    fs::write(&new_path, b"new content\n").unwrap();

    let mut watcher = FileWatcher::new(
        old_path,
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.read_line().await.unwrap().raw_line.is_some());
    assert!(watcher.get_file_position() > 0);

    watcher.update_path(new_path).await.unwrap();

    assert_eq!(
        watcher.get_file_position(),
        0,
        "a different file identity must not inherit the old byte offset"
    );
    assert_eq!(
        watcher
            .read_line()
            .await
            .unwrap()
            .raw_line
            .map(|line| String::from_utf8(line.bytes.to_vec()).unwrap()),
        Some("new content".to_owned())
    );
}

#[tokio::test]
async fn deactivate_rewinds_past_unterminated_partial_line() {
    // `read_until_with_max_size` advances `file_position` for every byte it
    // reads into its buffer, delimiter or not: a partial line with no
    // trailing delimiter yet is bytes-read-but-not-yet-emitted, tracked in
    // the watcher's internal `buf`, waiting for a future call to complete it.
    // If `deactivate` naively idle-izes on top of that -- discarding `buf`
    // (it's part of the `Active` state being replaced) without rewinding
    // `file_position` back behind those bytes -- the partial line is gone:
    // `reactivate` would resume reading from *after* it, and since those
    // bytes were already counted as read, they'd never be retried. The fix
    // is for `deactivate` to rewind `file_position` by exactly `buf.len()`,
    // so the unterminated bytes get read again from disk (along with
    // whatever completes them) once the watcher reactivates.
    let dir = tempdir().unwrap();
    let path = dir.path().join("partial_line.log");
    // No trailing newline: `partial` is the entire, unterminated content of
    // the file at this point.
    let partial = b"unterminated-line-no-newline-yet";
    fs::write(&path, partial).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());

    // Attempt a read: hits EOF with no delimiter, so nothing is emitted, but
    // (per `read_until_with_max_size`'s contract) the bytes are still
    // consumed from the reader and counted into `file_position`, buffered
    // internally awaiting the delimiter.
    let result = watcher.read_line().await.expect("read_line error");
    assert!(
        result.raw_line.is_none(),
        "no delimiter yet, so nothing should be emitted"
    );
    assert_eq!(
        watcher.get_file_position(),
        partial.len() as u64,
        "position should advance past the buffered-but-unterminated bytes"
    );

    watcher.deactivate().await;
    assert!(watcher.is_idle());
    assert_eq!(
        watcher.get_file_position(),
        0,
        "deactivate must rewind position back behind the unterminated partial line"
    );

    // Complete the line and confirm reactivation reads the *whole* line back
    // from disk, not just the newly-appended suffix.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file).unwrap(); // just the trailing newline
    drop(file);

    let changed = watcher
        .check_for_new_data()
        .await
        .expect("check_for_new_data error");
    assert!(changed, "appending the delimiter should be detected");
    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());

    let result = watcher.read_line().await.expect("read_line error");
    let line = result.raw_line.expect("expected a complete line now");
    assert_eq!(
        &line.bytes[..],
        &partial[..],
        "the full original line must be read back, not just the appended newline"
    );
}

#[tokio::test]
async fn take_final_partial_line_salvages_unterminated_bytes_when_idle_is_reaped() {
    // Regression test for a bug found in review: unlike an `Active` watcher (whose `read_line`
    // flushes a buffered-but-unterminated line the moment its file is found unfindable), an
    // `Idle` watcher is never read at all while unfindable (`FileServer::poll_idle_watchers`
    // skips it outright), so it has no path of its own to flush a trailing record with no final
    // delimiter. Before this fix, such a record was silently dropped whenever the watcher was
    // reaped (e.g. its file was rotated out of the include glob) while still `Idle`.
    // `take_final_partial_line` gives `FileServer`'s reap path a way to recover it as a
    // last-resort measure right before the watcher is discarded for good.
    let dir = tempdir().unwrap();
    let path = dir.path().join("partial_line_reaped_while_idle.log");
    let partial = b"unterminated-line-lost-if-not-salvaged";
    fs::write(&path, partial).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());

    // Consume the unterminated bytes into the buffer, exactly as in
    // `deactivate_rewinds_past_unterminated_partial_line` above.
    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_none());

    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Simulate the file being rotated out of the include glob and the watcher being reaped,
    // without ever getting a chance to reactivate: take the salvaged line instead.
    let line = watcher
        .take_final_partial_line()
        .expect("the buffered-but-unterminated line must be salvageable after deactivate()");
    assert_eq!(
        &line.bytes[..],
        &partial[..],
        "the salvaged line must contain exactly the bytes that were buffered, unterminated"
    );
    assert_eq!(
        line.offset, 0,
        "the salvaged line's offset must be where it started in the file, not the rewound \
         (post-deactivate) file_position"
    );

    assert!(
        watcher.take_final_partial_line().is_none(),
        "take_final_partial_line must not return the same line twice"
    );
}

/// A record over `max_line_bytes` is reported as discarded before its delimiter arrives, so the
/// prefix still buffered at EOF must not be emitted when the watcher is released.
#[tokio::test]
async fn discarded_oversized_tail_is_not_emitted_as_a_final_line() {
    #[derive(Clone, Copy, Debug)]
    enum Release {
        Active,
        Idle,
        Deleted,
    }

    for (tail, emitted) in [("123456789", false), ("12345678", true)] {
        for release in [Release::Active, Release::Idle, Release::Deleted] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.log");
            std::fs::write(&path, format!("first\n{tail}")).unwrap();
            let mut watcher = FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                8,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            assert!(watcher.read_line().await.unwrap().raw_line.is_some());
            let at_eof = watcher.read_line().await.unwrap();
            assert!(at_eof.raw_line.is_none());
            assert_eq!(
                at_eof.discarded_for_size_and_truncated.is_empty(),
                emitted,
                "only the oversized tail is reported as discarded"
            );

            let last = match release {
                Release::Active => watcher.take_final_partial_line(),
                Release::Idle => {
                    watcher.deactivate().await;
                    assert!(watcher.is_idle());
                    watcher.take_final_partial_line()
                }
                Release::Deleted => {
                    watcher.set_file_findable(false);
                    let last = watcher.read_line().await.unwrap().raw_line;
                    assert!(watcher.dead());
                    last
                }
            };
            assert_eq!(
                last.map(|line| line.bytes),
                emitted.then(|| Bytes::from(tail)),
                "release={release:?}"
            );
        }
    }
}

#[tokio::test]
async fn take_final_partial_line_salvages_from_active_watcher_too() {
    // Regression test for a bug found in review: `remove_after`-driven removal of an `Active`
    // watcher that wasn't read this cycle (e.g. `should_read()` was false) can also discard a
    // buffered-but-unterminated line without `read_line`'s own not-`file_findable` flush ever
    // running. `take_final_partial_line` must salvage it for `Active` watchers too, not just
    // `Idle` ones.
    let dir = tempdir().unwrap();
    let path = dir.path().join("partial_line_active.log");
    let partial = b"unterminated-active-line";
    fs::write(&path, partial).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());

    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_none());

    let line = watcher
        .take_final_partial_line()
        .expect("an Active watcher's buffered-but-unterminated bytes must be salvageable too");
    assert_eq!(&line.bytes[..], &partial[..]);
    assert_eq!(line.offset, 0);

    assert!(watcher.take_final_partial_line().is_none());
}

#[tokio::test]
async fn idle_watcher_detects_new_data_and_resumes_from_correct_offset() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("resumes.log");
    fs::write(&path, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    // Drain what's there, then go idle.
    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("first".to_string())
    );
    let position_before = watcher.get_file_position();
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // No new data yet: check_for_new_data should report no change and the
    // watcher should remain idle.
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(!changed);
    assert!(watcher.is_idle());

    // Now append new data while idle (no handle held).
    let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "second").unwrap();
    f.flush().unwrap();
    drop(f);

    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "growth should be detected via cheap stat");

    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher.get_file_position(),
        position_before,
        "reactivation must seek back to the retained checkpoint"
    );

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("second".to_string()),
        "resumed read must pick up exactly the new content, not re-read old data"
    );
}

#[tokio::test]
async fn invalidate_idle_bookkeeping_forces_next_check_to_report_changed() {
    // Regression test for a bug found in review: check_for_new_data unconditionally records
    // whatever size/mtime it just observed, before the caller has decided what to do about a
    // reported change. If the caller's subsequent reactivate() attempt then fails (e.g. a
    // transient permission or I/O error) and the file doesn't change *again* in the meantime, a
    // naive next poll would compare against the size/mtime already recorded from that failed
    // attempt, see no difference, and never retry -- silently stranding the watcher Idle with
    // unread data sitting on disk. invalidate_idle_bookkeeping exists to force the next poll to
    // report a change (and thus retry) regardless of what it actually observes.
    //
    // Rather than trying to simulate a reactivate() failure via filesystem tricks (unreliable:
    // filesystem timestamp granularity means a file swapped out and back can easily end up with a
    // different mtime even with identical content, which would make check_for_new_data correctly
    // report "changed" on its own, independent of whether invalidate_idle_bookkeeping does
    // anything -- exactly the kind of test that would still pass with a no-op implementation),
    // this tests the property directly: two consecutive check_for_new_data calls with genuinely
    // nothing happening to the file in between. Without invalidate_idle_bookkeeping, the second
    // call is guaranteed to report `false` (nothing changed, correctly). With it called in
    // between, the second call must report `true` even though nothing on disk actually changed.
    let dir = tempdir().unwrap();
    let path = dir.path().join("flaky.log");
    fs::write(&path, b"first\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    let _ = watcher.read_line().await.expect("read_line error");
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Grow the file so check_for_new_data reports a change; this also records the file's current
    // size/mtime as the watcher's new "last known" baseline -- the state that a failed
    // reactivate() would otherwise leave stale and un-retried.
    fs::write(&path, b"first\nsecond\n").unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "growth should be detected via cheap stat");

    // Sanity check the premise: with nothing touching the file in between, a second consecutive
    // check must report no change (this is what a stranded-forever watcher would keep seeing).
    let changed_again = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(
        !changed_again,
        "sanity check: with nothing touching the file, a second check must see no change"
    );

    // Now invalidate, still with nothing touching the file, and confirm the next check reports a
    // change anyway -- this is the exact retry-after-a-failed-reactivate behavior being tested.
    watcher.invalidate_idle_bookkeeping();
    let changed_after_invalidate = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(
        changed_after_invalidate,
        "invalidate_idle_bookkeeping must force the next check to report a change and retry, \
         even though nothing on disk actually changed"
    );

    // Regression coverage for a bug found in review: invalidate_idle_bookkeeping's forced retry
    // must not be mistaken by check_for_new_data for "the file shrank." An earlier version of
    // this achieved the forced retry by clobbering last_known_size with a u64::MAX sentinel,
    // which any real size always compared as smaller than, wrongly latching
    // truncated_while_idle on every retry and causing reactivate to discard the correct,
    // still-at-the-end-of-"first" position and re-read the file from byte 0, re-emitting "first"
    // as a duplicate (it was already read and emitted before this watcher went idle) instead of
    // correctly resuming to pick up only "second", the genuinely new line.
    let position_before_reactivate = watcher.get_file_position();
    watcher
        .reactivate()
        .await
        .expect("reactivate should succeed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher.get_file_position(),
        position_before_reactivate,
        "a retry after invalidate_idle_bookkeeping, with no real truncation involved, must \
         resume from where it left off, not discard the position and re-read from the start"
    );

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("second".to_string()),
        "must read exactly the new line, not re-emit \"first\" (already read before this \
         watcher went idle) as a duplicate"
    );
}

#[tokio::test]
async fn idle_watcher_detects_truncation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("truncated.log");
    fs::write(&path, b"0123456789\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let _ = watcher.read_line().await.expect("read_line error");
    let position_before = watcher.get_file_position();
    assert!(position_before > 0);
    watcher.deactivate().await;

    // Truncate the file down to nothing while idle.
    fs::write(&path, b"").unwrap();

    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(
        changed,
        "truncation (shrink) must be detected, not just growth"
    );
}

#[tokio::test]
async fn truncation_invalidates_pending_partial_line() {
    // Regression test for a bug found in review: a partial line buffered by `deactivate` refers
    // to an offset in the pre-truncation file. If the file is then truncated while idle,
    // `check_for_new_data` must drop that stale buffer -- otherwise, if the watcher is later
    // reaped without ever reactivating, `take_final_partial_line` would hand back bytes/offset
    // that no longer correspond to anything on disk.
    let dir = tempdir().unwrap();
    let path = dir.path().join("truncated_with_partial_line.log");
    // No trailing newline, so the bytes end up buffered as an unterminated partial line.
    let partial = b"unterminated-before-truncate";
    fs::write(&path, partial).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_none());

    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Truncate the file while idle.
    fs::write(&path, b"").unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed);

    assert!(
        watcher.take_final_partial_line().is_none(),
        "check_for_new_data must invalidate the stale pre-truncation partial line"
    );
}

#[tokio::test]
async fn idle_watcher_reads_correctly_after_same_inode_truncation() {
    // Regression test for a bug found in review: check_for_new_data only reports a bare
    // "changed," not which direction the size moved, so reactivate() must independently notice a
    // shrink and reset file_position -- identity alone isn't enough to catch this, since a
    // truncate-in-place (e.g. `logrotate`'s `copytruncate`, or an application truncating and
    // rewriting its own log file) keeps the same inode throughout. Without checking the size
    // directly, reactivate() would seek to the old (now past-EOF) position; a seek past EOF
    // doesn't error, it just means every read sees nothing until the file grows past the old
    // position again, silently losing everything written to the truncated file in the meantime.
    let dir = tempdir().unwrap();
    let path = dir.path().join("truncated_rewrite.log");
    fs::write(&path, b"0123456789\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let _ = watcher.read_line().await.expect("read_line error");
    let position_before = watcher.get_file_position();
    assert!(position_before > 0);
    let identity_before = watcher_identity(&watcher);
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Truncate the file in place (same inode on both Unix and Windows: this opens the existing
    // file with O_TRUNC/equivalent rather than creating a new one) and write new, shorter
    // content -- shorter than `position_before`, so a stale seek would land past this file's end.
    fs::write(&path, b"short\n").unwrap();

    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "truncation must be detected");

    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher_identity(&watcher),
        identity_before,
        "sanity check: this must be a same-inode truncation, not a same-path replacement \
         (which is covered by a separate test) -- otherwise this test wouldn't be exercising \
         the code path it's meant to"
    );
    assert_eq!(
        watcher.get_file_position(),
        0,
        "reactivating after a same-inode truncation must reset the read position, not seek \
         to the old (now past-EOF) offset"
    );

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("short".to_string()),
        "must read the truncated file's new content from the start, not silently lose it"
    );
}

#[tokio::test]
async fn idle_watcher_reads_correctly_after_truncate_then_refill_past_old_position() {
    // Regression test for a bug found in review: reactivate()'s previous fix only compared the
    // file's size *at the moment of reactivation* against file_position. That misses a truncate
    // that gets refilled *past* the old file_position again before reactivation, e.g.: read up
    // to offset 1000, the file gets truncated to 0 (observed by one check_for_new_data poll),
    // then rewritten with 1500 bytes of unrelated new content before the watcher reactivates. At
    // reactivation time the file's current size (1500) is >= file_position (1000), which looks
    // exactly like ordinary growth: nothing about a single point-in-time comparison reveals that
    // a truncation happened at some point along the way. Without remembering that a poll *did*
    // see a shrink at some point, reactivate would seek to byte 1000 of the *new* content and
    // treat it as a continuation of the old file, silently fabricating a bogus resumption point.
    //
    // Note this specifically requires the shrink and the eventual regrowth to be observed by
    // *separate* check_for_new_data polls: if both file writes happen between two polls with
    // nothing in between ever observing the intermediate empty state, no polling-based approach
    // (this one included, and this isn't specific to Vector) can tell that apart from ordinary
    // growth -- there's no state on disk left behind to detect it from after the fact. That's a
    // fundamental limitation of polling for changes rather than something reactivate could
    // special-case around, and applies identically to `file_discovery_mode: polling`'s pre-existing
    // handling of *active* (never-idle) files, not something this idle-handle-closing feature
    // introduces. This test instead models the realistic case the fix actually addresses: a
    // truncation slow enough to be independently observed by its own poll, followed by unrelated
    // regrowth observed later, which is exactly what FileServer's own poll_idle_watchers does on
    // every discovery cycle in production.
    let dir = tempdir().unwrap();
    let path = dir.path().join("truncate_then_refill.log");
    // A single 999-byte line plus its newline: file_position after reading it lands at exactly
    // 1000, a clean, known value to assert against once reactivated.
    fs::write(&path, format!("{}\n", "a".repeat(999))).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        4096,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_some());
    let position_before = watcher.get_file_position();
    assert_eq!(
        position_before, 1000,
        "sanity check on the test's own setup"
    );
    let identity_before = watcher_identity(&watcher);
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // First poll: observe the truncation to nothing. This is what latches
    // `truncated_while_idle`.
    fs::write(&path, "").unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "the truncation to empty must be detected");

    // Refill with new content longer than `position_before`, observed by a second poll before
    // reactivation -- by this point the file looks, size-wise, like it simply grew past its old
    // position, exactly as ordinary (non-truncating) growth would.
    fs::write(&path, format!("{}\n", "z".repeat(1499))).unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "the regrowth must also be detected");

    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher_identity(&watcher),
        identity_before,
        "sanity check: same inode throughout, exercising the same-identity truncation path"
    );
    assert_eq!(
        watcher.get_file_position(),
        0,
        "must reset to 0 even though the file's *final* size is larger than the old \
         file_position -- a truncate happened in between, which a single point-in-time \
         size comparison at reactivation time can't see on its own"
    );

    let result = watcher.read_line().await.expect("read_line error");
    let line = result.raw_line.expect("expected a line");
    assert_eq!(
        line.bytes.len(),
        1499,
        "must read the new content from its actual start (byte 0), not from the stale \
         offset 1000 into what is now unrelated data"
    );
    assert!(
        line.bytes.iter().all(|&b| b == b'z'),
        "must not splice together old and new content: every byte of the line read back \
         must be from the new content, none from the old"
    );
}

#[tokio::test]
async fn idle_watcher_detects_truncation_observed_on_the_forced_retry_poll() {
    // Regression test for a bug found in review, one step further than the truncate-then-refill
    // test above. An earlier fix for invalidate_idle_bookkeeping's forced retry worked by
    // clobbering last_known_size with a u64::MAX sentinel so the next check_for_new_data would
    // always report `changed`. That broke the shrink-detection this same function is responsible
    // for: on the very next poll, `new_size < *last_known_size` compared the real (possibly
    // already-refilled) size against u64::MAX, which is *always* true regardless of whether the
    // file actually shrank -- so a guard (`had_valid_baseline`) was added to skip the
    // shrink-check whenever the baseline was the sentinel. But that guard traded one bug for
    // another: it went from "always false-positive" to "always skip," which means a *real*
    // truncation observed on exactly that first post-invalidate poll would go completely
    // undetected, not just misreported. Concretely:
    //   1. watcher reads up to file_position 1000, then goes idle.
    //   2. reactivate() fails for some transient reason (e.g. a permissions error), and the
    //      caller calls invalidate_idle_bookkeeping() to force a retry on the next poll.
    //   3. before that next poll runs, the file is truncated down to 200 bytes -- smaller than
    //      the old file_position, and still observably smaller than it by the time the forced
    //      retry poll actually samples the file.
    //   4. the next check_for_new_data poll is the forced retry from step 2. With the buggy
    //      guard, it would skip the shrink check entirely (because a retry was pending) and so
    //      never latch `truncated_while_idle`, even though the shrink was plainly visible on this
    //      exact poll.
    //   5. the file is then refilled past the old file_position (to 1500 bytes) and observed by a
    //      second, ordinary poll -- at which point, without the latch from step 4, nothing
    //      remains to distinguish this from ordinary growth.
    //   6. reactivate() must still resume from byte 0, not treat the final size (1500) as
    //      ordinary growth past the old file_position (1000) and resume reading stale data.
    //
    // The current fix (a dedicated `force_recheck` flag, separate from `last_known_size`) keeps
    // last_known_size holding the *real* last observed size (1000, from before going idle)
    // through invalidate_idle_bookkeeping, so the forced-retry poll's shrink check compares the
    // real new size (200) against the real old baseline (1000) like any other poll, correctly
    // latching `truncated_while_idle` -- the forced-retry behavior comes entirely from the
    // separate flag instead of from corrupting the baseline.
    let dir = tempdir().unwrap();
    let path = dir.path().join("truncate_observed_on_forced_retry.log");
    fs::write(&path, format!("{}\n", "a".repeat(999))).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        4096,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_some());
    assert_eq!(
        watcher.get_file_position(),
        1000,
        "sanity check on the test's own setup"
    );
    let identity_before = watcher_identity(&watcher);
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Simulate a failed reactivate() attempt forcing a retry, without needing to actually break
    // the filesystem to trigger one.
    watcher.invalidate_idle_bookkeeping();

    // Truncate to a size still smaller than the old file_position (1000), and have this exact
    // poll -- the forced retry from invalidate_idle_bookkeeping -- be the one that observes it.
    fs::write(&path, "b".repeat(200)).unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(
        changed,
        "must report changed, both because of the forced retry and because the size differs \
         from the last known baseline"
    );

    // Refill past the old file_position, observed by a second, ordinary poll -- by itself this
    // looks exactly like ordinary growth, the same as in the test above.
    fs::write(&path, format!("{}\n", "z".repeat(1499))).unwrap();
    let changed = watcher
        .check_for_new_data()
        .await
        .expect("stat should succeed");
    assert!(changed, "the regrowth must also be detected");

    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher_identity(&watcher),
        identity_before,
        "sanity check: same inode throughout, exercising the same-identity truncation path"
    );
    assert_eq!(
        watcher.get_file_position(),
        0,
        "must reset to 0: the file was truncated while idle and that truncation was observed on \
         the very poll that also served as the forced retry from invalidate_idle_bookkeeping, \
         even though the file's final size (1500) is larger than the old file_position (1000)"
    );

    let result = watcher.read_line().await.expect("read_line error");
    let line = result.raw_line.expect("expected a line");
    assert_eq!(
        line.bytes.len(),
        1499,
        "must read the new content from its actual start (byte 0), not from the stale \
         offset 1000 into what is now unrelated data"
    );
    assert!(
        line.bytes.iter().all(|&b| b == b'z'),
        "must not splice together old and new content: every byte of the line read back \
         must be from the new content, none from the old"
    );
}

#[tokio::test]
async fn idle_watcher_survives_rotation_without_reading_wrong_file() {
    // A rotation while idle: the original file is renamed away and a new,
    // unrelated file is created at the same path. `FileServer`'s
    // fingerprint-based identity tracking is what actually prevents
    // misattributing content across this rename in production; here we
    // verify the pieces `FileWatcher` itself is responsible for: identity
    // (dev/inode) is checked on reactivation via `update_path`/`reactivate`,
    // so a same-path-different-file swap cannot silently resume from a
    // stale offset into unrelated content.
    let dir = tempdir().unwrap();
    let path = dir.path().join("rotated.log");
    fs::write(&path, b"original content here\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    let original_identity = watcher_identity(&watcher);

    let _ = watcher.read_line().await.expect("read_line error");
    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Simulate rotation: move the original file away, create a new one in
    // its place with different (shorter) content.
    let archived = dir.path().join("rotated.log.1");
    fs::rename(&path, &archived).unwrap();
    fs::write(&path, b"new\n").unwrap();

    // A cheap stat-only poll will very likely see *some* difference (size
    // and/or mtime), prompting reactivation.
    let changed = watcher.check_for_new_data().await.unwrap_or(true);
    if changed {
        watcher.reactivate().await.expect("reactivate failed");
        let new_identity = watcher_identity(&watcher);
        assert_ne!(
            original_identity, new_identity,
            "reactivating onto a rotated path must pick up the new file's identity"
        );
        // Regression coverage for a bug found in review: identity alone isn't enough --
        // reactivate() must also reset file_position to 0 when the identity changes,
        // rather than seeking the new file to the old file's stale offset (which, for a
        // file rotated at the same path, would skip the new file's opening bytes, or --
        // if the new file happens to be shorter than the old offset -- read nothing at
        // all until it grows past that point). Assert on the observable behavior (what
        // gets read), not just the internal position field, since that's what would
        // actually be lost in production.
        assert_eq!(
            watcher.get_file_position(),
            0,
            "reactivating onto a file with a different identity must reset the read \
             position, not seek to the old file's stale offset"
        );
        let result = watcher.read_line().await.expect("read_line error");
        assert_eq!(
            result
                .raw_line
                .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
            Some("new".to_string()),
            "must read the rotated-in file's own content from the start, not skip past it"
        );
    }
}

/// Test-only accessor into the private dev/inode identity, used to assert
/// that reactivation onto a rotated file picks up a genuinely different
/// identity rather than silently continuing to treat it as the same file.
fn watcher_identity(watcher: &FileWatcher) -> Option<(u64, u64)> {
    watcher.identity
}

#[tokio::test]
async fn idle_gzip_file_detected_correctly_on_reactivation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("idle.gz");

    // Start with an empty file (so the watcher, if it were to open it,
    // wouldn't see gzip magic yet), matching a plausible "log rotated to a
    // fresh, not-yet-compressed placeholder" scenario is overkill here --
    // simpler: start idle via an old, checkpoint-complete plain file, then
    // have the "new data" that appears actually be a gzip stream. This
    // covers "gzip detection must be deferred until reopen" from an idle
    // watcher that never inspected the file's content at all.
    let ignore_before = Some(write_file_and_ignore_before(&path, b""));
    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Checkpoint(0),
        ignore_before,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_idle(), "empty, old, fully-read file starts idle");

    // Now replace the empty file's content with a gzip stream (simulating
    // a log manager compressing a rotated-in file in place).
    let gz = gzip_encode(b"compressed line\n").await;
    fs::write(&path, &gz).unwrap();

    let changed = watcher.check_for_new_data().await.unwrap();
    assert!(changed);
    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result
            .raw_line
            .map(|l| String::from_utf8(l.bytes.to_vec()).unwrap()),
        Some("compressed line".to_string()),
        "gzip must be transparently detected and decoded on reactivation"
    );
}

#[tokio::test]
async fn idle_reactivation_resets_position_when_compression_format_changes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("format-change.log");
    fs::write(&path, b"old\n").unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.read_line().await.unwrap().raw_line.is_some());
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    fs::write(&path, gzip_encode(b"new compressed content\n").await).unwrap();
    assert!(watcher.check_for_new_data().await.unwrap());
    watcher.reactivate().await.expect("reactivate failed");

    assert_eq!(
        watcher
            .read_line()
            .await
            .unwrap()
            .raw_line
            .map(|line| String::from_utf8(line.bytes.to_vec()).unwrap()),
        Some("new compressed content".to_string())
    );
}

#[tokio::test]
async fn idle_gzip_read_from_end_stays_skipped_on_reactivation() {
    // Regression test for a bug found in review: `read_from: end` on a gzip file installs a
    // null reader and leaves `file_position` at `0` (the "already read, ignore" case in
    // `FileWatcher::new`, since a gzip stream can't be resumed from an arbitrary offset and
    // skipping to the actual end isn't possible without decoding it). If the watcher goes idle
    // (EOF timeout) and is later reactivated by a bare mtime bump, `file_position == 0` alone is
    // indistinguishable from "never started decoding, safe to start from the beginning" -- so
    // without tracking that this stream was deliberately skipped, reactivation would install a
    // real gzip decoder and emit the entire backlog `read_from: end` was supposed to skip.

    let dir = tempdir().unwrap();
    let path = dir.path().join("skip_from_end.gz");
    let gz = gzip_encode(b"backlog line that should stay skipped\n").await;
    fs::write(&path, &gz).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::End,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());
    assert_eq!(
        watcher.get_file_position(),
        0,
        "read_from: end on a gzip file resolves to position 0 (can't seek into a gzip stream)"
    );

    // Nothing should be readable: the stream was deliberately skipped, not actually positioned
    // at the (nonexistent, for gzip) "end".
    let result = watcher.read_line().await.expect("read_line error");
    assert!(result.raw_line.is_none());

    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Simulate the file being touched (e.g. the log manager appending another compressed
    // member, or just an mtime bump) without changing the fact that this stream was skipped.
    let mut gz_touched = gz.clone();
    gz_touched.extend_from_slice(&gzip_encode(b"appended after going idle\n").await);
    fs::write(&path, &gz_touched).unwrap();

    let changed = watcher.check_for_new_data().await.unwrap();
    assert!(changed);
    watcher.reactivate().await.expect("reactivate failed");
    assert!(watcher.is_active());

    let result = watcher.read_line().await.expect("read_line error");
    assert!(
        result.raw_line.is_none(),
        "a gzip stream skipped via `read_from: end` must stay skipped after an idle \
         reactivation triggered by a mere mtime/size change, not suddenly decode and emit \
         the backlog it was supposed to skip"
    );
}

#[tokio::test]
async fn idle_gzip_reactivation_does_not_misdetect_truncation_from_compressed_size() {
    // Regression test for a bug found in review: `reactivate`'s own truncation check compares
    // `metadata().len()` (the compressed on-disk size) against `self.file_position`, which for a
    // gzip stream read from the beginning counts *decompressed* bytes emitted by the decoder.
    // For any reasonably compressible content, decompressed size quickly exceeds the compressed
    // file size, so this comparison would misfire as "truncated" on ordinary content, resetting
    // file_position to 0 and replaying the entire backlog on every reactivation.

    let dir = tempdir().unwrap();
    let path = dir.path().join("compressible.gz");
    // Highly compressible content so decompressed size >> compressed on-disk size.
    let decompressed = "the quick brown fox jumps over the lazy dog\n".repeat(200);
    let gz = gzip_encode(decompressed.as_bytes()).await;
    assert!(
        (gz.len() as u64) < decompressed.len() as u64,
        "sanity check: the test content must actually compress smaller than its decompressed size"
    );
    fs::write(&path, &gz).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        decompressed.len() + 1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    assert!(watcher.is_active());

    // Drain the whole decompressed stream so file_position ends up well past the compressed
    // on-disk size.
    while watcher
        .read_line()
        .await
        .expect("read_line error")
        .raw_line
        .is_some()
    {}
    let position_before = watcher.get_file_position();
    assert!(
        position_before > gz.len() as u64,
        "sanity check: decompressed position must exceed the compressed on-disk size"
    );

    watcher.deactivate().await;
    assert!(watcher.is_idle());

    // Touch the file (e.g. an mtime bump from an unrelated append) without truncating it.
    let mut gz_touched = gz.clone();
    gz_touched.extend_from_slice(&gzip_encode(b"more\n").await);
    fs::write(&path, &gz_touched).unwrap();

    let changed = watcher.check_for_new_data().await.unwrap();
    assert!(changed);
    watcher.reactivate().await.expect("reactivate failed");

    assert_eq!(
        watcher.get_file_position(),
        position_before,
        "reactivate must not reset position to 0 just because the compressed on-disk size is \
         smaller than the decompressed file_position -- that's expected for gzip, not evidence \
         of truncation"
    );
}

#[tokio::test]
async fn idle_gzip_with_unknown_raw_size_baseline_does_not_reset_position() {
    // If metadata fails while entering Idle, the fallback must not use gzip's decompressed
    // file_position as a raw on-disk size. Otherwise the next successful stat appears to be a
    // truncation whenever the compressed file is smaller than its decoded content.

    let mut compressed = Vec::new();
    let decompressed = b"compressible line\n".repeat(200);
    GzipEncoder::new(decompressed.as_slice())
        .read_to_end(&mut compressed)
        .await
        .unwrap();

    let dir = tempdir().unwrap();
    let path = dir.path().join("unknown-baseline.gz");
    fs::write(&path, &compressed).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        decompressed.len() + 1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");
    while watcher.read_line().await.unwrap().raw_line.is_some() {}
    let position_before = watcher.get_file_position();
    assert!(position_before > compressed.len() as u64);

    watcher.deactivate().await;
    if let WatcherState::Idle {
        last_known_size, ..
    } = &mut watcher.state
    {
        // Model the metadata failure in deactivate(): no raw-size baseline is available.
        *last_known_size = None;
    } else {
        panic!("watcher should be idle");
    }

    assert!(watcher.check_for_new_data().await.unwrap());
    watcher.reactivate().await.expect("reactivate failed");
    assert_eq!(watcher.get_file_position(), position_before);
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
}

#[tokio::test]
async fn reactivate_resumes_gzip_member_appended_after_idle() {
    // A gzip watcher that already decoded member 1, went idle, and then had member 2 appended
    // must emit only member 2 on reactivate -- not a duplicate of member 1, not nothing.

    let dir = tempdir().unwrap();
    let path = dir.path().join("multi.gz");
    let member1 = gzip_encode(b"first\n").await;
    fs::write(&path, &member1).unwrap();

    let mut watcher = FileWatcher::new(
        path.clone(),
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(result.raw_line.unwrap().bytes, "first");

    // Hits real EOF between members.
    let eof = watcher.read_line().await.expect("read_line error");
    assert!(eof.raw_line.is_none());

    watcher.deactivate().await;
    assert!(watcher.is_idle());

    let member2 = gzip_encode(b"second\n").await;
    let mut combined = member1;
    combined.extend_from_slice(&member2);
    fs::write(&path, &combined).unwrap();

    assert!(watcher.check_for_new_data().await.unwrap());
    watcher.reactivate().await.expect("reactivate failed");

    let result = watcher.read_line().await.expect("read_line error");
    assert_eq!(
        result.raw_line.unwrap().bytes,
        "second",
        "must resume with member 2 only, not replay member 1"
    );
}

#[tokio::test]
async fn unchanged_gzip_does_not_force_reactivation_after_idle_transition() {
    let mut encoded = Vec::new();
    GzipEncoder::new(&b"quiet\n"[..])
        .read_to_end(&mut encoded)
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quiet.gz");
    fs::write(&path, encoded).unwrap();

    let mut watcher = FileWatcher::new(
        path,
        ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
        true,
    )
    .await
    .expect("FileWatcher::new failed");

    assert!(watcher.read_line().await.unwrap().raw_line.is_some());
    assert!(watcher.read_line().await.unwrap().raw_line.is_none());
    watcher.deactivate().await;

    assert!(watcher.is_idle());
    assert!(
        !watcher.check_for_new_data().await.unwrap(),
        "an unchanged gzip must not be reactivated solely because it entered Idle"
    );
}

#[test]
fn skip_prefix_reader_yields_instead_of_blocking_on_a_large_skip() {
    // Regression test for a bug found in review: a single `poll_read` used to loop until the
    // entire (possibly huge) skip amount was discarded, which could starve other tasks on the
    // same worker thread when resuming a gzip watcher with a large decompressed offset. It must
    // instead return `Pending` (and wake itself) after a bounded amount of work per call.
    use std::{
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    use tokio::io::AsyncRead;

    // Always has more zero bytes ready, so the only thing that can end the loop is the reader's
    // own per-call budget, not the source running out of data.
    struct AlwaysReady;
    impl tokio::io::AsyncRead for AlwaysReady {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            buf.initialize_unfilled();
            let n = buf.remaining();
            buf.advance(n);
            Poll::Ready(Ok(()))
        }
    }

    let skip = SKIP_CHUNK_BYTES as u64 * 100;
    let mut reader = SkipPrefixReader::new(AlwaysReady, skip);
    let mut out = [0u8; 8];
    let mut read_buf = tokio::io::ReadBuf::new(&mut out);
    let mut cx = Context::from_waker(Waker::noop());

    let mut polls = 0;
    loop {
        polls += 1;
        assert!(
            polls < 1000,
            "skip never completed after {polls} polls; each poll should make bounded progress"
        );
        match Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf) {
            Poll::Pending => {}
            Poll::Ready(Ok(())) => break,
            Poll::Ready(Err(e)) => panic!("unexpected error: {e}"),
        }
    }
    assert!(
        polls > 1,
        "the whole {skip}-byte skip completed in a single poll_read call, meaning it never \
         yielded back to the executor"
    );
    assert!(
        reader.scratch.is_none(),
        "the skip buffer must be released before the reader delegates to the underlying stream"
    );
}

#[test]
fn skip_prefix_reader_stays_at_eof_after_short_input() {
    use std::{
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    use tokio::io::AsyncRead;

    let mut reader = SkipPrefixReader::new(tokio::io::empty(), 1);
    let mut out = [0u8; 1];
    let mut read_buf = tokio::io::ReadBuf::new(&mut out);
    let mut cx = Context::from_waker(Waker::noop());

    assert!(matches!(
        Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf),
        Poll::Ready(Ok(()))
    ));
    assert!(matches!(
        Pin::new(&mut reader).poll_read(&mut cx, &mut read_buf),
        Poll::Ready(Ok(()))
    ));
}

#[tokio::test]
async fn updating_path_resets_eof_backoff() {
    for replace_file in [false, true] {
        let dir = tempfile::TempDir::new().unwrap();
        let old_path = dir.path().join("old.log");
        let new_path = dir.path().join("new.log");
        std::fs::write(&old_path, b"first\n").unwrap();
        let mut watcher = FileWatcher::new(
            old_path.clone(),
            file_source_common::ReadFrom::Beginning,
            None,
            1024,
            Bytes::from_static(b"\n"),
            false,
        )
        .await
        .unwrap();
        for _ in 0..16 {
            watcher.track_read_attempt();
            watcher.track_read_eof();
        }
        assert_eq!(read_retry_delay(&watcher), EOF_READ_BACKOFF_MAX);

        if replace_file {
            std::fs::write(&new_path, b"second\n").unwrap();
        } else {
            std::fs::rename(&old_path, &new_path).unwrap();
        }
        let old_info = watcher.update_path(new_path).await.unwrap();
        assert_eq!(old_info.is_some(), replace_file);
        if let Some(old_info) = old_info {
            assert!(old_info.reached_eof);
        }
        assert!(!watcher.reached_eof());
        assert_eq!(read_retry_delay(&watcher), EOF_READ_BACKOFF_MIN);
        let line = watcher.read_line().await.unwrap().raw_line.unwrap();
        let expected: &[u8] = if replace_file { b"second" } else { b"first" };
        assert_eq!(line.bytes.as_ref(), expected);
    }
}

#[tokio::test]
async fn is_gzipped_handles_one_byte_short_reads() {
    use std::{
        io::{self, Cursor, SeekFrom},
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncSeek, BufReader, ReadBuf};

    struct OneByteReader(Cursor<Vec<u8>>);

    impl AsyncRead for OneByteReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut single = [0u8; 1];
            let mut sub = ReadBuf::new(&mut single);
            match Pin::new(&mut self.0).poll_read(cx, &mut sub) {
                Poll::Ready(Ok(())) => {
                    buf.put_slice(sub.filled());
                    Poll::Ready(Ok(()))
                }
                other => other,
            }
        }
    }

    impl AsyncSeek for OneByteReader {
        fn start_seek(mut self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
            Pin::new(&mut self.0).start_seek(position)
        }

        fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
            Pin::new(&mut self.0).poll_complete(cx)
        }
    }

    let mut gz = Vec::new();
    GzipEncoder::new(&b"hello\n"[..])
        .read_to_end(&mut gz)
        .await
        .unwrap();

    let mut reader = BufReader::new(OneByteReader(Cursor::new(gz.clone())));
    assert!(is_gzipped(&mut reader).await.unwrap());
    // Verify reader was rewound to offset 0 so no header bytes were consumed.
    let mut after = Vec::new();
    reader.read_to_end(&mut after).await.unwrap();
    assert_eq!(after, gz);

    // 0-byte, 1-byte (0x1f), and plain-text files return false without erroring.
    for data in [vec![], vec![0x1f], b"plain\n".to_vec()] {
        let mut r = BufReader::new(OneByteReader(Cursor::new(data.clone())));
        assert!(!is_gzipped(&mut r).await.unwrap());
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, data);
    }
}

#[inline]
pub fn delay(attempts: u32) {
    let delay: u64 = match attempts {
        0 => return,
        1 => 1,
        2 => 4,
        3 => 8,
        4 => 16,
        5 => 32,
        6 => 64,
        7 => 128,
        8 => 256,
        _ => 512,
    };
    let sleep_time = std::time::Duration::from_millis(delay);
    std::thread::sleep(sleep_time);
}
