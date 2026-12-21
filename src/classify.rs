use std::collections::HashMap;

/// File type bitmask stored per indexed entry (`u16`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TypeFlags(pub u16);

impl TypeFlags {
    pub const NONE: Self = Self(0);
    pub const DIR: Self = Self(1 << 0);
    pub const LINK: Self = Self(1 << 1);
    pub const BIN: Self = Self(1 << 2);
    pub const CONF: Self = Self(1 << 3);
    pub const LIB: Self = Self(1 << 4);
    pub const SCRIPT: Self = Self(1 << 5);
    pub const LOG: Self = Self(1 << 6);
    pub const CODE: Self = Self(1 << 7);
    pub const DOC: Self = Self(1 << 8);
    pub const ARCHIVE: Self = Self(1 << 9);
    pub const MEDIA: Self = Self(1 << 10);

    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "dir" | "d" | "directory" | "folder" => Some(Self::DIR),
            "link" | "l" | "symlink" => Some(Self::LINK),
            "bin" | "b" | "binary" | "exec" | "exe" => Some(Self::BIN),
            "conf" | "cfg" | "config" => Some(Self::CONF),
            "lib" | "library" => Some(Self::LIB),
            "script" | "sh" => Some(Self::SCRIPT),
            "log" => Some(Self::LOG),
            "code" | "src" => Some(Self::CODE),
            "doc" | "docs" | "text" => Some(Self::DOC),
            "archive" | "arc" | "pkg" => Some(Self::ARCHIVE),
            "media" | "img" | "video" | "audio" => Some(Self::MEDIA),
            _ => None,
        }
    }

    pub const fn all_type_names() -> &'static [&'static str] {
        &[
            "dir", "link", "bin", "conf", "lib", "script", "log", "code", "doc", "archive", "media",
        ]
    }

    /// Primary human-readable badge label for CLI/TUI display.
    pub const fn primary_badge(self) -> &'static str {
        if self.contains(Self::DIR) {
            "DIR "
        } else if self.contains(Self::CONF) {
            "CONF"
        } else if self.contains(Self::LIB) {
            "LIB "
        } else if self.contains(Self::SCRIPT) {
            "SCR "
        } else if self.contains(Self::BIN) {
            "BIN "
        } else if self.contains(Self::LOG) {
            "LOG "
        } else if self.contains(Self::CODE) {
            "CODE"
        } else if self.contains(Self::DOC) {
            "DOC "
        } else if self.contains(Self::ARCHIVE) {
            "ARC "
        } else if self.contains(Self::MEDIA) {
            "MED "
        } else if self.contains(Self::LINK) {
            "LINK"
        } else {
            "FILE"
        }
    }
}

/// Optional user-defined overrides from `config.toml` (`[noise]` and `[types]`).
#[derive(Clone, Debug, Default)]
pub struct ClassifyRules {
    /// Directory basename -> noise level (0..=3). Overrides built-in rules.
    pub custom_noise: HashMap<Vec<u8>, u8>,
    /// Lowercase ASCII extension (without leading dot) -> `TypeFlags`. Overrides built-in rules.
    pub custom_exts: HashMap<Vec<u8>, TypeFlags>,
}

/// Classify a filesystem entry using built-in default rules.
pub fn classify_entry(
    dir_path: &[u8],
    name: &[u8],
    mode: u32,
    is_dir: bool,
    is_symlink: bool,
    ignore_exec_mode: bool,
) -> TypeFlags {
    classify_entry_with_rules(
        dir_path,
        name,
        mode,
        is_dir,
        is_symlink,
        ignore_exec_mode,
        None,
    )
}

