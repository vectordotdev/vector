use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_compression::tokio::bufread::GzipEncoder;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use file_source_common::{
    Checkpointer, Clock, FingerprintStrategy, Fingerprinter, MonotonicInstant, ReadFrom,
};
use proptest::prelude::*;
use tokio::io::AsyncReadExt as _;

use crate::file_server::{FileServer, FileServerState, Line};

use super::{
    action::{DstConfig, SimAction, arb_actions, arb_dst_config},
    clock::SimClock,
    emitter::RecordingEmitter,
    fs::{SimFileSystem, SimPathsProvider},
    runner::{DstRunner, run_dst_scenario},
};

fn make_server(
    fs: &SimFileSystem,
    emitter: RecordingEmitter,
    strategy: FingerprintStrategy,
    max_line_bytes: usize,
    line_delimiter: &'static [u8],
) -> FileServer<SimPathsProvider, RecordingEmitter> {
    FileServer {
        paths_provider: fs.paths_provider(&["/logs/*"], &[]),
        max_read_bytes: 2048,
        ignore_checkpoints: false,
        read_from: ReadFrom::Beginning,
        ignore_before: None,
        max_line_bytes,
        line_delimiter: Bytes::from_static(line_delimiter),
        data_dir: PathBuf::from("/data"),
        glob_minimum_cooldown: Duration::from_secs(1),
        fingerprinter: Fingerprinter::new(strategy, max_line_bytes, false),
        oldest_first: false,
        remove_after: None,
        emitter,
        rotate_wait: Duration::from_secs(300),
    }
}

async fn step_and_ack(
    state: &mut FileServerState<SimPathsProvider, RecordingEmitter, SimFileSystem, SimClock>,
    out: &mut Vec<Line>,
) -> Duration {
    let start_len = out.len();
    let backoff = state.step(out).await;
    for line in &out[start_len..] {
        state.checkpoints().update(line.file_id, line.end_offset);
    }
    backoff
}

// ---------------------------------------------------------------------------
// Characterization tests pinning CURRENT behavior (reproducing known bugs)
// ---------------------------------------------------------------------------

/// Reproduces bug #1: Under `DevInode`, in-place truncation (`copytruncate`) is
/// not detected by `FileWatcher`. New writes shorter than the previous file size
/// are silently missed until the file grows past the old offset.
#[tokio::test]
async fn characterize_copytruncate_stalls_under_dev_inode() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    fs.append_bytes("/logs/app.log", b"first line of considerable length\n");

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(&fs, emitter, FingerprintStrategy::DevInode, 1024, b"\n");
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    step_and_ack(&mut state, &mut lines).await;
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text.as_ref(), b"first line of considerable length");

    // In-place truncate (copytruncate) and write a shorter line.
    fs.truncate_file("/logs/app.log", 0);
    fs.append_bytes("/logs/app.log", b"after\n");

    for _ in 0..5 {
        clock.advance(Duration::from_secs(2));
        step_and_ack(&mut state, &mut lines).await;
    }

    // CURRENT BEHAVIOR (bug): "after" is never read because cursor > file_size.
    assert_eq!(lines.len(), 1);
}

/// Reproduces bug #2: A multi-byte delimiter (`\r\n`) split across an EOF boundary
/// loses `partial_delim` between `read_line_at` calls, corrupting line framing.
#[tokio::test]
async fn characterize_multibyte_delimiter_split_across_eof() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    fs.append_bytes("/logs/app.log", b"hello\r");

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(&fs, emitter, FingerprintStrategy::DevInode, 1024, b"\r\n");
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    step_and_ack(&mut state, &mut lines).await;
    assert!(lines.is_empty());

    // Now the writer flushes the second byte of `\r\n` plus the next line.
    clock.advance(Duration::from_secs(1));
    fs.append_bytes("/logs/app.log", b"\nworld\r\n");
    step_and_ack(&mut state, &mut lines).await;

    // CURRENT BEHAVIOR (bug): `\r` was flushed into `buf` on EOF, so `\n` failed
    // to complete `\r\n`, merging the two lines into one.
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text.as_ref(), b"hello\r\nworld");
}

