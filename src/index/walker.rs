use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::OpenOptions;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::classify::{ClassifyRules, TypeFlags, classify_entry_with_rules, dir_noise_level_at};
use crate::config::{DEFAULT_SNAPSHOT_DIRS, ExcludeRules, RuntimeConfig};
use crate::index::format::{
    DIR_FLAG_UNCERTAIN, DISK_LINKED, IndexBuilder, IndexError, IndexFile, NO_CHILD_DIR, NO_PARENT,
    UpdateLock, timespec_to_ns,
};
use crate::index::mounts::MountFilter;

const UNCERTAIN_WINDOW_NS: i64 = 2_000_000_000; // 2 seconds

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateReason {
    Incremental,
    ForcedFull,
    NoExistingIndex,
    CorruptOrIncompatible,
    RulesChanged,
}

#[derive(Clone, Debug)]
pub struct IndexStats {
    pub dir_count: u64,
    pub entry_count: u64,
    pub skipped_dirs: u64,
    pub reused_dirs: u64,
    pub rescanned_dirs: u64,
    pub file_bytes: u64,
    pub elapsed_ms: u128,
    pub reason: UpdateReason,
}

struct StatMeta {
    dev_id: u64,
    inode: u64,
    mode: u32,
    size: u64,
    disk: u64,
    links: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl StatMeta {
    /// What identifies the file, if it has several names.
    fn link_id(&self) -> Option<(u64, u64)> {
        (self.links > 1).then_some((self.dev_id, self.inode))
    }
}

struct ScannedEntry {
    name: Vec<u8>,
    type_flags: u16,
    mtime_ns: i64,
    size: u64,
    disk: u64,
    /// Device and inode of a file with several names (hard links).
    link_id: Option<(u64, u64)>,
    is_dir: bool,
}

struct ScannedDir {
    path: Vec<u8>,
    parent_path: Option<Vec<u8>>,
    dev_id: u64,
    inode: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    noise_level: u8,
    flags: u8,
    entries: Vec<ScannedEntry>,
}

/// Zero-copy read-only lookup structure over a previous `IndexFile` for incremental updates.
struct OldIndexCache<'a> {
    index: &'a IndexFile,
    dir_by_path: HashMap<&'a [u8], usize>,
    entry_ranges: Vec<Range<usize>>,
}

impl<'a> OldIndexCache<'a> {
    fn build(index: &'a IndexFile) -> Self {
        let dirs = index.dirs();
        let entries = index.entries();

        let mut dir_by_path = HashMap::with_capacity(dirs.len());
        for d in 0..dirs.len() {
            if let Some(p) = index.dir_path(d as u32) {
                dir_by_path.insert(p, d);
            }
        }

        // Entries are sorted by dir_id; build O(1) entry slice range per dir_id.
        let mut entry_ranges = vec![0..0; dirs.len()];
        let mut idx = 0usize;
        while idx < entries.len() {
            let did = entries[idx].dir_id as usize;
            let start = idx;
            while idx < entries.len() && entries[idx].dir_id as usize == did {
                idx += 1;
            }
            if did < entry_ranges.len() {
                entry_ranges[did] = start..idx;
            }
        }

        Self {
            index,
            dir_by_path,
            entry_ranges,
        }
    }
}

struct ScanShared<'a> {
    scan_start_ns: i64,
    skip_snapshots: bool,
    mount_filter: MountFilter,
    exclude: &'a ExcludeRules,
    classify: &'a ClassifyRules,
    old_cache: Option<OldIndexCache<'a>>,
    visited: Mutex<HashSet<(u64, u64)>>,
    collected: Mutex<Vec<ScannedDir>>,
    skipped_dirs: AtomicU64,
    reused_dirs: AtomicU64,
    rescanned_dirs: AtomicU64,
}

