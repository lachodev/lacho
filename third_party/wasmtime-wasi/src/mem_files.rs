//! lacho: files that live in memory.
//!
//! An embedder names a fixed set of files; a guest that opens, reads, writes,
//! renames or deletes one of them by that name (in any directory) works on
//! bytes kept here, and the call never reaches the disk. The embedder reads
//! and writes the same bytes from its side.
//!
//! This is for files a guest and its host pass messages through. Such a
//! file is written, read once and deleted for every message; on a disk each
//! of those steps can wait for the disk, however small the message.
//!
//! A file's descriptor is its place in the set, counted from [`FD_BASE`], so
//! a descriptor a guest kept open means the same file after the guest's
//! memory was saved and brought back in another process.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// The descriptor of the first file of the set. WASI hands out the lowest
/// free number for the files it opens; they never reach this far.
pub const FD_BASE: u32 = 0x3f00_0000;

#[derive(Default)]
struct File {
    /// `None`: there is no such file now.
    bytes: Option<Vec<u8>>,
    /// Where the open descriptor reads and writes next.
    pos: u64,
    append: bool,
}

/// The set, shared between the guest's WASI context and the embedder.
#[derive(Clone)]
pub struct MemFiles {
    names: Arc<HashMap<String, usize>>,
    files: Arc<Mutex<Vec<File>>>,
}

/// Why an open failed.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    NotFound,
    Exists,
}

impl MemFiles {
    /// A set of the files called `names`, none of which exists yet.
    pub fn new(names: impl IntoIterator<Item = String>) -> Self {
        let names: HashMap<String, usize> = names.into_iter().enumerate().map(|(i, name)| (name, i)).collect();
        let files = (0..names.len()).map(|_| File::default()).collect();
        Self { names: Arc::new(names), files: Arc::new(Mutex::new(files)) }
    }

    fn files(&self) -> MutexGuard<'_, Vec<File>> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The file `path` names, by its last component.
    pub fn by_path(&self, path: &str) -> Option<usize> {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.names.get(name).copied()
    }

    /// The file descriptor `fd` stands for.
    pub fn by_fd(&self, fd: u32) -> Option<usize> {
        let i = fd.checked_sub(FD_BASE)? as usize;
        (i < self.names.len()).then_some(i)
    }

    /// Open file `i`; returns its descriptor.
    pub fn open(&self, i: usize, create: bool, exclusive: bool, truncate: bool, append: bool) -> Result<u32, OpenError> {
        let mut files = self.files();
        let file = &mut files[i];
        match &mut file.bytes {
            Some(_) if create && exclusive => return Err(OpenError::Exists),
            Some(bytes) if truncate => bytes.clear(),
            Some(_) => {}
            None if create => file.bytes = Some(Vec::new()),
            None => return Err(OpenError::NotFound),
        }
        file.pos = 0;
        file.append = append;
        Ok(FD_BASE + i as u32)
    }

    /// Up to `len` bytes from the descriptor's position, which moves on.
    pub fn read(&self, i: usize, len: usize) -> Vec<u8> {
        let mut files = self.files();
        let file = &mut files[i];
        let out = slice_at(file.bytes.as_deref().unwrap_or_default(), file.pos, len).to_vec();
        file.pos += out.len() as u64;
        out
    }

    /// Up to `len` bytes from `offset`.
    pub fn read_at(&self, i: usize, offset: u64, len: usize) -> Vec<u8> {
        slice_at(self.files()[i].bytes.as_deref().unwrap_or_default(), offset, len).to_vec()
    }

    /// Write at the descriptor's position (the end, for one opened to
    /// append), which moves on. A file written through a descriptor kept
    /// from before it was deleted, or from another process, is made anew.
    pub fn write(&self, i: usize, bytes: &[u8]) {
        let mut files = self.files();
        let file = &mut files[i];
        let data = file.bytes.get_or_insert_with(Vec::new);
        let at = if file.append { data.len() as u64 } else { file.pos };
        put_at(data, at, bytes);
        file.pos = at + bytes.len() as u64;
    }

    /// Write at `offset`; the descriptor's position stays.
    pub fn write_at(&self, i: usize, offset: u64, bytes: &[u8]) {
        put_at(self.files()[i].bytes.get_or_insert_with(Vec::new), offset, bytes);
    }

    /// Move the descriptor's position: `whence` 0 from the start, 1 from
    /// where it is, 2 from the end. `None` when that is before the start.
    pub fn seek(&self, i: usize, whence: u8, offset: i64) -> Option<u64> {
        let mut files = self.files();
        let file = &mut files[i];
        let from = match whence {
            0 => 0,
            1 => file.pos,
            2 => file.bytes.as_ref().map_or(0, |b| b.len() as u64),
            _ => return None,
        };
        file.pos = from.checked_add_signed(offset)?;
        Some(file.pos)
    }