/// Reproduces bug #3: An oversized line (`> max_line_bytes`) split across EOF
/// resets the local `discarding` flag and emits duplicate `FileLineTooLong` events.
#[tokio::test]
async fn characterize_oversized_line_split_across_eof_emits_duplicate_events() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    fs.append_bytes("/logs/app.log", b"0123456789abcdef"); // 16 bytes > max_line_bytes=10

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(
        &fs,
        emitter.clone(),
        FingerprintStrategy::DevInode,
        10,
        b"\n",
    );
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    // Poll 1: hits EOF before `\n` -> returns raw_line: None (note: poll_files only
    // emits `discarded_for_size_and_truncated` when `raw_line: Some(...)`!).
    step_and_ack(&mut state, &mut lines).await;

    // Poll 2: more bytes of the same oversized line arrive, still no `\n`.
    clock.advance(Duration::from_secs(1));
    fs.append_bytes("/logs/app.log", b"ghijk");
    step_and_ack(&mut state, &mut lines).await;

    // Poll 3: `\n` finally arrives, followed by a valid short line.
    clock.advance(Duration::from_secs(1));
    fs.append_bytes("/logs/app.log", b"\nok\n");
    step_and_ack(&mut state, &mut lines).await;

    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text.as_ref(), b"ok");
    // CURRENT BEHAVIOR: the oversized line was discarded across 3 calls; the first
    // two discarded events were silently dropped by `while let Ok(RawLineResult { raw_line: Some(...) })`
    // and the third emitted a `line_too_long` event on the final call.
    emitter.with_events(|ev| {
        assert_eq!(ev.line_too_long.len(), 1);
    });
}

/// Reproduces bug #4: Under `DevInode`, a freshly created 0-byte `.gz` file is
/// opened before its 2-byte gzip magic header is written and permanently treated
/// as plain text.
#[tokio::test]
async fn characterize_dev_inode_zero_byte_gzip_misclassified() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    fs.create_file("/logs/archive.gz");

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(&fs, emitter, FingerprintStrategy::DevInode, 1024, b"\n");
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    step_and_ack(&mut state, &mut lines).await;
    assert!(lines.is_empty());

    // Now write valid gzip data containing "compressed\n" plus a trailing newline
    // so a plain reader can emit bytes.
    let mut encoded = Vec::new();
    GzipEncoder::new(&b"compressed\n"[..])
        .read_to_end(&mut encoded)
        .await
        .unwrap();
    encoded.push(b'\n');

    clock.advance(Duration::from_secs(1));
    fs.append_bytes("/logs/archive.gz", &encoded);
    step_and_ack(&mut state, &mut lines).await;

    // CURRENT BEHAVIOR (bug): Read as raw gzip bytes, NOT decompressed "compressed".
    assert_eq!(lines.len(), 1);
    assert_ne!(lines[0].text.as_ref(), b"compressed");
}

/// Reproduces quirk #5: Once a file has been idle for >= 10s, `FileWatcher::should_read_at`
/// drops to polling only once every 10s, causing up to 10s read latency on newly appended data.
#[tokio::test]
async fn characterize_idle_file_10s_poll_cliff() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    fs.append_bytes("/logs/quiet.log", b"initial\n");

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(&fs, emitter, FingerprintStrategy::DevInode, 1024, b"\n");
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    step_and_ack(&mut state, &mut lines).await;
    assert_eq!(lines.len(), 1);

    // Go idle for 11 seconds, then poll once (recording last_read_attempt at t=11s).
    clock.advance(Duration::from_secs(11));
    step_and_ack(&mut state, &mut lines).await;

    // New data arrives 1 second later (t=12s).
    clock.advance(Duration::from_secs(1));
    fs.append_bytes("/logs/quiet.log", b"wakeup\n");

    // Polling at t=12s, t=15s, t=20s STILL skips the file because
    // `last_read_attempt` was at t=11s and `< 10s` have elapsed.
    step_and_ack(&mut state, &mut lines).await;
    clock.advance(Duration::from_secs(3));
    step_and_ack(&mut state, &mut lines).await;
    clock.advance(Duration::from_secs(5));
    step_and_ack(&mut state, &mut lines).await;
    assert_eq!(lines.len(), 1, "still blocked by 10s idle cliff at +9s");

    // Only after > 10s since last_read_attempt does it finally read "wakeup".
    clock.advance(Duration::from_secs(2));
    step_and_ack(&mut state, &mut lines).await;
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1].text.as_ref(), b"wakeup");
}

