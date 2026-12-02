//! `tokio::fs` over `std::fs`.
//!
//! Tokio runs each `std::fs` call on its blocking pool. Here the call runs in
//! place: the app's files are the host's, and std's reads and writes already
//! wait on the host while this thread polls the other tasks. Whole-file
//! `read` and `write` go to the host directly.

use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use lacho_platform_host::HostBytes;
use tokio_real::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

pub use std::fs::{FileType, Metadata, Permissions};

pub async fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref().to_string_lossy().into_owned();
    let id = match lacho_platform_host::file_io(1, path.as_bytes(), 0, &[], 8 * 1024 * 1024) {
        Ok((3, id, _)) => id,
        Ok((0, _, bytes)) => return Ok(bytes),
        // The host says only that it failed; std says why (not found, a
        // directory, a file larger than one host read).
        _ => return std::fs::read(path),
    };
    std::future::poll_fn(|cx| {
        crate::park::register(cx.waker());
        match lacho_platform_host::io_poll(id) {
            Ok(HostBytes::Ready(bytes)) => Poll::Ready(Ok(bytes)),
            Ok(HostBytes::Pending(_)) => Poll::Pending,
            Err(()) => Poll::Ready(Err(io::Error::other("file read failed"))),
        }
    })
    .await
}

pub async fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let path = path.as_ref().to_string_lossy().into_owned();
    let contents = contents.as_ref();
    let id = match lacho_platform_host::file_io(2, path.as_bytes(), 0, contents, 0) {
        Ok((3, id, _)) => id,
        Ok((0, _, _)) => return Ok(()),
        _ => return std::fs::write(path, contents),
    };
    std::future::poll_fn(|cx| {
        crate::park::register(cx.waker());
        match lacho_platform_host::io_poll(id) {
            Ok(HostBytes::Ready(_)) => Poll::Ready(Ok(())),
            Ok(HostBytes::Pending(_)) => Poll::Pending,
            Err(()) => Poll::Ready(Err(io::Error::other("file write failed"))),
        }
    })
    .await
}

pub async fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path).await?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub async fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    std::fs::metadata(path)
}

pub async fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    std::fs::symlink_metadata(path)
}

pub async fn try_exists(path: impl AsRef<Path>) -> io::Result<bool> {
    path.as_ref().try_exists()
}

pub async fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

pub async fn create_dir(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::create_dir(path)
}

pub async fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

pub async fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::remove_file(path)
}

pub async fn remove_dir(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::remove_dir(path)
}

pub async fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    std::fs::remove_dir_all(path)
}

pub async fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    std::fs::rename(from, to)
}

pub async fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    std::fs::copy(from, to)
}

pub async fn hard_link(original: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    std::fs::hard_link(original, link)
}

pub async fn read_link(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    std::fs::read_link(path)
}

pub async fn set_permissions(path: impl AsRef<Path>, perm: Permissions) -> io::Result<()> {
    std::fs::set_permissions(path, perm)
}

pub async fn read_dir(path: impl AsRef<Path>) -> io::Result<ReadDir> {
    Ok(ReadDir(Some(std::fs::read_dir(path)?)))
}

/// What `read_dir` gives. sqlx turns on `tokio-stream/fs`, which polls it.
#[derive(Debug)]
pub struct ReadDir(Option<std::fs::ReadDir>);

impl ReadDir {
    pub async fn next_entry(&mut self) -> io::Result<Option<DirEntry>> {
        std::future::poll_fn(|cx| self.poll_next_entry(cx)).await
    }

    pub fn poll_next_entry(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<Option<DirEntry>>> {
        let next = self.0.as_mut().and_then(Iterator::next);
        Poll::Ready(match next {
            Some(Ok(entry)) => Ok(Some(DirEntry(entry))),
            Some(Err(e)) => Err(e),
            None => {
                self.0 = None;
                Ok(None)
            }
        })
    }
}

#[derive(Debug)]
pub struct DirEntry(std::fs::DirEntry);

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.0.path()
    }

    pub fn file_name(&self) -> OsString {
        self.0.file_name()
    }

    pub async fn metadata(&self) -> io::Result<Metadata> {
        self.0.metadata()
    }

    pub async fn file_type(&self) -> io::Result<FileType> {
        self.0.file_type()
    }
}

