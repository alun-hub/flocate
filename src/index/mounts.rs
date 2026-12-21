use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config::{ExcludeRules, is_ignore_exec_mode_fs_type};

/// Parsed entry from `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub dev_major: u32,
    pub dev_minor: u32,
    pub fs_root: Vec<u8>,
    pub mount_point: Vec<u8>,
    pub fs_type: String,
    /// What is mounted, e.g. `/dev/sda1`.
    pub source: Vec<u8>,
}

impl MountEntry {
    pub fn dev_id(&self) -> u64 {
        libc::makedev(self.dev_major, self.dev_minor) as u64
    }
}

/// Precomputed mount-filtering table used during parallel directory traversal.
#[derive(Clone, Debug, Default)]
pub struct MountFilter {
    /// Mount points that should be skipped entirely (pseudo-FS, excluded FS, duplicate bind-mounts).
    pub excluded_mounts: HashSet<Vec<u8>>,
    /// Mount points where `mode & 0o111` should be ignored (vfat, exfat, ntfs).
    pub ignore_exec_mounts: Vec<Vec<u8>>,
}

impl MountFilter {
    /// Load mount info from `/proc/self/mountinfo` using default exclusion rules.
    pub fn from_system(roots: &[PathBuf]) -> Self {
        Self::from_system_with_rules(roots, &ExcludeRules::default())
    }

    /// Load mount info from `/proc/self/mountinfo` using custom exclusion rules from `config.toml`.
    pub fn from_system_with_rules(roots: &[PathBuf], exclude: &ExcludeRules) -> Self {
        match fs::read("/proc/self/mountinfo") {
            Ok(data) => Self::from_mountinfo_bytes_with_rules(&data, roots, exclude),
            Err(_) => Self::default(),
        }
    }

    pub fn from_mountinfo_bytes(data: &[u8], roots: &[PathBuf]) -> Self {
        Self::from_mountinfo_bytes_with_rules(data, roots, &ExcludeRules::default())
    }

    pub fn from_mountinfo_bytes_with_rules(
        data: &[u8],
        roots: &[PathBuf],
        exclude: &ExcludeRules,
    ) -> Self {
        let entries = parse_mountinfo(data);
        build_mount_filter(&entries, roots, exclude)
    }

    /// Returns true if `dir_path` is an excluded mount point.
    #[inline]
    pub fn is_excluded_mount(&self, dir_path: &[u8]) -> bool {
        self.excluded_mounts.contains(dir_path)
    }

    /// Returns true if `dir_path` resides under a mount that ignores executable bits.
    #[inline]
    pub fn ignores_exec_mode(&self, dir_path: &[u8]) -> bool {
        self.ignore_exec_mounts
            .iter()
            .any(|mp| path_is_under(dir_path, mp))
    }
}

/// Parse `/proc/self/mountinfo` content into `MountEntry` items.
///
/// Format per line:
/// `mount_id parent_id major:minor root mount_point mount_options [optional...] - fs_type mount_source super_options`
pub fn parse_mountinfo(data: &[u8]) -> Vec<MountEntry> {
    let mut result = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(entry) = parse_mountinfo_line(line) {
            result.push(entry);
        }
    }
    result
}

fn parse_mountinfo_line(line: &[u8]) -> Option<MountEntry> {
    let fields: Vec<&[u8]> = line
        .split(|&b| b == b' ')
        .filter(|f| !f.is_empty())
        .collect();
    if fields.len() < 9 {
        return None;
    }

    let (dev_major, dev_minor) = parse_major_minor(fields[2])?;
    let fs_root = unescape_mount_path(fields[3]);
    let mount_point = unescape_mount_path(fields[4]);

    // Find the `-` separator between optional fields and fs_type.
    let sep_idx = fields.iter().position(|&f| f == b"-")?;
    let fs_type_bytes = *fields.get(sep_idx + 1)?;
    let fs_type = String::from_utf8_lossy(fs_type_bytes).into_owned();

    Some(MountEntry {
        dev_major,
        dev_minor,
        fs_root,
        mount_point,
        fs_type,
        source: fields
            .get(sep_idx + 2)
            .map(|f| unescape_mount_path(f))
            .unwrap_or_default(),
    })
}