// ---------------------------------------------------------------------------
// Pathological idle-file overhead baseline (for future scheduler comparisons)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn characterize_many_idle_files_read_overhead() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    let idle_count = 200;
    for i in 0..idle_count {
        fs.append_bytes(format!("/logs/idle_{i:03}.log"), b"seed\n");
    }
    fs.append_bytes("/logs/hot_0.log", b"hot0_init\n");
    fs.append_bytes("/logs/hot_1.log", b"hot1_init\n");

    let mut checkpointer =
        Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let server = make_server(&fs, emitter, FingerprintStrategy::DevInode, 1024, b"\n");
    let mut state =
        FileServerState::init(server, &mut checkpointer, fs.clone(), clock.clone()).await;

    let mut lines = Vec::new();
    // Initial drain
    step_and_ack(&mut state, &mut lines).await;
    assert_eq!(lines.len(), idle_count + 2);

    fs.reset_stats();
    let hot_writes = 50;
    for i in 0..hot_writes {
        clock.advance(Duration::from_millis(300));
        fs.append_bytes("/logs/hot_0.log", format!("h0_{i}\n").as_bytes());
        fs.append_bytes("/logs/hot_1.log", format!("h1_{i}\n").as_bytes());
        step_and_ack(&mut state, &mut lines).await;
    }

    assert_eq!(lines.len(), idle_count + 2 + hot_writes * 2);
    let fs_stats = fs.stats();
    // Baseline: with 200 idle files over 50 * 300ms = 15s, the current polling loop
    // executes thousands of wasted `read()` calls against idle files.
    assert!(
        fs_stats.reads > (hot_writes as u64) * 10,
        "expected polling baseline to execute many idle reads, got {}",
        fs_stats.reads
    );
}

/// Regression test for P0 clock-sampling review finding: slow filesystem I/O
/// during startup or discovery must NOT backdate `remove_after` grace periods
/// for small files discovered later in the scan.
#[tokio::test]
async fn slow_io_does_not_backdate_grace_periods() {
    let clock = SimClock::new();
    let fs = SimFileSystem::new(clock.clone());
    let emitter = RecordingEmitter::new();

    // 4 normal files + 1 small file at the end (lexicographically last: `z_small.log`).
    for i in 0..4 {
        fs.append_bytes(format!("/logs/a_{i}.log"), b"enough data for checksum\n");
    }
    fs.create_file("/logs/z_small.log");

    // Simulate slow filesystem I/O: 500ms per open/read/stat.
    // Fingerprinting `a_0..a_3` takes ~6s before `z_small.log` fails checksum (~t=7s),
    // and watching `a_0..a_3` takes ~6s more (~t=13s).
    // With `remove_after = 8s`:
    //   - Backdated to t=0s -> elapsed 13s >= 8s -> wrongly deleted immediately!
    //   - Stamped at checksum failure (~t=7s) -> elapsed ~6s < 8s -> preserved!
    fs.set_io_latency(Duration::from_millis(500));

    let mut cp = Checkpointer::new_with(&PathBuf::from("/data"), fs.clone(), clock.clone());
    let mut server = make_server(
        &fs,
        emitter,
        FingerprintStrategy::FirstLinesChecksum {
            ignored_header_bytes: 0,
            lines: 1,
        },
        1024,
        b"\n",
    );
    server.remove_after = Some(Duration::from_secs(8));
    let mut state = FileServerState::init(server, &mut cp, fs.clone(), clock.clone()).await;

    fs.set_io_latency(Duration::ZERO);
    let mut lines = Vec::new();
    step_and_ack(&mut state, &mut lines).await;
    assert!(
        fs.exists("/logs/z_small.log"),
        "small file discovered late in slow startup scan must not be backdated to t=0"
    );

    // After the remaining grace period truly elapses, it IS cleaned up.
    clock.advance(Duration::from_secs(8));
    step_and_ack(&mut state, &mut lines).await;
    assert!(!fs.exists("/logs/z_small.log"));
}

