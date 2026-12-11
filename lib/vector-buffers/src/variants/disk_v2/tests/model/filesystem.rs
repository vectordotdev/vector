use std::{
    cmp,
    collections::HashMap,
    fmt,
    future::{Future, ready},
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::variants::disk_v2::{
    Filesystem,
    io::{AsyncFile, Metadata, ReadableMemoryMap, WritableMemoryMap},
};

fn io_err_already_exists() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "file already exists")
}

fn io_err_not_found() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "file not found")
}

fn io_err_permission_denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "permission denied")
}

/// When bytes accepted by a test file's `poll_write` become visible to readers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WriteCompletion {
    /// Written bytes are visible as soon as `poll_write` accepts them.
    #[default]
    Immediate,
    /// Written bytes are visible once the file is flushed or synced.
    ///
    /// This mirrors `tokio::fs::File`, which accepts a write before the bytes reach the file and
    /// only guarantees they have landed once a flush or `sync_all` completes.
    OnFlush,
    /// Written bytes stay queued until [`TestFilesystem::complete_queued_writes`] lands them.
    ///
    /// Like `tokio::fs::File` with a write in flight, `poll_write` and `poll_flush` return
    /// `Pending` while bytes are queued. Landing them wakes the waiting task without polling it,
    /// so a test can observe the file between a write landing and the writer resuming.
    Manual,
}

struct FileInner {
    buf: Option<Vec<u8>>,
    /// Bytes accepted by `poll_write` that readers cannot see until the write completes.
    staged: Vec<u8>,
    write_completion: WriteCompletion,
    /// The task waiting for a queued write to complete, when `write_completion` is `Manual`.
    write_waker: Option<Waker>,
    fail_flush: bool,
}

impl FileInner {
    fn consume_buf(&mut self) -> Vec<u8> {
        self.buf.take().expect("tried to consume buf, but empty")
    }

    fn return_buf(&mut self, buf: Vec<u8>) {
        let previous = self.buf.replace(buf);
        assert!(previous.is_none());
    }

    /// Makes deferred writes visible to readers, as completing a queued write does.
    fn land_staged(&mut self) {
        if !self.staged.is_empty() {
            self.buf
                .as_mut()
                .expect("file buf consumed")
                .append(&mut self.staged);
        }
    }

    /// Returns whether a manually completed write is still queued, registering `cx` to be woken
    /// when it lands.
    fn write_in_flight(&mut self, cx: &Context<'_>) -> bool {
        let in_flight = self.write_completion == WriteCompletion::Manual && !self.staged.is_empty();
        if in_flight {
            self.write_waker = Some(cx.waker().clone());
        }
        in_flight
    }

    /// Lands a manually completed write and wakes its waiting task, returning whether one was
    /// queued.
    fn complete_queued_write(&mut self) -> bool {
        let queued = !self.staged.is_empty();
        self.land_staged();
        if let Some(waker) = self.write_waker.take() {
            waker.wake();
        }
        queued
    }
}

impl Default for FileInner {
    fn default() -> Self {
        Self {
            buf: Some(Vec::new()),
            staged: Vec::new(),
            write_completion: WriteCompletion::default(),
            write_waker: None,
            fail_flush: false,
        }
    }
}

impl fmt::Debug for FileInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buf_debug = match &self.buf {
            None => String::from("(none)"),
            Some(buf) => format!("({} bytes)", buf.len()),
        };

        f.debug_struct("FileInner")
            .field("buf", &buf_debug)
            .field("staged", &self.staged.len())
            .field("write_completion", &self.write_completion)
            .field("write_waker", &self.write_waker.is_some())
            .field("fail_flush", &self.fail_flush)
            .finish()
    }
}

#[derive(Clone)]
pub struct TestFile {
    inner: Arc<Mutex<FileInner>>,
    is_writable: bool,
    read_pos: usize,
}

impl TestFile {
    fn with_write_completion(write_completion: WriteCompletion) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FileInner {
                write_completion,
                ..FileInner::default()
            })),
            is_writable: false,
            read_pos: 0,
        }
    }

    fn set_readable(&mut self) {
        self.is_writable = false;
    }

    fn set_writable(&mut self) {
        self.is_writable = true;
    }

    fn as_mmap(&self) -> TestMmap {
        let inner = Arc::clone(&self.inner);
        inner.into()
    }
}

impl fmt::Debug for TestFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("TestFile")
            .field("data", &inner)
            .field("writable", &self.is_writable)
            .field("read_pos", &self.read_pos)
            .finish()
    }
}

pub struct TestMmap {
    inner: Arc<Mutex<FileInner>>,
    buf: Option<Vec<u8>>,
}