#[derive(Debug)]
pub struct DirBuilder(std::fs::DirBuilder);

impl Default for DirBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DirBuilder {
    pub fn new() -> Self {
        DirBuilder(std::fs::DirBuilder::new())
    }

    pub fn recursive(&mut self, recursive: bool) -> &mut Self {
        self.0.recursive(recursive);
        self
    }

    pub async fn create(&self, path: impl AsRef<Path>) -> io::Result<()> {
        self.0.create(path)
    }
}

#[derive(Clone, Debug)]
pub struct OpenOptions(std::fs::OpenOptions);

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenOptions {
    pub fn new() -> Self {
        OpenOptions(std::fs::OpenOptions::new())
    }

    pub fn read(&mut self, read: bool) -> &mut Self {
        self.0.read(read);
        self
    }

    pub fn write(&mut self, write: bool) -> &mut Self {
        self.0.write(write);
        self
    }

    pub fn append(&mut self, append: bool) -> &mut Self {
        self.0.append(append);
        self
    }

    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.0.truncate(truncate);
        self
    }

    pub fn create(&mut self, create: bool) -> &mut Self {
        self.0.create(create);
        self
    }

    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.0.create_new(create_new);
        self
    }

    pub async fn open(&self, path: impl AsRef<Path>) -> io::Result<File> {
        self.0.open(path).map(File::from_std)
    }

    pub fn as_inner_mut(&mut self) -> &mut std::fs::OpenOptions {
        &mut self.0
    }
}

impl From<std::fs::OpenOptions> for OpenOptions {
    fn from(options: std::fs::OpenOptions) -> Self {
        OpenOptions(options)
    }
}

/// An open file. Each read, write and seek is the `std::fs::File` call, made
/// when polled.
#[derive(Debug)]
pub struct File {
    std: std::fs::File,
    // A seek started with `start_seek`, answered by `poll_complete`.
    seek: Option<io::Result<u64>>,
}

impl File {
    pub async fn open(path: impl AsRef<Path>) -> io::Result<File> {
        std::fs::File::open(path).map(File::from_std)
    }

    pub async fn create(path: impl AsRef<Path>) -> io::Result<File> {
        std::fs::File::create(path).map(File::from_std)
    }

    pub async fn create_new(path: impl AsRef<Path>) -> io::Result<File> {
        std::fs::File::create_new(path).map(File::from_std)
    }

    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }

    pub fn from_std(std: std::fs::File) -> File {
        File { std, seek: None }
    }

    pub async fn into_std(self) -> std::fs::File {
        self.std
    }

    pub fn try_into_std(self) -> Result<std::fs::File, Self> {
        Ok(self.std)
    }

    pub async fn metadata(&self) -> io::Result<Metadata> {
        self.std.metadata()
    }

    pub async fn sync_all(&self) -> io::Result<()> {
        self.std.sync_all()
    }

    pub async fn sync_data(&self) -> io::Result<()> {
        self.std.sync_data()
    }

    pub async fn set_len(&self, size: u64) -> io::Result<()> {
        self.std.set_len(size)
    }

    pub async fn set_permissions(&self, perm: Permissions) -> io::Result<()> {
        self.std.set_permissions(perm)
    }

    pub async fn try_clone(&self) -> io::Result<File> {
        self.std.try_clone().map(File::from_std)
    }

    pub fn set_max_buf_size(&mut self, _max_buf_size: usize) {}
}

impl From<std::fs::File> for File {
    fn from(std: std::fs::File) -> Self {
        File::from_std(std)
    }
}

impl AsyncRead for File {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let n = this.std.read(buf.initialize_unfilled())?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for File {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(self.get_mut().std.write(buf))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.get_mut().std.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.get_mut().std.flush())
    }
}

impl AsyncSeek for File {
    fn start_seek(self: Pin<&mut Self>, position: SeekFrom) -> io::Result<()> {
        let this = self.get_mut();
        this.seek = Some(this.std.seek(position));
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        let this = self.get_mut();
        Poll::Ready(match this.seek.take() {
            Some(result) => result,
            None => this.std.stream_position(),
        })
    }
}
