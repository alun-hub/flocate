use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::Path;

use crate::index::format::{EntryRecord, IndexError, IndexFile, NO_PARENT};
use crate::output::exists_lstat;

/// Hardcoded path to the optional root-built system index.
pub const SYSTEM_DB_PATH: &str = "/var/cache/flocate/index.floc";

/// System group that may read the shared index. Creating it is the admin's opt-in to `--system`.
pub const SYSTEM_DB_GROUP: &CStr = c"flocate";

/// GIDs at or above this belong to regular user accounts (`SYS_GID_MAX` + 1).
const FIRST_REGULAR_GID: libc::gid_t = 1000;

/// Returns true if the effective UID is root (0).
#[inline]
pub fn is_running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Returns true if the binary was launched with an elevated effective GID (e.g. setgid `flocate`).
#[inline]
pub fn has_elevated_egid() -> bool {
    unsafe { libc::getegid() != libc::getgid() }
}

/// Permanently drop any elevated effective/saved GID (and UID if ever setuid) back to the
/// real caller's credentials via `setresgid(2)` / `setresuid(2)`.
pub fn drop_privileges_permanently() -> Result<(), String> {
    let rgid = unsafe { libc::getgid() };
    let egid = unsafe { libc::getegid() };
    if egid != rgid {
        let rc = unsafe { libc::setresgid(rgid, rgid, rgid) };
        if rc != 0 {
            return Err(format!(
                "failed to drop elevated group privileges: {}",
                io::Error::last_os_error()
            ));
        }
        if unsafe { libc::getegid() != rgid } {
            return Err("effective GID did not drop to real GID".to_string());
        }
    }

    let ruid = unsafe { libc::getuid() };
    let euid = unsafe { libc::geteuid() };
    if euid != ruid {
        let rc = unsafe { libc::setresuid(ruid, ruid, ruid) };
        if rc != 0 {
            return Err(format!(
                "failed to drop elevated user privileges: {}",
                io::Error::last_os_error()
            ));
        }
        if unsafe { libc::geteuid() != ruid } {
            return Err("effective UID did not drop to real UID".to_string());
        }
    }

    Ok(())
}

/// Open ONLY the hardcoded system index (`/var/cache/flocate/index.floc`) with `O_NOFOLLOW | O_CLOEXEC`,
/// then unconditionally and permanently drop elevated privileges BEFORE returning or validating.
pub fn open_system_index_and_drop() -> Result<IndexFile, IndexError> {
    struct DropGuard;
    impl Drop for DropGuard {
        fn drop(&mut self) {
            if let Err(msg) = drop_privileges_permanently() {
                eprintln!("flocate: fatal security error: {msg}");
                std::process::abort();
            }
        }
    }

    let open_res = {
        let _guard = DropGuard;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(SYSTEM_DB_PATH)
    };
    // Privileges are now permanently dropped.

    let file = match open_res {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(IndexError::NotFound(SYSTEM_DB_PATH.to_string()));
        }
        Err(e) => return Err(IndexError::Io(e)),
    };

    IndexFile::from_file(file)
}

/// Look up the GID of `name`, ignoring root's group and regular (non-system) groups: a login
/// account that happens to be called `flocate` must never gain access to the system index.
fn system_group_gid(name: &CStr) -> Option<libc::gid_t> {
    // SAFETY: the returned pointer is only read before any other group database call, and index
    // writing happens on the main thread after all scan workers have finished.
    let gid = unsafe {
        let grp = libc::getgrnam(name.as_ptr());
        if grp.is_null() {
            return None;
        }
        (*grp).gr_gid
    };
    is_shareable_gid(gid).then_some(gid)
}

fn is_shareable_gid(gid: libc::gid_t) -> bool {
    gid != 0 && gid < FIRST_REGULAR_GID
}

/// GID that should get read access to an index written to `dest`, or `None` to keep it private.
/// Only root writing the hardcoded system index shares it, and only if the group exists.
pub(crate) fn shared_index_gid(dest: &Path) -> Option<libc::gid_t> {
    if !is_running_as_root() || dest != Path::new(SYSTEM_DB_PATH) {
        return None;
    }
    system_group_gid(SYSTEM_DB_GROUP)
}

/// Give `gid` read access to the not yet published index `file` (`root:gid`, mode `0640`).
pub(crate) fn share_index_file(file: &File, gid: libc::gid_t) -> io::Result<()> {
    fchown(file, Some(0), Some(gid))?;
    file.set_permissions(Permissions::from_mode(0o640))
}

/// Let `gid` traverse the index directory (`root:gid`, mode `0750`).
pub(crate) fn share_index_dir(dir: &Path, gid: libc::gid_t) -> io::Result<()> {
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    if handle.metadata()?.uid() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not owned by root", dir.display()),
        ));
    }
    fchown(&handle, None, Some(gid))?;
    handle.set_permissions(Permissions::from_mode(0o750))
}

/// Returns true if the current unprivileged user can both read and traverse `dir_path`.
pub fn is_dir_accessible(dir_path: &[u8]) -> bool {
    let Ok(c_path) = CString::new(dir_path) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::X_OK) == 0 }
}