impl From<Arc<Mutex<FileInner>>> for TestMmap {
    fn from(inner: Arc<Mutex<FileInner>>) -> Self {
        let buf = {
            let mut guard = inner.lock().expect("poisoned");
            guard.consume_buf()
        };

        Self {
            inner,
            buf: Some(buf),
        }
    }
}

impl Drop for TestMmap {
    fn drop(&mut self) {
        let buf = self.buf.take().expect("buf must exist");
        let mut inner = self.inner.lock().expect("poisoned");
        inner.return_buf(buf);
    }
}

impl AsRef<[u8]> for TestMmap {
    fn as_ref(&self) -> &[u8] {
        self.buf.as_ref().expect("mmap buf consumed").as_slice()
    }
}

impl ReadableMemoryMap for TestMmap {}

impl WritableMemoryMap for TestMmap {
    fn flush(&self) -> io::Result<()> {
        if self.inner.lock().expect("poisoned").fail_flush {
            Err(io::Error::other("injected checkpoint failure"))
        } else {
            Ok(())
        }
    }
}

impl AsyncRead for TestFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let new_read_pos = {
            let mut inner = self.inner.lock().expect("poisoned");
            let src = inner.buf.as_mut().expect("file buf consumed");

            let cap = buf.remaining();
            let pos = self.read_pos;
            let available = src.len() - pos;
            let n = cmp::min(cap, available);

            let to = pos + n;
            buf.put_slice(&src[pos..to]);
            to
        };

        self.read_pos = new_read_pos;

        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for TestFile {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.is_writable {
            return Err(io_err_permission_denied()).into();
        }

        let mut inner = self.inner.lock().expect("poisoned");
        if inner.write_in_flight(cx) {
            return Poll::Pending;
        }
        if inner.write_completion == WriteCompletion::Immediate {
            let dst = inner.buf.as_mut().expect("file buf consumed");
            dst.extend_from_slice(buf);
        } else {
            inner.staged.extend_from_slice(buf);
        }

        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_writable {
            return Err(io_err_permission_denied()).into();
        }

        let mut inner = self.inner.lock().expect("poisoned");
        if inner.write_in_flight(cx) {
            return Poll::Pending;
        }
        inner.land_staged();

        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_writable {
            return Err(io_err_permission_denied()).into();
        }

        Poll::Ready(Ok(()))
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "Test files implement the async production interface"
)]
impl AsyncFile for TestFile {
    #[instrument(skip(self), level = "debug")]
    async fn metadata(&self) -> io::Result<Metadata> {
        let len = {
            let inner = self.inner.lock().expect("poisoned");
            inner.buf.as_ref().expect("file buf consumed").len()
        };

        Ok(Metadata { len: len as u64 })
    }

    async fn truncate(&self, size: u64) -> io::Result<()> {
        if !self.is_writable {
            return Err(io_err_permission_denied());
        }

        let size = usize::try_from(size)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file size out of range"))?;
        let mut inner = self.inner.lock().expect("poisoned");
        let buf = inner.buf.as_mut().expect("file buf consumed");
        if size > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot extend a file through the truncation API",
            ));
        }
        buf.truncate(size);

        Ok(())
    }

    async fn sync_all(&self) -> io::Result<()> {
        // Like `tokio::fs::File`, syncing completes any write still in flight.
        self.inner.lock().expect("poisoned").complete_queued_write();
        Ok(())
    }
}

// Inner state of the test filesystem.
#[derive(Debug, Default)]
struct FilesystemInner {
    files: HashMap<PathBuf, TestFile>,
    write_completion: WriteCompletion,
}

impl FilesystemInner {
    #[instrument(skip(self), level = "debug")]
    fn open_file_writable(&mut self, path: &Path) -> TestFile {
        let write_completion = self.write_completion;
        let file = self
            .files
            .entry(path.to_owned())
            .or_insert_with(|| TestFile::with_write_completion(write_completion));
        let mut new_file = file.clone();
        new_file.set_writable();

        new_file
    }

    #[instrument(skip(self), level = "debug")]
    fn open_file_writable_atomic(&mut self, path: &Path) -> Option<TestFile> {
        if self.files.contains_key(path) {
            None
        } else {
            let mut new_file = TestFile::with_write_completion(self.write_completion);
            new_file.set_writable();

            self.files.insert(path.to_owned(), new_file.clone());

            Some(new_file)
        }
    }

    fn open_file_readable(&mut self, path: &Path) -> Option<TestFile> {
        self.files.get(path).cloned().map(|mut f| {
            f.set_readable();
            f
        })
    }