    pub fn tell(&self, i: usize) -> u64 {
        self.files()[i].pos
    }

    /// The size of file `i`; `None` when there is no such file now.
    pub fn size(&self, i: usize) -> Option<u64> {
        self.files()[i].bytes.as_ref().map(|b| b.len() as u64)
    }

    /// The descriptor of file `i` was opened to append.
    pub fn appends(&self, i: usize) -> bool {
        self.files()[i].append
    }

    /// Give file `from` the name of file `to`, replacing it. `false` when
    /// there is no file `from`.
    pub fn rename(&self, from: usize, to: usize) -> bool {
        let mut files = self.files();
        let Some(bytes) = files[from].bytes.take() else {
            return false;
        };
        if from != to {
            files[to].pos = 0;
        }
        files[to].bytes = Some(bytes);
        true
    }

    /// Delete file `i`. `false` when there was none.
    pub fn remove(&self, i: usize) -> bool {
        self.files()[i].bytes.take().is_some()
    }

    /// From the embedder: file `i` is now `bytes`.
    pub fn put(&self, i: usize, bytes: Vec<u8>) {
        let mut files = self.files();
        files[i].bytes = Some(bytes);
        files[i].pos = 0;
    }

    /// From the embedder: take file `i` away, with what is in it.
    pub fn take(&self, i: usize) -> Option<Vec<u8>> {
        self.files()[i].bytes.take()
    }
}

fn slice_at(bytes: &[u8], offset: u64, len: usize) -> &[u8] {
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(bytes.len());
    &bytes[start..start + len.min(bytes.len() - start)]
}

/// `bytes` into `data` at `offset`; a gap before it reads as zeros.
fn put_at(data: &mut Vec<u8>, offset: u64, bytes: &[u8]) {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let Some(end) = start.checked_add(bytes.len()) else { return };
    if data.len() < end {
        data.resize(end, 0);
    }
    data[start..end].copy_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set() -> MemFiles {
        MemFiles::new(["a.in".to_string(), "a.out".to_string()])
    }

    #[test]
    fn a_file_is_found_by_the_last_part_of_its_path_and_by_its_descriptor() {
        let files = set();
        assert_eq!(files.by_path("a.in"), Some(0));
        assert_eq!(files.by_path("/tmp/base/a.out"), Some(1));
        assert_eq!(files.by_path("a.in.bak"), None);
        assert_eq!(files.by_fd(FD_BASE + 1), Some(1));
        assert_eq!(files.by_fd(FD_BASE + 2), None);
        assert_eq!(files.by_fd(3), None);
    }

    #[test]
    fn what_is_written_is_read_back_and_gone_once_deleted() {
        let files = set();
        assert_eq!(files.open(0, false, false, false, false), Err(OpenError::NotFound));
        let fd = files.open(0, true, false, true, false).unwrap();
        assert_eq!(fd, FD_BASE);
        files.write(0, b"hello ");
        files.write(0, b"world");
        assert_eq!(files.size(0), Some(11));
        assert_eq!(files.seek(0, 2, 0), Some(11));
        assert_eq!(files.seek(0, 0, 0), Some(0));
        assert_eq!(files.read(0, 5), b"hello");
        assert_eq!(files.read(0, 100), b" world");
        assert_eq!(files.read(0, 100), b"");
        assert_eq!(files.read_at(0, 6, 3), b"wor");
        assert_eq!(files.open(0, true, true, false, false), Err(OpenError::Exists));
        assert!(files.remove(0));
        assert!(!files.remove(0));
        assert_eq!(files.size(0), None);
    }

    #[test]
    fn a_rename_replaces_the_other_file_and_the_embedder_takes_it() {
        let files = set();
        files.put(1, b"old".to_vec());
        files.open(0, true, false, true, false).unwrap();
        files.write(0, b"reply");
        assert!(files.rename(0, 1));
        assert!(!files.rename(0, 1), "the first name is gone");
        assert_eq!(files.take(1).as_deref(), Some(&b"reply"[..]));
        assert_eq!(files.take(1), None);
    }

    #[test]
    fn a_descriptor_kept_after_the_file_went_writes_a_new_one() {
        let files = set();
        files.open(0, true, false, true, false).unwrap();
        files.write(0, b"one");
        assert!(files.rename(0, 1));
        // The guest still holds the descriptor, as after a wake in another
        // process: the file starts again.
        files.seek(0, 0, 0);
        files.write(0, b"two");
        assert_eq!(files.take(0).as_deref(), Some(&b"two"[..]));
    }

    #[test]
    fn appending_writes_at_the_end() {
        let files = set();
        files.put(0, b"ab".to_vec());
        files.open(0, false, false, false, true).unwrap();
        files.write(0, b"cd");
        assert_eq!(files.take(0).as_deref(), Some(&b"abcd"[..]));
    }
}