/// Update index under exclusive `flock`: uses incremental reuse when possible unless `force_full`.
pub fn update_index(cfg: &RuntimeConfig, force_full: bool) -> Result<IndexStats, IndexError> {
    let _lock = UpdateLock::acquire(&cfg.lock_path)?;
    let started = Instant::now();

    let (old_index, reason) = if force_full {
        (None, UpdateReason::ForcedFull)
    } else {
        match IndexFile::open(&cfg.db_path) {
            Ok(existing) => {
                if existing.header().rules_hash == cfg.rules_hash() {
                    (Some(existing), UpdateReason::Incremental)
                } else {
                    (None, UpdateReason::RulesChanged)
                }
            }
            Err(IndexError::NotFound(_)) => (None, UpdateReason::NoExistingIndex),
            Err(_) => (None, UpdateReason::CorruptOrIncompatible),
        }
    };

    let (builder, skipped_dirs, reused_dirs, rescanned_dirs) =
        scan_to_builder_with_old(cfg, old_index.as_ref())?;
    let dir_count = builder.dirs.len() as u64;
    let entry_count = builder.entries.len() as u64;
    let file_bytes = builder.write_atomic(&cfg.db_path)?;

    Ok(IndexStats {
        dir_count,
        entry_count,
        skipped_dirs,
        reused_dirs,
        rescanned_dirs,
        file_bytes,
        elapsed_ms: started.elapsed().as_millis(),
        reason,
    })
}

/// Build a full index for `cfg` under exclusive `flock`, writing atomically to `cfg.db_path`.
pub fn build_full_index(cfg: &RuntimeConfig) -> Result<IndexStats, IndexError> {
    update_index(cfg, true)
}

/// Perform a full parallel scan and return a deterministic `IndexBuilder`.
pub fn scan_to_builder(cfg: &RuntimeConfig) -> Result<(IndexBuilder, u64), IndexError> {
    let (builder, skipped, _, _) = scan_to_builder_with_old(cfg, None)?;
    Ok((builder, skipped))
}