/// Classify a filesystem entry using metadata, raw filename bytes, parent directory bytes,
/// and optional custom rules from `config.toml`.
///
/// Priority:
/// 1. File type (`DIR`, `LINK`) and filename extension (custom `[types]` first, then built-in) weigh heaviest.
/// 2. Directory-based rules (`/etc`, `~/.config`, `/var/log`) apply only when the file
///    has no known extension.
/// 3. Executable bit (`mode & 0o111`) grants `BIN` for regular files unless the mount ignores
///    exec mode (vfat/exfat/ntfs) or the file has a known non-executable extension.
///    Executable scripts receive `BIN | SCRIPT`.
pub fn classify_entry_with_rules(
    dir_path: &[u8],
    name: &[u8],
    mode: u32,
    is_dir: bool,
    is_symlink: bool,
    ignore_exec_mode: bool,
    rules: Option<&ClassifyRules>,
) -> TypeFlags {
    if is_dir {
        return TypeFlags::DIR;
    }

    let mut flags = TypeFlags::NONE;
    if is_symlink {
        flags = flags.union(TypeFlags::LINK);
    }

    let ext_flag = classify_by_name(name, rules);
    if !ext_flag.is_empty() {
        flags = flags.union(ext_flag);
    } else if !is_symlink || !name.is_empty() {
        // Directory-based fallback ONLY for files without a known extension.
        if is_under_path_segment(dir_path, b"/etc") || contains_subpath(dir_path, b"/.config") {
            flags = flags.union(TypeFlags::CONF);
        } else if is_under_path_segment(dir_path, b"/var/log") {
            flags = flags.union(TypeFlags::LOG);
        }
    }

    let is_regular = !is_dir
        && !is_symlink
        && ((mode & libc::S_IFMT) == libc::S_IFREG || (mode & libc::S_IFMT) == 0);
    if is_regular && !ignore_exec_mode && (mode & 0o111) != 0 {
        let non_exec_ext = TypeFlags::CONF
            .union(TypeFlags::LIB)
            .union(TypeFlags::LOG)
            .union(TypeFlags::CODE)
            .union(TypeFlags::DOC)
            .union(TypeFlags::ARCHIVE)
            .union(TypeFlags::MEDIA);
        if !ext_flag.intersects(non_exec_ext) {
            flags = flags.union(TypeFlags::BIN);
        }
    }

    flags
}

/// Classify solely from filename / extension (case-insensitive ASCII).
fn classify_by_name(name: &[u8], rules: Option<&ClassifyRules>) -> TypeFlags {
    if is_shared_lib_name(name) {
        return TypeFlags::LIB;
    }
    if is_rotated_log_name(name) {
        return TypeFlags::LOG;
    }

    let ext = match extract_extension(name) {
        Some(e) => e,
        None => return TypeFlags::NONE,
    };

    if ext.len() > 24 {
        return TypeFlags::NONE;
    }
    let mut lower = [0u8; 24];
    for (i, &b) in ext.iter().enumerate() {
        lower[i] = b.to_ascii_lowercase();
    }
    let ext_lc = &lower[..ext.len()];

    // Check custom extensions from config.toml first.
    if let Some(r) = rules {
        if !r.custom_exts.is_empty() {
            if let Some(&tf) = r.custom_exts.get(ext_lc) {
                return tf;
            }
        }
    }

    match ext_lc {
        // CONF
        b"conf" | b"cfg" | b"ini" | b"toml" | b"yaml" | b"yml" | b"json" | b"jsonc" | b"env"
        | b"properties" | b"service" | b"timer" | b"socket" | b"target" | b"mount" | b"cnf" => {
            TypeFlags::CONF
        }

        // LIB
        b"so" | b"a" | b"rlib" | b"la" | b"dll" | b"dylib" => TypeFlags::LIB,

        // SCRIPT
        b"sh" | b"bash" | b"zsh" | b"fish" | b"ksh" | b"csh" | b"py" | b"pl" | b"rb" | b"awk"
        | b"lua" | b"ps1" => TypeFlags::SCRIPT,

        // LOG
        b"log" => TypeFlags::LOG,

        // CODE
        b"rs" | b"c" | b"h" | b"cc" | b"cpp" | b"cxx" | b"hpp" | b"hh" | b"go" | b"js" | b"mjs"
        | b"cjs" | b"ts" | b"tsx" | b"jsx" | b"java" | b"kt" | b"kts" | b"zig" | b"swift"
        | b"cs" | b"php" | b"scala" | b"ex" | b"exs" | b"erl" | b"hs" | b"ml" | b"mli" | b"nim"
        | b"v" | b"s" | b"asm" | b"sql" | b"html" | b"htm" | b"css" | b"scss" | b"less"
        | b"xml" | b"vue" | b"svelte" => TypeFlags::CODE,

        // DOC
        b"md" | b"markdown" | b"txt" | b"pdf" | b"rst" | b"org" | b"man" | b"1" | b"2" | b"3"
        | b"4" | b"5" | b"6" | b"7" | b"8" | b"docx" | b"doc" | b"odt" | b"rtf" | b"tex"
        | b"epub" | b"csv" | b"tsv" | b"xlsx" | b"ods" | b"pptx" => TypeFlags::DOC,

        // ARCHIVE
        b"tar" | b"gz" | b"tgz" | b"xz" | b"txz" | b"zst" | b"tzst" | b"bz2" | b"tbz2" | b"zip"
        | b"7z" | b"rar" | b"rpm" | b"deb" | b"apk" | b"iso" | b"img" | b"lz4" | b"cab"
        | b"jar" | b"war" | b"whl" => TypeFlags::ARCHIVE,

        // MEDIA
        b"png" | b"jpg" | b"jpeg" | b"gif" | b"webp" | b"svg" | b"bmp" | b"ico" | b"tif"
        | b"tiff" | b"avif" | b"heic" | b"mp3" | b"flac" | b"ogg" | b"opus" | b"wav" | b"m4a"
        | b"aac" | b"mp4" | b"mkv" | b"webm" | b"avi" | b"mov" | b"m4v" | b"wmv" => {
            TypeFlags::MEDIA
        }

        _ => TypeFlags::NONE,
    }
}

