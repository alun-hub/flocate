use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::mem::size_of;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use bytemuck::{Pod, Zeroable};
use memmap2::Mmap;

use crate::security::{SYSTEM_DB_PATH, share_index_dir, share_index_file, shared_index_gid};

pub const MAGIC: [u8; 4] = *b"FLOC";
pub const FORMAT_VERSION: u32 = 2;
pub const NO_PARENT: u32 = u32::MAX;
pub const NO_CHILD_DIR: u32 = u32::MAX;
pub const DIR_FLAG_UNCERTAIN: u8 = 1 << 0;
/// Set in `EntryRecord::disk` of a file with several names (hard links).
pub const DISK_LINKED: u64 = 1 << 63;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub struct Header {
    pub magic: [u8; 4],
    pub version: u32,
    pub flags: u32,
    pub root_count: u32,
    pub created_at: i64,
    pub rules_hash: u64,
    pub file_len: u64,
    pub dir_count: u64,
    pub entry_count: u64,
    pub roots_offset: u64,
    pub roots_len: u64,
    pub dir_table_offset: u64,
    pub dir_table_len: u64,
    pub dir_arena_offset: u64,
    pub dir_arena_len: u64,
    pub entry_table_offset: u64,
    pub entry_table_len: u64,
    pub entry_arena_offset: u64,
    pub entry_arena_len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub struct DirRecord {
    pub dev_id: u64,
    pub inode: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub path_offset: u32,
    pub parent_id: u32,
    pub path_len: u16,
    pub noise_level: u8,
    pub flags: u8,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable)]
pub struct EntryRecord {
    pub mtime_ns: i64,
    pub size: u64,
    pub dir_id: u32,
    /// For a directory, its own id. For a file with [`DISK_LINKED`], a number that its names share.
    pub child_dir_id: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub type_flags: u16,
    /// Bytes allocated on the disk, and [`DISK_LINKED`]. Less than `size` in sparse files.
    pub disk: u64,
}

impl EntryRecord {
    #[inline]
    pub fn disk_bytes(&self) -> u64 {
        self.disk & !DISK_LINKED
    }

    /// The number shared by all names of the same file, if it has several.
    #[inline]
    pub fn link_number(&self) -> Option<u32> {
        (self.disk & DISK_LINKED != 0).then_some(self.child_dir_id)
    }
}

const _: () = assert!(size_of::<Header>() == 136);
const _: () = assert!(size_of::<DirRecord>() == 48);
const _: () = assert!(size_of::<EntryRecord>() == 40);