fn scan_to_builder_with_old(
    cfg: &RuntimeConfig,
    old_index: Option<&IndexFile>,
) -> Result<(IndexBuilder, u64, u64, u64), IndexError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let created_at = now.as_secs() as i64;
    let scan_start_ns = timespec_to_ns(now.as_secs() as i64, now.subsec_nanos() as i64);

    // Canonicalize/normalize roots deterministically.
    let mut norm_roots: Vec<PathBuf> = Vec::new();
    for root in &cfg.roots {
        let resolved = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if !norm_roots.contains(&resolved) {
            norm_roots.push(resolved);
        }
    }
    norm_roots.sort();

    let mount_filter = MountFilter::from_system_with_rules(&norm_roots, &cfg.exclude);
    let old_cache = old_index.map(OldIndexCache::build);

    let shared = ScanShared {
        scan_start_ns,
        skip_snapshots: cfg.skip_snapshots,
        mount_filter,
        exclude: &cfg.exclude,
        classify: &cfg.classify,
        old_cache,
        visited: Mutex::new(HashSet::new()),
        collected: Mutex::new(Vec::new()),
        skipped_dirs: AtomicU64::new(0),
        reused_dirs: AtomicU64::new(0),
        rescanned_dirs: AtomicU64::new(0),
    };

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(cfg.threads)
        .build()
        .map_err(|e| IndexError::Io(std::io::Error::other(e.to_string())))?;

    pool.scope(|s| {
        let shared_ref = &shared;
        for root in &norm_roots {
            let root_bytes = normalize_path_bytes(root.as_os_str().as_bytes());
            let meta = match stat_path(&root_bytes) {
                Some(m) if (m.mode & libc::S_IFMT) == libc::S_IFDIR => m,
                _ => {
                    shared_ref.skipped_dirs.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };

            if !shared_ref
                .visited
                .lock()
                .unwrap()
                .insert((meta.dev_id, meta.inode))
            {
                continue;
            }

            s.spawn(move |scope| {
                scan_dir_recursive(scope, root_bytes, None, meta, 0, shared_ref);
            });
        }
    });

    let skipped_dirs = shared.skipped_dirs.load(Ordering::Relaxed);
    let reused_dirs = shared.reused_dirs.load(Ordering::Relaxed);
    let rescanned_dirs = shared.rescanned_dirs.load(Ordering::Relaxed);
    let mut dirs = shared.collected.into_inner().unwrap();

    // Deterministic sort by path: any strict prefix (parent) always precedes its children.
    dirs.sort_by(|a, b| a.path.cmp(&b.path));

    let root_bytes_list: Vec<Vec<u8>> = norm_roots
        .iter()
        .map(|r| normalize_path_bytes(r.as_os_str().as_bytes()))
        .collect();

    let mut builder = IndexBuilder::new(root_bytes_list, created_at, cfg.rules_hash());

    // Pass 1: Add all DirRecords and record path -> dir_id map.
    let mut path_to_id: HashMap<Vec<u8>, u32> = HashMap::with_capacity(dirs.len());
    for d in &dirs {
        let parent_id = d
            .parent_path
            .as_ref()
            .and_then(|p| path_to_id.get(p).copied())
            .unwrap_or(NO_PARENT);

        let dir_id = builder.add_dir(
            &d.path,
            parent_id,
            d.dev_id,
            d.inode,
            d.mtime_ns,
            d.ctime_ns,
            d.noise_level,
            d.flags,
        )?;
        path_to_id.insert(d.path.clone(), dir_id);
    }

    // Pass 2: Add all EntryRecords sorted per dir_id and deterministically by name.
    let mut child_path_buf = Vec::with_capacity(256);
    let mut link_numbers: HashMap<(u64, u64), u32> = HashMap::new();
    for (idx, mut d) in dirs.into_iter().enumerate() {
        let dir_id = idx as u32;
        d.entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in d.entries {
            let child_dir_id = if entry.is_dir {
                join_path_into(&d.path, &entry.name, &mut child_path_buf);
                path_to_id
                    .get(&child_path_buf)
                    .copied()
                    .unwrap_or(NO_CHILD_DIR)
            } else if let Some(id) = entry.link_id {
                let next = link_numbers.len() as u32;
                *link_numbers.entry(id).or_insert(next)
            } else {
                NO_CHILD_DIR
            };
            builder.add_entry_on_disk(
                dir_id,
                child_dir_id,
                &entry.name,
                entry.type_flags,
                entry.mtime_ns,
                entry.size,
                entry.disk
                    | if entry.link_id.is_some() {
                        DISK_LINKED
                    } else {
                        0
                    },
            )?;
        }
    }

    Ok((builder, skipped_dirs, reused_dirs, rescanned_dirs))
}

fn scan_dir_recursive<'scope, 'a: 'scope>(
    scope: &rayon::Scope<'scope>,
    dir_path: Vec<u8>,
    parent_path: Option<Vec<u8>>,
    dir_meta: StatMeta,
    noise_level: u8,
    shared: &'a ScanShared<'a>,
) {
    let is_uncertain_now = dir_meta.mtime_ns
        >= shared.scan_start_ns.saturating_sub(UNCERTAIN_WINDOW_NS)
        || dir_meta.ctime_ns >= shared.scan_start_ns.saturating_sub(UNCERTAIN_WINDOW_NS);

    // Incremental fast-path: if directory metadata matches cached DirRecord and neither old nor
    // current timestamps are UNCERTAIN, reuse the cached names without calling readdir. The
    // files and subdirectories are still checked, since changes in them do not show in this directory.
    if !is_uncertain_now {
        if let Some(ref cache) = shared.old_cache {
            if let Some(&old_idx) = cache.dir_by_path.get(dir_path.as_slice()) {
                let old_dir = &cache.index.dirs()[old_idx];
                let unchanged = old_dir.dev_id == dir_meta.dev_id
                    && old_dir.inode == dir_meta.inode
                    && old_dir.mtime_ns == dir_meta.mtime_ns
                    && old_dir.ctime_ns == dir_meta.ctime_ns
                    && old_dir.noise_level == noise_level
                    && (old_dir.flags & DIR_FLAG_UNCERTAIN) == 0;

                if unchanged {
                    reuse_cached_dir(
                        scope,
                        dir_path,
                        parent_path,
                        dir_meta,
                        noise_level,
                        cache,
                        old_idx,
                        shared,
                    );
                    return;
                }
            }
        }
    }

    rescan_dir_from_fs(
        scope,
        dir_path,
        parent_path,
        dir_meta,
        noise_level,
        is_uncertain_now,
        shared,
    );
}