/// Returns true if the current unprivileged user can read and traverse `dir_path` AND every
/// ancestor directory along `dir_path` (prevents leaking names beneath `0711` execute-only dirs).
pub fn is_dir_chain_accessible_path(dir_path: &[u8]) -> bool {
    if !is_dir_accessible(dir_path) {
        return false;
    }
    // Check all ancestor prefixes (e.g. `/a`, `/a/b` for `/a/b/c`).
    let mut i = 1usize;
    while i < dir_path.len() {
        if dir_path[i] == b'/' {
            if !is_dir_accessible(&dir_path[..i]) {
                return false;
            }
        }
        i += 1;
    }
    true
}

/// For every directory in `index`, whether the current user can list it and all its ancestors.
/// Checks in parallel, for when all directories are needed at once.
pub fn visible_dirs(index: &IndexFile) -> Vec<bool> {
    use rayon::prelude::*;
    let dirs = index.dirs();
    let mut visible: Vec<bool> = dirs
        .par_iter()
        .enumerate()
        .map(|(d, rec)| {
            let is_root = rec.parent_id == NO_PARENT || rec.parent_id as usize == d;
            index.dir_path(d as u32).is_some_and(|p| {
                if is_root {
                    is_dir_chain_accessible_path(p)
                } else {
                    is_dir_accessible(p)
                }
            })
        })
        .collect();
    // Parents precede their children in the index; treat anything else as hidden.
    for (d, rec) in dirs.iter().enumerate() {
        let parent = rec.parent_id as usize;
        if rec.parent_id != NO_PARENT && parent != d {
            visible[d] = visible[d] && parent < d && visible[parent];
        }
    }
    visible
}

/// Per-search visibility cache ensuring an unprivileged user reading a shared root index
/// only sees entries whose parent directory AND every ancestor directory they can list/traverse
/// (`access(R_OK|X_OK)`), and whose path resolves via `lstat(2)` under their real credentials.
#[derive(Default)]
pub struct VisibilityChecker {
    dir_cache: HashMap<u32, bool>,
}

impl VisibilityChecker {
    pub fn is_visible(
        &mut self,
        index: &IndexFile,
        entry: &EntryRecord,
        full_path: &[u8],
    ) -> bool {
        if !self.is_dir_visible(index, entry.dir_id, 0) {
            return false;
        }
        exists_lstat(full_path)
    }

    /// Returns true if the user may list the directory containing `entry`. Cheaper than
    /// [`Self::is_visible`] since results are cached per directory, but does not check that the
    /// entry still exists.
    pub fn is_parent_visible(&mut self, index: &IndexFile, entry: &EntryRecord) -> bool {
        self.is_dir_visible(index, entry.dir_id, 0)
    }

    fn is_dir_visible(&mut self, index: &IndexFile, dir_id: u32, depth: usize) -> bool {
        if let Some(&cached) = self.dir_cache.get(&dir_id) {
            return cached;
        }
        if depth > 256 {
            return false;
        }
        let Some(rec) = index.dirs().get(dir_id as usize) else {
            return false;
        };
        let visible = if rec.parent_id != NO_PARENT && rec.parent_id != dir_id {
            self.is_dir_visible(index, rec.parent_id, depth + 1)
                && index.dir_path(dir_id).is_some_and(is_dir_accessible)
        } else {
            index
                .dir_path(dir_id)
                .is_some_and(is_dir_chain_accessible_path)
        };
        self.dir_cache.insert(dir_id, visible);
        visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn only_the_system_index_is_shared_and_only_with_system_groups() {
        assert_eq!(shared_index_gid(Path::new("/home/u/.cache/flocate/index.floc")), None);
        assert!(!is_shareable_gid(0));
        assert!(is_shareable_gid(973));
        assert!(!is_shareable_gid(1000));
        assert_eq!(system_group_gid(c"flocate-no-such-group"), None);
        assert_eq!(system_group_gid(c"root"), None);
    }

    #[test]
    fn visibility_checker_respects_directory_permissions() {
        let base = std::env::temp_dir().join(format!("flocate-vis-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let pub_dir = base.join("public");
        let priv_dir = base.join("private");
        fs::create_dir_all(&pub_dir).unwrap();
        fs::create_dir_all(&priv_dir).unwrap();
        File::create(pub_dir.join("ok.txt")).unwrap();
        File::create(priv_dir.join("secret.txt")).unwrap();

        // Check accessible directory
        assert!(is_dir_accessible(pub_dir.as_os_str().as_bytes()));

        // Restrict private dir to 0o000 (skip assertion if running as root, since root bypasses DAC)
        if !is_running_as_root() {
            fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(!is_dir_accessible(priv_dir.as_os_str().as_bytes()));
            // Restore permissions before cleanup
            fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700)).unwrap();

            // Execute-only (0o711) ancestor with readable (0o755) child must be rejected
            let exec_only_parent = base.join("exec_only");
            let child_0755 = exec_only_parent.join("hidden_child");
            fs::create_dir_all(&child_0755).unwrap();
            fs::set_permissions(&child_0755, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&exec_only_parent, fs::Permissions::from_mode(0o111)).unwrap();
            assert!(!is_dir_chain_accessible_path(child_0755.as_os_str().as_bytes()));
            fs::set_permissions(&exec_only_parent, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let _ = fs::remove_dir_all(&base);
    }
}