#[test]
fn dst_final_drain_handles_large_backlog_and_rotate_outside_glob() {
    // Repro 1 (pront): 2-member gzip in slot 0 + 119 lines in slot 1 with oldest_first & max_read_bytes=32.
    let mut actions = vec![SimAction::CreateGzipFile {
        slot: 0,
        members: 2,
    }];
    actions.extend(std::iter::repeat_n(SimAction::AppendLine { slot: 1 }, 119));
    run_dst_scenario(
        DstConfig {
            strategy: FingerprintStrategy::DevInode,
            oldest_first: true,
            max_read_bytes: 32,
            max_line_bytes: 128,
            max_bytes_per_read: None,
            remove_after_secs: None,
            rotate_wait_secs: 300,
        },
        &actions,
    )
    .expect("119-line oldest_first backlog must drain completely");

    // Repro 2 (Codex): 118 lines in slot 0 + RotateOutsideGlob with max_read_bytes=32 & rotate_wait=300s.
    let mut actions2: Vec<SimAction> =
        std::iter::repeat_n(SimAction::AppendLine { slot: 0 }, 118).collect();
    actions2.push(SimAction::RotateOutsideGlob { slot: 0 });
    run_dst_scenario(
        DstConfig {
            strategy: FingerprintStrategy::DevInode,
            oldest_first: false,
            max_read_bytes: 32,
            max_line_bytes: 128,
            max_bytes_per_read: None,
            remove_after_secs: None,
            rotate_wait_secs: 300,
        },
        &actions2,
    )
    .expect("118-line RotateOutsideGlob backlog must drain without expiring rotate_wait");
}

#[derive(Clone)]
struct PauseAfterMonotonicSampleClock {
    inner: SimClock,
    pause: Duration,
    armed: Arc<AtomicBool>,
}

impl Clock for PauseAfterMonotonicSampleClock {
    fn now(&self) -> MonotonicInstant {
        let t = self.inner.now();
        if self.armed.swap(false, Ordering::SeqCst) {
            // Simulate a 3s task pause immediately after `now()` is sampled.
            // With `now_utc()` sampled first, the poll sees age 8s (< 10s);
            // if `now()` were sampled first, `now_utc()` would see +3s too and
            // double-count the pause to age 11s (>= 10s).
            self.inner.advance(self.pause);
        }
        t
    }

    fn now_utc(&self) -> DateTime<Utc> {
        self.inner.now_utc()
    }