/// Saturating conversion from POSIX `(tv_sec, tv_nsec)` to `i64` nanoseconds.
#[inline]
pub fn timespec_to_ns(sec: i64, nsec: i64) -> i64 {
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

#[derive(Debug)]
pub enum IndexError {
    Io(io::Error),
    NotFound(String),
    Corrupt(String),
    UnsupportedVersion(u32),
    Overflow(String),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IndexError::Io(e) => write!(f, "I/O error: {e}"),
            IndexError::NotFound(p) if p == SYSTEM_DB_PATH => write!(
                f,
                "No system index found at {p}. Build it with `sudo flocate --update`, or see AUTOMATIC UPDATES in flocate(1)."
            ),
            IndexError::NotFound(p) => write!(
                f,
                "No index found at {p}. Run `flocate --update` first, or see AUTOMATIC UPDATES in flocate(1)."
            ),
            IndexError::Corrupt(msg) => write!(
                f,
                "Corrupt index ({msg}). Run `flocate --update --full` to rebuild it."
            ),
            IndexError::UnsupportedVersion(v) => write!(
                f,
                "The index was made by another version of flocate (format {v}, expected {FORMAT_VERSION}). Run `flocate --update`, or `sudo flocate --update` for the system index."
            ),
            IndexError::Overflow(msg) => write!(f, "Index limit exceeded: {msg}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<io::Error> for IndexError {
    fn from(err: io::Error) -> Self {
        IndexError::Io(err)
    }
}

/// In-memory builder for constructing a valid binary `index.floc`.
#[derive(Default)]
pub struct IndexBuilder {
    pub roots: Vec<Vec<u8>>,
    pub dirs: Vec<DirRecord>,
    pub dir_arena: Vec<u8>,
    pub entries: Vec<EntryRecord>,
    pub entry_arena: Vec<u8>,
    pub created_at: i64,
    pub rules_hash: u64,
}

impl IndexBuilder {
    pub fn new(roots: Vec<Vec<u8>>, created_at: i64, rules_hash: u64) -> Self {
        Self {
            roots,
            created_at,
            rules_hash,
            ..Default::default()
        }
    }

    pub fn add_dir(
        &mut self,
        path: &[u8],
        parent_id: u32,
        dev_id: u64,
        inode: u64,
        mtime_ns: i64,
        ctime_ns: i64,
        noise_level: u8,
        flags: u8,
    ) -> Result<u32, IndexError> {
        let dir_id = u32::try_from(self.dirs.len())
            .map_err(|_| IndexError::Overflow("directory count exceeds u32".into()))?;
        if dir_id == NO_PARENT {
            return Err(IndexError::Overflow(
                "directory count exceeds u32::MAX - 1".into(),
            ));
        }
        let path_len = u16::try_from(path.len())
            .map_err(|_| IndexError::Overflow("directory path exceeds u16".into()))?;
        let offset = u32::try_from(self.dir_arena.len())
            .map_err(|_| IndexError::Overflow("dir_arena exceeds u32 (4 GiB)".into()))?;
        offset
            .checked_add(path_len as u32)
            .ok_or_else(|| IndexError::Overflow("dir_arena offset + length exceeds u32".into()))?;

        self.dir_arena.extend_from_slice(path);
        self.dirs.push(DirRecord {
            dev_id,
            inode,
            mtime_ns,
            ctime_ns,
            path_offset: offset,
            parent_id,
            path_len,
            noise_level,
            flags,
            _pad: 0,
        });
        Ok(dir_id)
    }

    /// Add an entry that takes as much space on the disk as its size.
    pub fn add_entry(
        &mut self,
        dir_id: u32,
        child_dir_id: u32,
        name: &[u8],
        type_flags: u16,
        mtime_ns: i64,
        size: u64,
    ) -> Result<(), IndexError> {
        self.add_entry_on_disk(dir_id, child_dir_id, name, type_flags, mtime_ns, size, size)
    }

    /// `disk` is as in [`EntryRecord::disk`].
    pub fn add_entry_on_disk(
        &mut self,
        dir_id: u32,
        child_dir_id: u32,
        name: &[u8],
        type_flags: u16,
        mtime_ns: i64,
        size: u64,
        disk: u64,
    ) -> Result<(), IndexError> {
        let name_len = u16::try_from(name.len())
            .map_err(|_| IndexError::Overflow("filename exceeds u16".into()))?;
        let offset = u32::try_from(self.entry_arena.len())
            .map_err(|_| IndexError::Overflow("entry_arena exceeds u32 (4 GiB)".into()))?;
        offset.checked_add(name_len as u32).ok_or_else(|| {
            IndexError::Overflow("entry_arena offset + length exceeds u32".into())
        })?;

        self.entry_arena.extend_from_slice(name);
        self.entries.push(EntryRecord {
            mtime_ns,
            size,
            dir_id,
            child_dir_id,
            name_offset: offset,
            name_len,
            type_flags,
            disk,
        });
        Ok(())
    }

    /// Serialize the index into a contiguous byte buffer.
    pub fn serialize(&self) -> Result<Vec<u8>, IndexError> {
        let roots_blob = encode_roots(&self.roots)?;
        let root_count = u32::try_from(self.roots.len())
            .map_err(|_| IndexError::Overflow("too many roots".into()))?;

        let dir_table_bytes = bytemuck::cast_slice::<DirRecord, u8>(&self.dirs);
        let entry_table_bytes = bytemuck::cast_slice::<EntryRecord, u8>(&self.entries);

        let mut offset = size_of::<Header>() as u64;
        let roots_offset = align8(offset);
        let roots_len = roots_blob.len() as u64;
        offset = roots_offset + roots_len;

        let dir_table_offset = align8(offset);
        let dir_table_len = dir_table_bytes.len() as u64;
        offset = dir_table_offset + dir_table_len;

        let dir_arena_offset = align8(offset);
        let dir_arena_len = self.dir_arena.len() as u64;
        offset = dir_arena_offset + dir_arena_len;

        let entry_table_offset = align8(offset);
        let entry_table_len = entry_table_bytes.len() as u64;
        offset = entry_table_offset + entry_table_len;

        let entry_arena_offset = align8(offset);
        let entry_arena_len = self.entry_arena.len() as u64;
        let file_len = entry_arena_offset + entry_arena_len;

        let header = Header {
            magic: MAGIC,
            version: FORMAT_VERSION,
            flags: 0,
            root_count,
            created_at: self.created_at,
            rules_hash: self.rules_hash,
            file_len,
            dir_count: self.dirs.len() as u64,
            entry_count: self.entries.len() as u64,
            roots_offset,
            roots_len,
            dir_table_offset,
            dir_table_len,
            dir_arena_offset,
            dir_arena_len,
            entry_table_offset,
            entry_table_len,
            entry_arena_offset,
            entry_arena_len,
        };

        let mut buf = Vec::with_capacity(file_len as usize);
        buf.extend_from_slice(bytemuck::bytes_of(&header));
        pad_to(&mut buf, roots_offset as usize);
        buf.extend_from_slice(&roots_blob);
        pad_to(&mut buf, dir_table_offset as usize);
        buf.extend_from_slice(dir_table_bytes);
        pad_to(&mut buf, dir_arena_offset as usize);
        buf.extend_from_slice(&self.dir_arena);
        pad_to(&mut buf, entry_table_offset as usize);
        buf.extend_from_slice(entry_table_bytes);
        pad_to(&mut buf, entry_arena_offset as usize);
        buf.extend_from_slice(&self.entry_arena);

        debug_assert_eq!(buf.len() as u64, file_len);
        Ok(buf)
    }

    /// Write atomically to `dest` via a mode-`0600` temp file in the same directory,
    /// `fsync`, `rename(2)`, and parent directory `fsync`.
    ///
    /// The system index is made readable by the `flocate` group if the admin has created it, so
    /// that `--system` keeps working after every update.
    pub fn write_atomic(&self, dest: &Path) -> Result<u64, IndexError> {
        let bytes = self.serialize()?;
        let parent = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        ensure_safe_parent_dir(parent)?;
        let shared_gid = shared_index_gid(dest);

        let pid = std::process::id();
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tmp.{pid}.{seq}",
            dest.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("index.floc")
        );
        let tmp_path = parent.join(tmp_name);

        let write_res = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp_path)?;
            file.write_all(&bytes)?;
            if let Some(gid) = shared_gid {
                share_index_file(&file, gid)?;
                share_index_dir(parent, gid)?;
            }
            file.sync_all()?;
            Ok(())
        })();

        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(IndexError::Io(e));
        }

        if let Err(e) = fs::rename(&tmp_path, dest) {
            let _ = fs::remove_file(&tmp_path);
            return Err(IndexError::Io(e));
        }

        // Best-effort fsync of parent directory so rename is durable.
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }

        Ok(bytes.len() as u64)
    }
}