    fn open_mmap_readable(&mut self, path: &Path) -> Option<TestMmap> {
        self.files.get(path).map(TestFile::as_mmap)
    }

    fn open_mmap_writable(&mut self, path: &Path) -> Option<TestMmap> {
        self.files.get(path).map(TestFile::as_mmap)
    }

    fn delete_file(&mut self, path: &Path) -> bool {
        self.files.remove(path).is_some()
    }

    fn list_files(&self, path: &Path) -> Vec<PathBuf> {
        self.files
            .keys()
            .filter(|file_path| file_path.parent() == Some(path))
            .cloned()
            .collect()
    }
}

/// A `Filesystem` that tracks files in memory and allows introspection from the outside.
pub struct TestFilesystem {
    inner: Arc<Mutex<FilesystemInner>>,
}

impl TestFilesystem {
    /// Sets when written bytes become visible to readers, for files that already exist and for
    /// files opened afterwards.
    pub fn set_write_completion(&self, write_completion: WriteCompletion) {
        let mut inner = self.inner.lock().expect("poisoned");
        inner.write_completion = write_completion;
        for file in inner.files.values() {
            file.inner.lock().expect("poisoned").write_completion = write_completion;
        }
    }

    /// Lands every queued write and wakes the tasks waiting on them, without polling those tasks.
    ///
    /// Returns whether any write was queued.
    pub fn complete_queued_writes(&self) -> bool {
        let inner = self.inner.lock().expect("poisoned");
        let mut completed = false;
        for file in inner.files.values() {
            completed |= file.inner.lock().expect("poisoned").complete_queued_write();
        }
        completed
    }

    pub fn set_flush_error(&self, fail: bool) {
        let inner = self.inner.lock().expect("poisoned");
        for file in inner.files.values() {
            file.inner.lock().expect("poisoned").fail_flush = fail;
        }
    }
}

impl fmt::Debug for TestFilesystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock().expect("poisoned");
        f.debug_struct("TestFilesystem")
            .field("files", &inner.files)
            .finish()
    }
}

impl Clone for TestFilesystem {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Default for TestFilesystem {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FilesystemInner::default())),
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "The test filesystem implements the async production interface"
)]
impl Filesystem for TestFilesystem {
    type File = TestFile;
    type MemoryMap = TestMmap;
    type MutableMemoryMap = TestMmap;

    async fn open_file_writable(&self, path: &Path) -> io::Result<Self::File> {
        let mut inner = self.inner.lock().expect("poisoned");
        Ok(inner.open_file_writable(path))
    }

    async fn open_file_writable_atomic(&self, path: &Path) -> io::Result<Self::File> {
        let mut inner = self.inner.lock().expect("poisoned");
        match inner.open_file_writable_atomic(path) {
            Some(file) => Ok(file),
            None => Err(io_err_already_exists()),
        }
    }

    async fn open_file_readable(&self, path: &Path) -> io::Result<Self::File> {
        let mut inner = self.inner.lock().expect("poisoned");
        match inner.open_file_readable(path) {
            Some(file) => Ok(file),
            None => Err(io_err_not_found()),
        }
    }

    async fn open_mmap_readable(&self, path: &Path) -> io::Result<Self::MemoryMap> {
        let mut inner = self.inner.lock().expect("poisoned");
        match inner.open_mmap_readable(path) {
            Some(mmap) => Ok(mmap),
            None => Err(io_err_not_found()),
        }
    }

    async fn open_mmap_writable(&self, path: &Path) -> io::Result<Self::MutableMemoryMap> {
        let mut inner = self.inner.lock().expect("poisoned");
        match inner.open_mmap_writable(path) {
            Some(mmap) => Ok(mmap),
            None => Err(io_err_not_found()),
        }
    }

    async fn truncate_file(&self, path: &Path, size: u64) -> io::Result<()> {
        let file = {
            let mut inner = self.inner.lock().expect("poisoned");
            inner.open_file_writable(path)
        };
        file.truncate(size).await?;
        file.sync_all().await
    }

    fn delete_file<'a>(
        &'a self,
        path: &'a Path,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        let mut inner = self.inner.lock().expect("poisoned");
        let result = if inner.delete_file(path) {
            Ok(())
        } else {
            Err(io_err_not_found())
        };
        ready(result)
    }

    fn list_files<'a>(
        &'a self,
        path: &'a Path,
    ) -> impl Future<Output = io::Result<Vec<PathBuf>>> + Send + 'a {
        let inner = self.inner.lock().expect("poisoned");
        ready(Ok(inner.list_files(path)))
    }

    fn supports_background_cleanup(&self) -> bool {
        false
    }
}