    fn sleep(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send {
        self.inner.sleep(duration)
    }
}

#[tokio::test]
async fn startup_age_samples_wall_time_before_monotonic() {
    let sim_clock = SimClock::new();
    let fs = SimFileSystem::new(sim_clock.clone());
    fs.create_file("/logs/old.log");
    fs.append_bytes("/logs/old.log", b"existing line\n");
    // File is 5s old when startup begins.
    sim_clock.advance(Duration::from_secs(5));

    let pause_clock = PauseAfterMonotonicSampleClock {
        inner: sim_clock.clone(),
        pause: Duration::from_secs(3),
        armed: Arc::new(AtomicBool::new(true)),
    };

    // Construct `FileWatcher` directly while the 3s pause is armed so it fires
    // inside `FileWatcher::new_with_fs` between the two clock samples.
    let watcher = crate::file_watcher::FileWatcher::new_with_fs(
        PathBuf::from("/logs/old.log"),
        ReadFrom::End,
        None,
        2048,
        Bytes::from_static(b"\n"),
        fs,
        &pause_clock,
    )
    .await
    .expect("open existing file at EOF");

    // The pause must have been consumed by `FileWatcher::new_with_fs` and counted
    // exactly once (5s original age + 3s pause = 8s, NOT 11s).
    assert!(!pause_clock.armed.load(Ordering::SeqCst));
    assert_eq!(
        sim_clock
            .now()
            .saturating_duration_since(watcher.last_read_success()),
        Duration::from_secs(8)
    );
}

#[test]
fn dst_rotate_outside_glob_expiry_allows_unread_suffix() {
    let cfg = DstConfig {
        strategy: FingerprintStrategy::DevInode,
        oldest_first: false,
        max_read_bytes: 32,
        max_line_bytes: 128,
        max_bytes_per_read: None,
        remove_after_secs: None,
        rotate_wait_secs: 300,
    };

    // 1. Exact repro: 12 AppendLine + RotateOutsideGlob + 22×14s clock advances + Step.
    let mut actions: Vec<SimAction> =
        std::iter::repeat_n(SimAction::AppendLine { slot: 0 }, 12).collect();
    actions.push(SimAction::RotateOutsideGlob { slot: 0 });
    actions.extend(std::iter::repeat_n(
        SimAction::AdvanceClock { advance_secs: 14 },
        22,
    ));
    actions.push(SimAction::Step { advance_ms: 0 });
    run_dst_scenario(cfg.clone(), &actions)
        .expect("expired rotated file should pass strict prefix check");

    // 2. Replayed prefix before rotation expiry: unpersisted restarts replay the first
    //    records so total delivered count >= 12 while distinct offset < expected_end_offset.
    let mut replayed: Vec<SimAction> =
        std::iter::repeat_n(SimAction::AppendLine { slot: 0 }, 12).collect();
    replayed.push(SimAction::Step { advance_ms: 1000 });
    replayed.push(SimAction::Step { advance_ms: 1000 });
    replayed.push(SimAction::Restart);
    replayed.push(SimAction::Step { advance_ms: 1000 });
    replayed.push(SimAction::Step { advance_ms: 1000 });
    replayed.push(SimAction::Restart);
    replayed.push(SimAction::RotateOutsideGlob { slot: 0 });
    replayed.extend(std::iter::repeat_n(
        SimAction::AdvanceClock { advance_secs: 14 },
        22,
    ));
    replayed.push(SimAction::Step { advance_ms: 0 });
    run_dst_scenario(cfg, &replayed)
        .expect("replayed rotated file that expires with unread suffix must pass prefix check");
}

#[tokio::test]
async fn dst_mixed_ack_flush_keeps_replay_check_per_file() {
    let config = DstConfig {
        strategy: FingerprintStrategy::DevInode,
        oldest_first: false,
        max_read_bytes: 2048,
        max_line_bytes: 128,
        max_bytes_per_read: None,
        remove_after_secs: None,
        rotate_wait_secs: 300,
    };

    // File A (slot 0) is acked and flushed while File B (slot 1) still has an unacked line.
    let setup_actions = [
        SimAction::AppendLine { slot: 0 },
        SimAction::Step { advance_ms: 1000 },
        SimAction::AckPending,
        SimAction::AppendLine { slot: 1 },
        SimAction::Step { advance_ms: 1000 },
        SimAction::CheckpointFlush { crash_bytes: None },
    ];

    // 1. Healthy restart: A resumes at its saved offset (no replay), B replays cleanly.
    let mut actions_ok = setup_actions.to_vec();
    actions_ok.push(SimAction::Restart);
    let mut runner = DstRunner::new(config.clone()).await;
    for (idx, action) in actions_ok.iter().enumerate() {
        runner.execute_action(idx, action).await.unwrap();
    }
    runner
        .finish_and_verify()
        .await
        .expect("mixed ack flush + restart must succeed when A resumes cleanly");

    // 2. Simulated recovery regression: delete persisted checkpoints before Restart.
    //    File A was acked + flushed, so replaying A MUST be rejected by finish_and_verify.
    let mut runner_reg = DstRunner::new(config).await;
    for (idx, action) in setup_actions.iter().enumerate() {
        runner_reg.execute_action(idx, action).await.unwrap();
    }
    runner_reg
        .fs()
        .unlink_file("/data/checkpoints.json")
        .expect("remove persisted checkpoint to simulate recovery regression");
    runner_reg
        .execute_action(setup_actions.len(), &SimAction::Restart)
        .await
        .unwrap();
    assert!(
        runner_reg.finish_and_verify().await.is_err(),
        "replaying already-flushed file A must fail verification even though file B was unacked"
    );
}

// ---------------------------------------------------------------------------
// Randomized Deterministic Simulation Testing (DST) across multiple files
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 100,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    #[test]
    fn dst_multi_file_lifecycle_dev_inode(actions in arb_actions(120)) {
        run_dst_scenario(
            DstConfig {
                strategy: FingerprintStrategy::DevInode,
                ..DstConfig::default()
            },
            &actions,
        )?;
    }

    #[test]
    fn dst_multi_file_lifecycle_checksum(actions in arb_actions(120)) {
        run_dst_scenario(
            DstConfig {
                strategy: FingerprintStrategy::FirstLinesChecksum {
                    ignored_header_bytes: 0,
                    lines: 1,
                },
                ..DstConfig::default()
            },
            &actions,
        )?;
    }

    #[test]
    fn dst_full_matrix_config_and_actions(
        config in arb_dst_config(),
        actions in arb_actions(120),
    ) {
        run_dst_scenario(config, &actions)?;
    }
}