fn encode_roots(roots: &[Vec<u8>]) -> Result<Vec<u8>, IndexError> {
    let mut out = Vec::new();
    for root in roots {
        let len = u32::try_from(root.len())
            .map_err(|_| IndexError::Overflow("root path too long".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(root);
    }
    Ok(out)
}

#[inline]
fn align8(n: u64) -> u64 {
    (n + 7) & !7
}

#[inline]
fn pad_to(buf: &mut Vec<u8>, target: usize) {
    if buf.len() < target {
        buf.resize(target, 0);
    }
}

enum Storage {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl Storage {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Storage::Mmap(m) => m,
            Storage::Owned(v) => v,
        }
    }
}

/// Validated, zero-copy reader for `index.floc`.
pub struct IndexFile {
    storage: Storage,
    header: Header,
}

impl IndexFile {
    pub fn open(path: &Path) -> Result<Self, IndexError> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(IndexError::NotFound(path.display().to_string()));
            }
            Err(e) => return Err(IndexError::Io(e)),
        };
        Self::from_file(file)
    }

    pub fn from_file(file: File) -> Result<Self, IndexError> {
        let meta = file.metadata()?;
        if meta.len() < size_of::<Header>() as u64 {
            return Err(IndexError::Corrupt("file is smaller than header".into()));
        }

        // SAFETY: We never mutate an existing index file in place (updates use atomic rename).
        let mmap = unsafe { Mmap::map(&file)? };
        Self::from_storage(Storage::Mmap(mmap))
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, IndexError> {
        Self::from_storage(Storage::Owned(bytes))
    }

    fn from_storage(storage: Storage) -> Result<Self, IndexError> {
        let data = storage.as_bytes();
        let actual_len = data.len() as u64;

        if data.len() < size_of::<Header>() {
            return Err(IndexError::Corrupt("truncated header".into()));
        }

        // Read header safely via unaligned copy (works even for Owned Vec with arbitrary alignment).
        let mut header = Header::zeroed();
        bytemuck::bytes_of_mut(&mut header).copy_from_slice(&data[..size_of::<Header>()]);

        if header.magic != MAGIC {
            return Err(IndexError::Corrupt("invalid magic bytes".into()));
        }
        if header.version != FORMAT_VERSION {
            return Err(IndexError::UnsupportedVersion(header.version));
        }
        if header.file_len != actual_len {
            return Err(IndexError::Corrupt(format!(
                "file size mismatch (header={}, actual={})",
                header.file_len, actual_len
            )));
        }

        let header_end = size_of::<Header>() as u64;
        validate_section(
            "roots",
            header.roots_offset,
            header.roots_len,
            header_end,
            actual_len,
            false,
        )?;
        if (header.root_count as u64).saturating_mul(4) > header.roots_len {
            return Err(IndexError::Corrupt(
                "root_count exceeds roots section size".into(),
            ));
        }
        validate_section(
            "dir_table",
            header.dir_table_offset,
            header.dir_table_len,
            header_end,
            actual_len,
            true,
        )?;
        validate_section(
            "dir_arena",
            header.dir_arena_offset,
            header.dir_arena_len,
            header_end,
            actual_len,
            false,
        )?;
        validate_section(
            "entry_table",
            header.entry_table_offset,
            header.entry_table_len,
            header_end,
            actual_len,
            true,
        )?;
        validate_section(
            "entry_arena",
            header.entry_arena_offset,
            header.entry_arena_len,
            header_end,
            actual_len,
            false,
        )?;

        let expected_dir_bytes = header
            .dir_count
            .checked_mul(size_of::<DirRecord>() as u64)
            .ok_or_else(|| IndexError::Corrupt("dir_count overflow".into()))?;
        if header.dir_table_len != expected_dir_bytes {
            return Err(IndexError::Corrupt(
                "dir_table_len does not match dir_count".into(),
            ));
        }

        let expected_entry_bytes = header
            .entry_count
            .checked_mul(size_of::<EntryRecord>() as u64)
            .ok_or_else(|| IndexError::Corrupt("entry_count overflow".into()))?;
        if header.entry_table_len != expected_entry_bytes {
            return Err(IndexError::Corrupt(
                "entry_table_len does not match entry_count".into(),
            ));
        }

        // Verify pointer alignment of backing buffer for zero-copy slice casts.
        let base_ptr = data.as_ptr() as usize;
        if !(base_ptr + header.dir_table_offset as usize)
            .is_multiple_of(std::mem::align_of::<DirRecord>())
            || !(base_ptr + header.entry_table_offset as usize)
                .is_multiple_of(std::mem::align_of::<EntryRecord>())
        {
            return Err(IndexError::Corrupt("tables are not 8-byte aligned".into()));
        }

        Ok(Self { storage, header })
    }

    #[inline]
    pub fn header(&self) -> &Header {
        &self.header
    }

    #[inline]
    pub fn file_len(&self) -> u64 {
        self.header.file_len
    }

    #[inline]
    pub fn dirs(&self) -> &[DirRecord] {
        let start = self.header.dir_table_offset as usize;
        let end = start + self.header.dir_table_len as usize;
        bytemuck::cast_slice(&self.storage.as_bytes()[start..end])
    }

    #[inline]
    pub fn entries(&self) -> &[EntryRecord] {
        let start = self.header.entry_table_offset as usize;
        let end = start + self.header.entry_table_len as usize;
        bytemuck::cast_slice(&self.storage.as_bytes()[start..end])
    }

    #[inline]
    pub fn dir_arena(&self) -> &[u8] {
        let start = self.header.dir_arena_offset as usize;
        let end = start + self.header.dir_arena_len as usize;
        &self.storage.as_bytes()[start..end]
    }

    #[inline]
    pub fn entry_arena(&self) -> &[u8] {
        let start = self.header.entry_arena_offset as usize;
        let end = start + self.header.entry_arena_len as usize;
        &self.storage.as_bytes()[start..end]
    }

    /// Safely retrieve a directory's raw path bytes.
    #[inline]
    pub fn dir_path(&self, dir_id: u32) -> Option<&[u8]> {
        let rec = self.dirs().get(dir_id as usize)?;
        let start = rec.path_offset as usize;
        let end = start.checked_add(rec.path_len as usize)?;
        self.dir_arena().get(start..end)
    }

    /// Id of the directory with exactly this path. Relies on the order in which indexes are written.
    pub fn find_dir(&self, path: &[u8]) -> Option<u32> {
        let arena = self.dir_arena();
        let path_of = |rec: &DirRecord| {
            let start = rec.path_offset as usize;
            arena
                .get(start..start.saturating_add(rec.path_len as usize))
                .unwrap_or(b"")
        };
        self.dirs()
            .binary_search_by(|rec| path_of(rec).cmp(path))
            .ok()
            .map(|d| d as u32)
    }

    /// The numbers of the entries in a directory. Entries are ordered by directory.
    pub fn entries_of(&self, dir_id: u32) -> Range<usize> {
        let entries = self.entries();
        let start = entries.partition_point(|e| e.dir_id < dir_id);
        start..start + entries[start..].partition_point(|e| e.dir_id == dir_id)
    }

    /// Safely retrieve an entry's raw filename bytes.
    #[inline]
    pub fn entry_name(&self, entry: &EntryRecord) -> Option<&[u8]> {
        let start = entry.name_offset as usize;
        let end = start.checked_add(entry.name_len as usize)?;
        self.entry_arena().get(start..end)
    }

    /// Decode stored roots from the roots section.
    pub fn roots(&self) -> Vec<&[u8]> {
        let start = self.header.roots_offset as usize;
        let end = start + self.header.roots_len as usize;
        let mut slice = &self.storage.as_bytes()[start..end];
        let cap = (self.header.root_count as usize).min(slice.len() / 4);
        let mut out = Vec::with_capacity(cap);
        while slice.len() >= 4 {
            let len = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
            slice = &slice[4..];
            if slice.len() < len {
                break;
            }
            out.push(&slice[..len]);
            slice = &slice[len..];
        }
        out
    }

    /// Build the full raw path of an entry into `buf` (reusing allocation).
    pub fn full_path_into(&self, entry: &EntryRecord, buf: &mut Vec<u8>) -> Option<()> {
        let dir = self.dir_path(entry.dir_id)?;
        let name = self.entry_name(entry)?;
        buf.clear();
        buf.reserve(dir.len() + 1 + name.len());
        buf.extend_from_slice(dir);
        if dir != b"/" && !dir.ends_with(b"/") {
            buf.push(b'/');
        }
        buf.extend_from_slice(name);
        Some(())
    }
}