fn extract_extension(name: &[u8]) -> Option<&[u8]> {
    let dot = name.iter().rposition(|&b| b == b'.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some(&name[dot + 1..])
}

/// Detects versioned shared libraries such as `libssl.so.3` or `libc.so.6`.
fn is_shared_lib_name(name: &[u8]) -> bool {
    let needle = b".so.";
    if name.len() <= needle.len() + 1 {
        return false;
    }
    for i in 1..=(name.len() - needle.len()) {
        if name[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let suffix = &name[i + needle.len()..];
            if !suffix.is_empty() && suffix.iter().all(|&b| b.is_ascii_digit() || b == b'.') {
                return true;
            }
        }
    }
    false
}

/// Detects rotated logs such as `messages.log.1` or `app.log.2026-12-18`.
fn is_rotated_log_name(name: &[u8]) -> bool {
    let needle = b".log.";
    if name.len() <= needle.len() + 1 {
        return false;
    }
    for i in 1..=(name.len() - needle.len()) {
        if name[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let suffix = &name[i + needle.len()..];
            if !suffix.is_empty()
                && (suffix
                    .iter()
                    .all(|&b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'))
                    || suffix.eq_ignore_ascii_case(b"old")
                    || suffix.eq_ignore_ascii_case(b"bak"))
            {
                return true;
            }
        }
    }
    false
}

fn is_under_path_segment(dir_path: &[u8], prefix: &[u8]) -> bool {
    if dir_path == prefix {
        return true;
    }
    dir_path.len() > prefix.len() && dir_path.starts_with(prefix) && dir_path[prefix.len()] == b'/'
}

fn contains_subpath(dir_path: &[u8], needle: &[u8]) -> bool {
    if dir_path.len() < needle.len() {
        return false;
    }
    for i in 0..=(dir_path.len() - needle.len()) {
        if &dir_path[i..i + needle.len()] == needle {
            let end = i + needle.len();
            if end == dir_path.len() || dir_path[end] == b'/' {
                return true;
            }
        }
    }
    false
}

/// Compute noise level (0 = normal, 1 = mild, 2 = medium, 3 = heavy noise) using defaults.
pub fn dir_noise_level(dir_name: &[u8], parent_noise: u8) -> u8 {
    dir_noise_level_with_rules(dir_name, parent_noise, None)
}

/// Noise level of the directory at `path`, whose parent has level `parent_noise`.
///
/// Besides the name, this recognizes large trees of copies and generated files (container layers,
/// build chroots, package stores, translations), which would otherwise bury the files in use.
pub fn dir_noise_level_at(path: &[u8], parent_noise: u8, rules: &ClassifyRules) -> u8 {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    let level = dir_noise_level_with_rules(name, parent_noise, Some(rules));
    if rules.custom_noise.contains_key(name) {
        return level;
    }
    level.max(bulk_dir_noise(path))
}

fn bulk_dir_noise(path: &[u8]) -> u8 {
    match path {
        b"/var/lib/docker" | b"/var/lib/containerd" | b"/var/lib/mock" | b"/var/cache/mock" => 3,
        b"/var/lib/machines" | b"/var/lib/snapd/snap" | b"/snap" | b"/nix/store" => 2,
        b"/usr/share/locale" | b"/usr/lib/modules" | b"/lib/modules" | b"/usr/src/kernels" => 1,
        // Podman and Buildah, for root and for users. Also rootless Docker.
        _ if path.ends_with(b"/containers/storage") || path.ends_with(b"/docker/overlay2") => 3,
        _ if path.ends_with(b"/go/pkg/mod") => 3,
        _ if path.ends_with(b"/flatpak/runtime") => 2,
        _ => 0,
    }
}

/// Compute noise level with optional `[noise]` overrides from `config.toml`.
/// Inherits `parent_noise` so children of noisy directories stay deprioritized.
pub fn dir_noise_level_with_rules(
    dir_name: &[u8],
    parent_noise: u8,
    rules: Option<&ClassifyRules>,
) -> u8 {
    if let Some(r) = rules {
        if !r.custom_noise.is_empty() {
            if let Some(&custom) = r.custom_noise.get(dir_name) {
                return parent_noise.max(custom);
            }
        }
    }

    let own = match dir_name {
        b".git" | b".hg" | b".svn" | b"node_modules" | b"target" | b"__pycache__" | b".venv"
        | b"venv" | b".tox" | b".mypy_cache" | b".pytest_cache" | b".ruff_cache" | b".cargo"
        | b".npm" | b".pnpm-store" | b".yarn" | b".rustup" => 3,

        b".cache" | b"cache" | b"Cache" | b"Caches" | b"vendor" | b"dist" | b"build"
        | b"_build" | b".gradle" | b".m2" | b"Trash" | b"lost+found" => 2,

        // `.config` is intentionally NOT noisy (user configs are high-value!).
        b".config" | b".local" => 0,

        _ if dir_name.starts_with(b".") && dir_name.len() > 1 => 1,
        _ => 0,
    };

    parent_noise.max(own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_beats_directory_rule() {
        let flags = classify_entry(
            b"/usr/lib/python3",
            b"foo.py",
            0o100644,
            false,
            false,
            false,
        );
        assert!(flags.contains(TypeFlags::SCRIPT));
        assert!(!flags.contains(TypeFlags::LIB));
        assert!(!flags.contains(TypeFlags::BIN));
    }

    #[test]
    fn executable_script_gets_bin_and_script() {
        let flags = classify_entry(
            b"/usr/local/bin",
            b"deploy.sh",
            0o100755,
            false,
            false,
            false,
        );
        assert!(flags.contains(TypeFlags::BIN));
        assert!(flags.contains(TypeFlags::SCRIPT));
    }

    #[test]
    fn vfat_ignores_exec_bit() {
        let flags = classify_entry(b"/mnt/usb", b"README", 0o100755, false, false, true);
        assert!(!flags.contains(TypeFlags::BIN));
    }

    #[test]
    fn etc_extensionless_file_is_conf() {
        let flags = classify_entry(b"/etc", b"hosts", 0o100644, false, false, false);
        assert!(flags.contains(TypeFlags::CONF));
        let flags2 = classify_entry(b"/etc/profile.d", b"lang.sh", 0o100644, false, false, false);
        assert!(flags2.contains(TypeFlags::SCRIPT));
        assert!(!flags2.contains(TypeFlags::CONF));
    }

    #[test]
    fn versioned_shared_lib_detected() {
        let flags = classify_entry(b"/usr/lib64", b"libssl.so.3", 0o100755, false, false, false);
        assert!(flags.contains(TypeFlags::LIB));
        assert!(!flags.contains(TypeFlags::BIN));
    }

    #[test]
    fn symlink_with_conf_ext() {
        let flags = classify_entry(
            b"/etc/nginx/sites-enabled",
            b"default.conf",
            0o120777,
            false,
            true,
            false,
        );
        assert!(flags.contains(TypeFlags::LINK));
        assert!(flags.contains(TypeFlags::CONF));
    }

    #[test]
    fn case_insensitive_extension() {
        let flags = classify_entry(b"/home/u", b"Report.PDF", 0o100644, false, false, false);
        assert!(flags.contains(TypeFlags::DOC));
    }

    #[test]
    fn custom_rules_override_type_and_noise() {
        let mut rules = ClassifyRules::default();
        rules.custom_exts.insert(b"hcl".to_vec(), TypeFlags::CONF);
        rules.custom_noise.insert(b"build".to_vec(), 0);
        rules.custom_noise.insert(b"generated".to_vec(), 3);

        let tf = classify_entry_with_rules(
            b"/home/u/infra",
            b"main.hcl",
            0o100644,
            false,
            false,
            false,
            Some(&rules),
        );
        assert!(tf.contains(TypeFlags::CONF));
        assert_eq!(dir_noise_level_with_rules(b"build", 0, Some(&rules)), 0);
        assert_eq!(dir_noise_level_with_rules(b"generated", 0, Some(&rules)), 3);
    }

    #[test]
    fn bulk_directories_are_noisy() {
        let mut rules = ClassifyRules::default();
        let level = |path: &[u8], rules: &ClassifyRules| dir_noise_level_at(path, 0, rules);
        assert_eq!(level(b"/var/lib/containers/storage", &rules), 3);
        assert_eq!(level(b"/home/a/.local/share/containers/storage", &rules), 3);
        assert_eq!(level(b"/var/lib/mock", &rules), 3);
        assert_eq!(level(b"/var/lib/flatpak/runtime", &rules), 2);
        assert_eq!(level(b"/home/a/go/pkg/mod", &rules), 3);
        assert_eq!(level(b"/usr/share/locale", &rules), 1);
        // Only these exact places, not the same names elsewhere.
        for path in [
            &b"/home/a/storage"[..],
            b"/home/a/mock",
            b"/etc/containers",
            b"/home/a/docker",
            b"/home/a/pkg/mod",
        ] {
            assert_eq!(level(path, &rules), 0);
        }
        assert_eq!(level(b"/home/a/node_modules", &rules), 3);
        assert_eq!(dir_noise_level_at(b"/x/y", 2, &rules), 2);
        // `clean` in config.toml wins.
        rules.custom_noise.insert(b"storage".to_vec(), 0);
        assert_eq!(level(b"/var/lib/containers/storage", &rules), 0);
    }

    #[test]
    fn noise_level_inheritance_and_config_exception() {
        assert_eq!(dir_noise_level(b".config", 0), 0);
        assert_eq!(dir_noise_level(b".git", 0), 3);
        assert_eq!(dir_noise_level(b"objects", 3), 3);
        assert_eq!(dir_noise_level(b"node_modules", 0), 3);
        assert_eq!(dir_noise_level(b".hidden", 0), 1);
    }

    #[test]
    fn rotated_logs_do_not_hijack_compressed_or_code_extensions() {
        let rot1 = classify_entry(b"/var/log", b"syslog.log.1", 0o100644, false, false, false);
        assert!(rot1.contains(TypeFlags::LOG));
        let rot_date = classify_entry(
            b"/var/log",
            b"app.log.2026-12-18",
            0o100644,
            false,
            false,
            false,
        );
        assert!(rot_date.contains(TypeFlags::LOG));
        let rot_old = classify_entry(b"/var/log", b"app.log.old", 0o100644, false, false, false);
        assert!(rot_old.contains(TypeFlags::LOG));

        let gz = classify_entry(b"/var/log", b"syslog.log.gz", 0o100644, false, false, false);
        assert!(gz.contains(TypeFlags::ARCHIVE));
        assert!(!gz.contains(TypeFlags::LOG));

        let rs = classify_entry(
            b"/home/u/src",
            b"parse.log.rs",
            0o100644,
            false,
            false,
            false,
        );
        assert!(rs.contains(TypeFlags::CODE));
        assert!(!rs.contains(TypeFlags::LOG));
    }
}