#[allow(clippy::too_many_arguments)]
fn reuse_cached_dir<'scope, 'a: 'scope>(
    scope: &rayon::Scope<'scope>,
    dir_path: Vec<u8>,
    parent_path: Option<Vec<u8>>,
    dir_meta: StatMeta,
    noise_level: u8,
    cache: &'a OldIndexCache<'a>,
    old_idx: usize,
    shared: &'a ScanShared<'a>,
) {
    let range = cache.entry_ranges[old_idx].clone();
    let old_entries = &cache.index.entries()[range];

    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(OsStr::from_bytes(&dir_path))
        .ok();
    let ignore_exec = shared.mount_filter.ignores_exec_mode(&dir_path);

    let mut entries = Vec::with_capacity(old_entries.len());
    let mut subdirs: Vec<(Vec<u8>, StatMeta, u8)> = Vec::new();

    for old_e in old_entries {
        let Some(name) = cache.index.entry_name(old_e) else {
            continue;
        };
        let is_dir = TypeFlags(old_e.type_flags).contains(TypeFlags::DIR);

        if is_dir {
            let mut child_path = Vec::with_capacity(dir_path.len() + 1 + name.len());
            join_path_into(&dir_path, name, &mut child_path);

            if (shared.skip_snapshots && is_snapshot_dir(name))
                || shared.mount_filter.is_excluded_mount(&child_path)
                || shared.exclude.is_excluded_dir(&child_path, name)
            {
                continue;
            }

            // Always stat every known subdirectory (changes deeper down don't update parent mtime).
            let mut mtime_ns = old_e.mtime_ns;
            let mut size = old_e.size;
            let mut disk = old_e.disk;
            if let Some(child_meta) = stat_path(&child_path) {
                if (child_meta.mode & libc::S_IFMT) == libc::S_IFDIR {
                    mtime_ns = child_meta.mtime_ns;
                    size = child_meta.size;
                    disk = child_meta.disk;
                    let child_noise = dir_noise_level_at(&child_path, noise_level, shared.classify);
                    if shared
                        .visited
                        .lock()
                        .unwrap()
                        .insert((child_meta.dev_id, child_meta.inode))
                    {
                        subdirs.push((child_path, child_meta, child_noise));
                    }
                }
            }

            entries.push(ScannedEntry {
                name: name.to_vec(),
                type_flags: old_e.type_flags,
                mtime_ns,
                size,
                disk,
                link_id: None,
                is_dir: true,
            });
        } else {
            // Writing to a file, or making it executable, does not change its directory.
            let meta = dir_fd
                .as_ref()
                .and_then(|fd| stat_at_fd(fd.as_raw_fd(), &CString::new(name).ok()?));
            let (type_flags, mtime_ns, size, disk) = match &meta {
                Some(m) => {
                    let is_symlink = (m.mode & libc::S_IFMT) == libc::S_IFLNK;
                    let flags = classify_entry_with_rules(
                        &dir_path,
                        name,
                        m.mode,
                        false,
                        is_symlink,
                        ignore_exec,
                        Some(shared.classify),
                    );
                    (flags.bits(), m.mtime_ns, m.size, m.disk)
                }
                None => (
                    old_e.type_flags,
                    old_e.mtime_ns,
                    old_e.size,
                    old_e.disk_bytes(),
                ),
            };
            entries.push(ScannedEntry {
                name: name.to_vec(),
                type_flags,
                mtime_ns,
                size,
                disk,
                link_id: meta.as_ref().and_then(StatMeta::link_id),
                is_dir: false,
            });
        }
    }

    shared.reused_dirs.fetch_add(1, Ordering::Relaxed);
    let parent_for_children = dir_path.clone();

    shared.collected.lock().unwrap().push(ScannedDir {
        path: dir_path,
        parent_path,
        dev_id: dir_meta.dev_id,
        inode: dir_meta.inode,
        mtime_ns: dir_meta.mtime_ns,
        ctime_ns: dir_meta.ctime_ns,
        noise_level,
        flags: 0,
        entries,
    });

    for (child_path, child_meta, child_noise) in subdirs {
        let parent_clone = parent_for_children.clone();
        scope.spawn(move |s| {
            scan_dir_recursive(
                s,
                child_path,
                Some(parent_clone),
                child_meta,
                child_noise,
                shared,
            );
        });
    }
}