fn validate_section(
    name: &str,
    offset: u64,
    len: u64,
    min_offset: u64,
    file_len: u64,
    require_align8: bool,
) -> Result<(), IndexError> {
    if offset < min_offset {
        return Err(IndexError::Corrupt(format!(
            "section {name} overlaps header"
        )));
    }
    if require_align8 && !offset.is_multiple_of(8) {
        return Err(IndexError::Corrupt(format!(
            "section {name} is not 8-byte aligned"
        )));
    }
    let end = offset
        .checked_add(len)
        .ok_or_else(|| IndexError::Corrupt(format!("section {name} overflow")))?;
    if end > file_len {
        return Err(IndexError::Corrupt(format!(
            "section {name} extends past end of file"
        )));
    }
    Ok(())
}

/// Ensure `parent` exists; if it is located under world-writable `/tmp`, create it with
/// mode `0700` and verify via `lstat` that it is a real directory owned by `geteuid()` without
/// group/other permissions (blocking pre-creation and symlink hijacking in `/tmp`).
pub(crate) fn ensure_safe_parent_dir(parent: &Path) -> io::Result<()> {
    let raw = parent.as_os_str().as_bytes();
    let in_tmp = raw.starts_with(b"/tmp/");
    if in_tmp {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let meta = fs::symlink_metadata(parent)?;
        let euid = unsafe { libc::geteuid() };
        let egid = unsafe { libc::getegid() };
        let world_writable = (meta.mode() & 0o002) != 0;
        let other_group_writable = meta.gid() != egid && (meta.mode() & 0o020) != 0;
        if !meta.file_type().is_dir()
            || meta.uid() != euid
            || world_writable
            || other_group_writable
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Refusing to use temporary directory {} with unsafe ownership or writable permissions",
                    parent.display()
                ),
            ));
        }
        Ok(())
    } else {
        fs::create_dir_all(parent)
    }
}

