mod bytes_unread;
mod experiment;
mod experiment_no_truncations;

use std::{fs, path::PathBuf, str, thread};

use async_compression::tokio::bufread::GzipEncoder;
use bytes::Bytes;
use file_source_common::buffer::LineBufferState;
use quickcheck::{Arbitrary, Gen};
use tokio::{io::AsyncReadExt as _, time::Instant};

use super::{EOF_READ_BACKOFF_MAX, EOF_READ_BACKOFF_MIN, FileReader, FileWatcher, is_gzipped};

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
    async fn encode(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        GzipEncoder::new(data).read_to_end(&mut out).await.unwrap();
        out
    }

    let dir = tempfile::TempDir::new().expect("could not create tempdir");
    let path = dir.path().join("multi.gz");

    // Write two separate gzip members into one file — the bug dropped the second.
    let mut bytes = encode(b"first\n").await;
    bytes.extend(encode(b"second\n").await);
    fs::write(&path, &bytes).unwrap();

    let mut fw = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        100_000,
        Bytes::from("\n"),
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

fn watcher_for_timing() -> FileWatcher {
    let now = Instant::now();

    FileWatcher {
        path: PathBuf::new(),
        findable: true,
        reader: FileReader::Null(std::io::Cursor::new(Vec::new())),
        file_position: 0,
        devno: 0,
        inode: 0,
        is_dead: false,
        reached_eof: false,
        last_read_attempt: now,
        last_read_success: now,
        read_retry_delay: EOF_READ_BACKOFF_MIN,
        last_seen: now,
        max_line_bytes: 1024,
        line_delimiter: Bytes::from_static(b"\n"),
        line_state: LineBufferState::new(),
    }
}

#[tokio::test]
async fn partial_line_preserves_true_start_offset() {
    use std::io::Write as _;

    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("partial.log");
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(b"hello ").unwrap();
    f.flush().unwrap();

    let mut fw = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\n"),
    )
    .await
    .unwrap();

    // First poll buffers "hello " without newline.
    assert!(fw.read_line().await.unwrap().raw_line.is_none());

    // Complete line 1 and write line 2.
    f.write_all(b"world\nsecond\n").unwrap();
    f.flush().unwrap();

    let l1 = fw.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(l1.bytes.as_ref(), b"hello world");
    assert_eq!(l1.offset, 0);

    let l2 = fw.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(l2.bytes.as_ref(), b"second");
    assert_eq!(l2.offset, 12);
}

#[tokio::test]
async fn multibyte_delimiter_split_across_eof_and_overlapping_prefix() {
    use std::io::Write as _;

    // Case 1: CRLF (`\r\n`) split across EOF between two polls.
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("crlf.log");
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(b"hello\r").unwrap();
    f.flush().unwrap();

    let mut fw = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"\r\n"),
    )
    .await
    .unwrap();

    assert!(fw.read_line().await.unwrap().raw_line.is_none());

    f.write_all(b"\nworld\r\n").unwrap();
    f.flush().unwrap();

    let l1 = fw.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(l1.bytes.as_ref(), b"hello");
    assert_eq!(l1.offset, 0);

    let l2 = fw.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(l2.bytes.as_ref(), b"world");
    assert_eq!(l2.offset, 7);

    // Case 2: Overlapping delimiter `AAB` where chunk 1 ends with `AA` and chunk 2 starts with `AB`
    // (`firstAA` + `ABsecondAAB` = `firstA` + `AAB` + `second` + `AAB`).
    let path2 = dir.path().join("overlap.log");
    let mut f2 = fs::File::create(&path2).unwrap();
    f2.write_all(b"firstAA").unwrap();
    f2.flush().unwrap();

    let mut fw2 = FileWatcher::new(
        path2,
        file_source_common::ReadFrom::Beginning,
        None,
        1024,
        Bytes::from_static(b"AAB"),
    )
    .await
    .unwrap();

    assert!(fw2.read_line().await.unwrap().raw_line.is_none());

    f2.write_all(b"ABsecondAAB").unwrap();
    f2.flush().unwrap();

    let o1 = fw2.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(o1.bytes.as_ref(), b"firstA");
    let o2 = fw2.read_line().await.unwrap().raw_line.unwrap();
    assert_eq!(o2.bytes.as_ref(), b"second");
}

#[tokio::test]
async fn oversized_line_split_across_eof_discards_once_and_preserves_next_offset() {
    use std::io::Write as _;

    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("big.log");
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(b"0123456789abcdef").unwrap(); // 16 bytes > max_line_bytes=10
    f.flush().unwrap();

    let mut fw = FileWatcher::new(
        path,
        file_source_common::ReadFrom::Beginning,
        None,
        10,
        Bytes::from_static(b"\n"),
    )
    .await
    .unwrap();

    let r1 = fw.read_line().await.unwrap();
    assert!(r1.raw_line.is_none());
    assert_eq!(r1.discarded_for_size_and_truncated.len(), 1);

    // Second chunk of the same oversized line must NOT emit a duplicate discard event.
    f.write_all(b"ghijk").unwrap();
    f.flush().unwrap();
    let r2 = fw.read_line().await.unwrap();
    assert!(r2.raw_line.is_none());
    assert_eq!(r2.discarded_for_size_and_truncated.len(), 0);

    // Finish the oversized line and append a valid line starting at offset 22.
    f.write_all(b"\nok\n").unwrap();
    f.flush().unwrap();
    let r3 = fw.read_line().await.unwrap();
    assert_eq!(r3.discarded_for_size_and_truncated.len(), 0);
    let ok = r3.raw_line.unwrap();
    assert_eq!(ok.bytes.as_ref(), b"ok");
    assert_eq!(ok.offset, 22);
}

#[test]
fn backs_off_after_eof() {
    let mut watcher = watcher_for_timing();

    watcher.track_read_attempt();
    watcher.track_read_eof();

    assert_eq!(watcher.read_retry_delay, EOF_READ_BACKOFF_MIN);
    assert!(!watcher.should_read());

    thread::sleep(EOF_READ_BACKOFF_MIN);

    assert!(watcher.should_read());

    watcher.track_read_attempt();
    watcher.track_read_eof();

    assert_eq!(
        watcher.read_retry_delay,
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

    assert_eq!(watcher.read_retry_delay, EOF_READ_BACKOFF_MAX);

    watcher.track_read_success();

    assert_eq!(watcher.read_retry_delay, EOF_READ_BACKOFF_MIN);
    assert!(!watcher.reached_eof());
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
        )
        .await
        .unwrap();
        for _ in 0..16 {
            watcher.track_read_attempt();
            watcher.track_read_eof();
        }
        assert_eq!(watcher.read_retry_delay, EOF_READ_BACKOFF_MAX);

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
        assert_eq!(watcher.read_retry_delay, EOF_READ_BACKOFF_MIN);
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