fn rescan_dir_from_fs<'scope, 'a: 'scope>(
    scope: &rayon::Scope<'scope>,
    dir_path: Vec<u8>,
    parent_path: Option<Vec<u8>>,
    dir_meta: StatMeta,
    noise_level: u8,
    is_uncertain_now: bool,
    shared: &'a ScanShared<'a>,
) {
    let c_path = match CString::new(dir_path.as_slice()) {
        Ok(c) => c,
        Err(_) => {
            shared.skipped_dirs.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };

    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        shared.skipped_dirs.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let dir_ptr = unsafe { libc::fdopendir(fd) };
    if dir_ptr.is_null() {
        unsafe { libc::close(fd) };
        shared.skipped_dirs.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let dir_fd = unsafe { libc::dirfd(dir_ptr) };
    let ignore_exec = shared.mount_filter.ignores_exec_mode(&dir_path);

    let mut entries = Vec::new();
    let mut subdirs: Vec<(Vec<u8>, StatMeta, u8)> = Vec::new();

    loop {
        let dent = unsafe { libc::readdir(dir_ptr) };
        if dent.is_null() {
            break;
        }
        let name_cstr = unsafe { CStr::from_ptr((*dent).d_name.as_ptr()) };
        let name = name_cstr.to_bytes();
        if name == b"." || name == b".." || name.is_empty() {
            continue;
        }

        let d_type = unsafe { (*dent).d_type };
        let meta = match stat_at_fd(dir_fd, name_cstr) {
            Some(m) => m,
            None => continue,
        };

        let is_dir = if d_type == libc::DT_DIR {
            true
        } else if d_type == libc::DT_UNKNOWN {
            (meta.mode & libc::S_IFMT) == libc::S_IFDIR
        } else {
            false
        };

        let is_symlink = if d_type == libc::DT_LNK {
            true
        } else if d_type == libc::DT_UNKNOWN {
            (meta.mode & libc::S_IFMT) == libc::S_IFLNK
        } else {
            false
        };

        if is_dir {
            if shared.skip_snapshots && is_snapshot_dir(name) {
                continue;
            }
            let mut child_path = Vec::with_capacity(dir_path.len() + 1 + name.len());
            join_path_into(&dir_path, name, &mut child_path);

            if shared.mount_filter.is_excluded_mount(&child_path)
                || shared.exclude.is_excluded_dir(&child_path, name)
            {
                continue;
            }

            let child_noise = dir_noise_level_at(&child_path, noise_level, shared.classify);

            entries.push(ScannedEntry {
                name: name.to_vec(),
                type_flags: TypeFlags::DIR.bits(),
                mtime_ns: meta.mtime_ns,
                size: meta.size,
                disk: meta.disk,
                link_id: None,
                is_dir: true,
            });

            if shared
                .visited
                .lock()
                .unwrap()
                .insert((meta.dev_id, meta.inode))
            {
                subdirs.push((child_path, meta, child_noise));
            }
        } else {
            let flags = classify_entry_with_rules(
                &dir_path,
                name,
                meta.mode,
                false,
                is_symlink,
                ignore_exec,
                Some(shared.classify),
            );
            entries.push(ScannedEntry {
                name: name.to_vec(),
                type_flags: flags.bits(),
                mtime_ns: meta.mtime_ns,
                size: meta.size,
                disk: meta.disk,
                link_id: meta.link_id(),
                is_dir: false,
            });
        }
    }

    unsafe {
        libc::closedir(dir_ptr);
    }

    let flags = if is_uncertain_now {
        DIR_FLAG_UNCERTAIN
    } else {
        0
    };

    shared.rescanned_dirs.fetch_add(1, Ordering::Relaxed);
    let parent_for_children = dir_path.clone();

    shared.collected.lock().unwrap().push(ScannedDir {
        path: dir_path,
        parent_path,
        dev_id: dir_meta.dev_id,
        inode: dir_meta.inode,
        mtime_ns: dir_meta.mtime_ns,
        ctime_ns: dir_meta.ctime_ns,
        noise_level,
        flags,
        entries,
    });

    for (child_path, child_meta, child_noise) in subdirs {
        let parent_clone = parent_for_children.clone();
        scope.spawn(move |s| {
            scan_dir_recursive(
                s,
                child_path,
                Some(parent_clone),
                child_meta,
                child_noise,
                shared,
            );
        });
    }
}

fn stat_path(path: &[u8]) -> Option<StatMeta> {
    let c_path = CString::new(path).ok()?;
    stat_at_fd(libc::AT_FDCWD, &c_path)
}

fn stat_at_fd(dir_fd: libc::c_int, name: &CStr) -> Option<StatMeta> {
    #[cfg(target_env = "gnu")]
    {
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        let flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC;
        let mask = libc::STATX_TYPE
            | libc::STATX_MODE
            | libc::STATX_INO
            | libc::STATX_SIZE
            | libc::STATX_BLOCKS
            | libc::STATX_NLINK
            | libc::STATX_MTIME
            | libc::STATX_CTIME;

        let rc = unsafe { libc::statx(dir_fd, name.as_ptr(), flags, mask, &mut stx) };
        if rc == 0 {
            let dev_id = libc::makedev(stx.stx_dev_major, stx.stx_dev_minor) as u64;
            return Some(StatMeta {
                dev_id,
                inode: stx.stx_ino,
                mode: stx.stx_mode as u32,
                size: stx.stx_size,
                disk: stx.stx_blocks.saturating_mul(512),
                links: u64::from(stx.stx_nlink),
                mtime_ns: timespec_to_ns(stx.stx_mtime.tv_sec, stx.stx_mtime.tv_nsec as i64),
                ctime_ns: timespec_to_ns(stx.stx_ctime.tv_sec, stx.stx_ctime.tv_nsec as i64),
            });
        }

        // Fall back to fstatat only if statx itself is unavailable (e.g., restricted seccomp profile).
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOSYS) && err.raw_os_error() != Some(libc::EPERM) {
            return None;
        }
    }

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc2 = unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc2 == 0 {
        return Some(StatMeta {
            dev_id: st.st_dev as u64,
            inode: st.st_ino as u64,
            mode: st.st_mode as u32,
            size: st.st_size.max(0) as u64,
            disk: (st.st_blocks.max(0) as u64).saturating_mul(512),
            links: st.st_nlink as u64,
            mtime_ns: timespec_to_ns(st.st_mtime as i64, st.st_mtime_nsec as i64),
            ctime_ns: timespec_to_ns(st.st_ctime as i64, st.st_ctime_nsec as i64),
        });
    }

    None
}

fn is_snapshot_dir(name: &[u8]) -> bool {
    DEFAULT_SNAPSHOT_DIRS.iter().any(|&s| s.as_bytes() == name)
}

fn normalize_path_bytes(path: &[u8]) -> Vec<u8> {
    let mut b = path.to_vec();
    while b.len() > 1 && b.last() == Some(&b'/') {
        b.pop();
    }
    if b.is_empty() {
        b.push(b'/');
    }
    b
}

#[inline]
fn join_path_into(dir: &[u8], name: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(dir);
    if dir != b"/" && !dir.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
}