/// Exclusive `flock` guard for serializing index updates.
pub struct UpdateLock {
    _file: File,
}

impl UpdateLock {
    pub fn acquire(lock_path: &Path) -> Result<Self, IndexError> {
        if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_safe_parent_dir(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(lock_path)?;

        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(IndexError::Io(io::Error::last_os_error()));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_including_non_utf8_names() {
        let mut builder =
            IndexBuilder::new(vec![b"/home/test".to_vec()], 1_700_000_000, 0xdeadbeef);
        let d0 = builder
            .add_dir(b"/home/test", NO_PARENT, 1, 100, 123, 123, 0, 0)
            .unwrap();
        let d1 = builder
            .add_dir(b"/home/test/sub\xffdir", d0, 1, 101, 456, 456, 1, 0)
            .unwrap();
        builder
            .add_entry(d0, d1, b"sub\xffdir", 1, 456, 4096)
            .unwrap();
        builder
            .add_entry(d1, NO_CHILD_DIR, b"weird\xfe\x80file.conf", 8, 789, 42)
            .unwrap();

        let bytes = builder.serialize().unwrap();
        let idx = IndexFile::from_bytes(bytes).unwrap();

        assert_eq!(idx.header().dir_count, 2);
        assert_eq!(idx.header().entry_count, 2);
        assert_eq!(idx.roots(), vec![&b"/home/test"[..]]);
        assert_eq!(idx.dir_path(d1).unwrap(), b"/home/test/sub\xffdir");

        let mut full = Vec::new();
        idx.full_path_into(&idx.entries()[1], &mut full).unwrap();
        assert_eq!(full, b"/home/test/sub\xffdir/weird\xfe\x80file.conf");
    }

    #[test]
    fn corrupt_and_wrong_version_rejected_cleanly() {
        // Truncated
        assert!(matches!(
            IndexFile::from_bytes(vec![0u8; 10]),
            Err(IndexError::Corrupt(_))
        ));

        // Bad magic
        let mut builder = IndexBuilder::new(vec![b"/".to_vec()], 0, 0);
        builder.add_dir(b"/", NO_PARENT, 1, 1, 0, 0, 0, 0).unwrap();
        let mut bytes = builder.serialize().unwrap();
        bytes[0] = b'X';
        assert!(matches!(
            IndexFile::from_bytes(bytes),
            Err(IndexError::Corrupt(_))
        ));

        // Unsupported version
        let mut bytes = builder.serialize().unwrap();
        bytes[4..8].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            IndexFile::from_bytes(bytes),
            Err(IndexError::UnsupportedVersion(99))
        ));

        // Truncated body (file_len mismatch)
        let mut bytes = builder.serialize().unwrap();
        bytes.pop();
        assert!(matches!(
            IndexFile::from_bytes(bytes),
            Err(IndexError::Corrupt(_))
        ));

        // Forged huge root_count must be rejected cleanly before allocation
        let mut bytes = builder.serialize().unwrap();
        bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            IndexFile::from_bytes(bytes),
            Err(IndexError::Corrupt(_))
        ));
    }

    #[test]
    fn timespec_saturates_extreme_values() {
        assert_eq!(timespec_to_ns(i64::MAX, 999_999_999), i64::MAX);
        assert_eq!(timespec_to_ns(i64::MIN, 0), i64::MIN);
        assert_eq!(timespec_to_ns(10, 5), 10_000_000_005);
    }

    #[test]
    fn rejects_world_writable_tmp_parent_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Path::new("/tmp").join(format!("flocate-unsafe-tmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_safe_parent_dir(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