fn parse_major_minor(field: &[u8]) -> Option<(u32, u32)> {
    let colon = field.iter().position(|&b| b == b':')?;
    let major = std::str::from_utf8(&field[..colon])
        .ok()?
        .parse::<u32>()
        .ok()?;
    let minor = std::str::from_utf8(&field[colon + 1..])
        .ok()?
        .parse::<u32>()
        .ok()?;
    Some((major, minor))
}

/// Unescapes kernel octal escapes in mountinfo paths (e.g., `\040` -> space, `\011` -> tab).
pub fn unescape_mount_path(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'\\' && i + 3 < input.len() {
            let d1 = input[i + 1];
            let d2 = input[i + 2];
            let d3 = input[i + 3];
            if (b'0'..=b'3').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
                && (b'0'..=b'7').contains(&d3)
            {
                let val = ((d1 - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    // Strip trailing slash except for "/" itself.
    while out.len() > 1 && out.last() == Some(&b'/') {
        out.pop();
    }
    out
}

fn build_mount_filter(
    entries: &[MountEntry],
    roots: &[PathBuf],
    exclude: &ExcludeRules,
) -> MountFilter {
    // Normalize root paths to raw bytes without trailing slash.
    let norm_roots: Vec<Vec<u8>> = roots.iter().map(|r| normalize_root_bytes(r)).collect();

    // Determine which mount points host a chosen root (longest matching mount_point wins).
    // Those host mounts are NEVER excluded, even if their fs_type is e.g. tmpfs or overlay.
    let mut protected_mounts: HashSet<Vec<u8>> = HashSet::new();
    for root in &norm_roots {
        if let Some(best) = entries
            .iter()
            .filter(|m| path_is_under(root, &m.mount_point))
            .max_by_key(|m| m.mount_point.len())
        {
            protected_mounts.insert(best.mount_point.clone());
        }
    }

    let mut excluded_mounts: HashSet<Vec<u8>> = HashSet::new();
    let mut ignore_exec_mounts: Vec<Vec<u8>> = Vec::new();

    // Collapse stacked mounts on the same mount_point: later entries in `/proc/self/mountinfo`
    // shadow earlier ones (e.g., a real ext4/vfat/nfs mount layered over a systemd `autofs` mount).
    let mut active_by_mp: HashMap<&[u8], &MountEntry> = HashMap::with_capacity(entries.len());
    for entry in entries {
        active_by_mp.insert(entry.mount_point.as_slice(), entry);
    }

    // Group non-excluded active mounts by (dev_id, fs_root) to deterministically deduplicate bind mounts.
    let mut by_dev_root: HashMap<(u64, Vec<u8>), Vec<Vec<u8>>> = HashMap::new();

    for entry in active_by_mp.into_values() {
        if is_ignore_exec_mode_fs_type(&entry.fs_type) {
            ignore_exec_mounts.push(entry.mount_point.clone());
        }

        let is_protected = protected_mounts.contains(&entry.mount_point);
        if !is_protected && exclude.is_excluded_fs_type(&entry.fs_type) {
            excluded_mounts.insert(entry.mount_point.clone());
            continue;
        }

        by_dev_root
            .entry((entry.dev_id(), entry.fs_root.clone()))
            .or_default()
            .push(entry.mount_point.clone());
    }

    // For each (dev_id, fs_root) with multiple mount points, deterministically keep the
    // canonical one (shortest path, then lexicographically first) and exclude the rest,
    // unless a duplicate is explicitly protected as a chosen root's host mount.
    for mut mount_points in by_dev_root.into_values() {
        if mount_points.len() <= 1 {
            continue;
        }
        mount_points.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        mount_points.dedup();
        if mount_points.len() <= 1 {
            continue;
        }

        // Keep mount_points[0]; exclude the rest unless protected.
        for dup in mount_points.into_iter().skip(1) {
            if !protected_mounts.contains(&dup) {
                excluded_mounts.insert(dup);
            }
        }
    }

    MountFilter {
        excluded_mounts,
        ignore_exec_mounts,
    }
}

fn normalize_root_bytes(path: &Path) -> Vec<u8> {
    let mut b = path.as_os_str().as_bytes().to_vec();
    while b.len() > 1 && b.last() == Some(&b'/') {
        b.pop();
    }
    b
}

fn path_is_under(path: &[u8], mount_point: &[u8]) -> bool {
    if mount_point == b"/" {
        return path.starts_with(b"/");
    }
    if path == mount_point {
        return true;
    }
    path.len() > mount_point.len()
        && path.starts_with(mount_point)
        && path[mount_point.len()] == b'/'
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MOUNTINFO: &[u8] = b"\
22 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:5 - proc proc rw\n\
23 1 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:6 - sysfs sysfs rw\n\
24 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
25 24 0:25 / /run rw,nosuid,nodev shared:2 - tmpfs tmpfs rw\n\
26 24 0:30 / /mnt/auto rw - autofs systemd-1 rw\n\
27 24 259:2 /var/lib/data /var/lib/data rw - ext4 /dev/nvme0n1p2 rw\n\
28 24 259:2 /var/lib/data /mnt/bind\\040data rw - ext4 /dev/nvme0n1p2 rw\n\
29 24 8:17 / /mnt/usb rw - vfat /dev/sdb1 rw\n\
30 24 0:40 / /var/lib/docker/overlay2/abc /merged rw - overlay overlay rw\n";

    #[test]
    fn parses_octal_escapes() {
        assert_eq!(
            unescape_mount_path(b"/mnt/bind\\040data"),
            b"/mnt/bind data"
        );
        assert_eq!(unescape_mount_path(b"/"), b"/");
        assert_eq!(unescape_mount_path(b"/tmp/"), b"/tmp");
    }

    #[test]
    fn excludes_pseudo_and_dedups_bind_mounts_deterministically() {
        let filter = MountFilter::from_mountinfo_bytes(SAMPLE_MOUNTINFO, &[PathBuf::from("/")]);
        assert!(filter.is_excluded_mount(b"/proc"));
        assert!(filter.is_excluded_mount(b"/sys"));
        assert!(filter.is_excluded_mount(b"/run"));
        assert!(filter.is_excluded_mount(b"/mnt/auto"));
        assert!(!filter.is_excluded_mount(b"/"));
        // Between `/var/lib/data` (13) and `/mnt/bind data` (14), shorter wins deterministically.
        assert!(!filter.is_excluded_mount(b"/var/lib/data"));
        assert!(filter.is_excluded_mount(b"/mnt/bind data"));
        // vfat exec mode ignored
        assert!(filter.ignores_exec_mode(b"/mnt/usb/file.txt"));
        assert!(!filter.ignores_exec_mode(b"/home/user/bin"));
    }

    #[test]
    fn chosen_root_on_tmpfs_is_never_excluded() {
        let filter =
            MountFilter::from_mountinfo_bytes(SAMPLE_MOUNTINFO, &[PathBuf::from("/run/mytest")]);
        assert!(!filter.is_excluded_mount(b"/run"));
        assert!(filter.is_excluded_mount(b"/proc"));
    }

    #[test]
    fn stacked_mount_over_autofs_is_not_excluded() {
        let data = b"\
24 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
26 24 0:30 / /mnt/auto rw - autofs systemd-1 rw\n\
42 26 8:33 / /mnt/auto rw - ext4 /dev/sdc1 rw\n";
        let filter = MountFilter::from_mountinfo_bytes(data, &[PathBuf::from("/")]);
        assert!(!filter.is_excluded_mount(b"/mnt/auto"));
    }
}
