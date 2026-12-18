use std::collections::HashMap;
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;

use crate::index::format::{EntryRecord, IndexError, IndexFile};
use crate::output::exists_lstat;

/// Hardcoded path to the optional root-built system index.
pub const SYSTEM_DB_PATH: &str = "/var/cache/flocate/index.floc";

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

/// Returns true if the current unprivileged user can both read and traverse `dir_path`.
pub fn is_dir_accessible(dir_path: &[u8]) -> bool {
    let Ok(c_path) = CString::new(dir_path) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::X_OK) == 0 }
}

/// Per-search visibility cache ensuring an unprivileged user reading a shared root index
/// only sees entries whose parent directory they can list/traverse (`access(R_OK|X_OK)`)
/// and whose path resolves via `lstat(2)` under their real credentials.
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
        let dir_id = entry.dir_id;
        let dir_ok = *self.dir_cache.entry(dir_id).or_insert_with(|| {
            index
                .dir_path(dir_id)
                .is_some_and(is_dir_accessible)
        });
        if !dir_ok {
            return false;
        }
        exists_lstat(full_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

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
        }

        let _ = fs::remove_dir_all(&base);
    }
}
