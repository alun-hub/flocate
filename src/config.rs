use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::classify::{ClassifyRules, TypeFlags};

/// Version displayed in CLI output (follows single-segment minor convention).
pub const APP_VERSION: &str = "0.68";

/// Built-in default excluded filesystem types.
pub const DEFAULT_EXCLUDED_FS_TYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "pstore",
    "bpf",
    "configfs",
    "fusectl",
    "ramfs",
    "tmpfs",
    "autofs",
    "overlay",
    "squashfs",
    // Network & FUSE filesystems excluded by default
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "sshfs",
    "fuse",
];

/// Filesystems where every file typically reports executable mode bits.
pub const IGNORE_EXEC_MODE_FS_TYPES: &[&str] =
    &["vfat", "exfat", "ntfs", "ntfs3", "msdos", "fuseblk"];

/// Default Btrfs snapshot directory names to skip.
pub const DEFAULT_SNAPSHOT_DIRS: &[&str] = &[".snapshots", "@snapshots"];

/// Raw `config.toml` file structure.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub roots: Option<Vec<PathBuf>>,
    pub db_path: Option<PathBuf>,
    pub threads: Option<usize>,
    pub skip_snapshots: Option<bool>,
    #[serde(default)]
    pub exclude: ExcludeFileConfig,
    #[serde(default)]
    pub noise: NoiseFileConfig,
    #[serde(default)]
    pub types: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub web: WebFileConfig,
    #[serde(default)]
    pub editor: EditorFileConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorFileConfig {
    /// CLI editor used in TUI (default: $EDITOR, then $VISUAL, then vi).
    pub cli: Option<String>,
    /// Graphical editor used in Web UI (default: xdg-open).
    pub gui: Option<String>,
}

/// Resolved editor preferences for TUI (CLI) and Web UI (GUI).
#[derive(Clone, Debug, Default)]
pub struct EditorConfig {
    pub cli: Option<String>,
    pub gui: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFileConfig {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub open_browser: Option<bool>,
}

/// Resolved local Web UI configuration.
#[derive(Clone, Debug)]
pub struct WebConfig {
    pub enabled: bool,
    pub bind: String,
    pub port: u16,
    pub open_browser: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1".to_string(),
            port: 7878,
            open_browser: false,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludeFileConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub fs_types: Vec<String>,
    #[serde(default)]
    pub allow_fs_types: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoiseFileConfig {
    #[serde(default)]
    pub level1: Vec<String>,
    #[serde(default)]
    pub level2: Vec<String>,
    #[serde(default)]
    pub level3: Vec<String>,
    #[serde(default)]
    pub clean: Vec<String>,
}

/// Compiled exclusion rules (paths + filesystem types).
#[derive(Clone, Debug, Default)]
pub struct ExcludeRules {
    /// Absolute excluded directory path prefixes (e.g., `/mnt/archive`).
    pub excluded_abs_paths: Vec<Vec<u8>>,
    /// Excluded directory basenames anywhere in the tree (e.g., `SteamLibrary`).
    pub excluded_dir_names: HashSet<Vec<u8>>,
    /// Extra excluded filesystem types beyond defaults.
    pub extra_fs_types: HashSet<String>,
    /// Filesystem types explicitly allowed even if in defaults (e.g., `tmpfs`, `nfs`).
    pub allowed_fs_types: HashSet<String>,
}

impl ExcludeRules {
    pub fn from_file_config(cfg: &ExcludeFileConfig) -> Self {
        let mut excluded_abs_paths = Vec::new();
        let mut excluded_dir_names = HashSet::new();

        for raw in &cfg.paths {
            let expanded = expand_tilde(raw);
            let mut bytes = expanded.into_bytes();
            while bytes.len() > 1 && bytes.last() == Some(&b'/') {
                bytes.pop();
            }
            if bytes.is_empty() {
                continue;
            }
            if bytes.starts_with(b"/") {
                excluded_abs_paths.push(bytes);
            } else {
                excluded_dir_names.insert(bytes);
            }
        }
        excluded_abs_paths.sort();
        excluded_abs_paths.dedup();

        let extra_fs_types: HashSet<String> = cfg
            .fs_types
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let allowed_fs_types: HashSet<String> = cfg
            .allow_fs_types
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        Self {
            excluded_abs_paths,
            excluded_dir_names,
            extra_fs_types,
            allowed_fs_types,
        }
    }

    pub fn is_excluded_fs_type(&self, fs_type: &str) -> bool {
        if self.allowed_fs_types.contains(fs_type) {
            return false;
        }
        if fs_type.starts_with("fuse.") && self.allowed_fs_types.contains("fuse") {
            return false;
        }
        if self.extra_fs_types.contains(fs_type) {
            return true;
        }
        is_excluded_fs_type(fs_type)
    }

    pub fn is_excluded_dir(&self, dir_path: &[u8], dir_name: &[u8]) -> bool {
        if !self.excluded_dir_names.is_empty() && self.excluded_dir_names.contains(dir_name) {
            return true;
        }
        for prefix in &self.excluded_abs_paths {
            if dir_path == prefix.as_slice()
                || (dir_path.len() > prefix.len()
                    && dir_path.starts_with(prefix.as_slice())
                    && dir_path[prefix.len()] == b'/')
            {
                return true;
            }
        }
        false
    }
}

/// Runtime configuration resolved from `config.toml`, CLI flags, and built-in defaults.
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub is_root: bool,
    pub config_path: Option<PathBuf>,
    pub db_path: PathBuf,
    pub lock_path: PathBuf,
    pub roots: Vec<PathBuf>,
    pub threads: usize,
    pub skip_snapshots: bool,
    pub exclude: ExcludeRules,
    pub classify: ClassifyRules,
    pub web: WebConfig,
    pub editor: EditorConfig,
}

impl RuntimeConfig {
    /// Resolve purely from built-in defaults and explicit arguments (without reading `config.toml`).
    pub fn resolve(
        custom_db: Option<PathBuf>,
        custom_roots: Vec<PathBuf>,
        threads: Option<usize>,
    ) -> Self {
        Self::from_file_config(
            None,
            FileConfig::default(),
            custom_db,
            custom_roots,
            threads,
        )
        .expect("empty FileConfig is always valid")
    }

    /// Load `config.toml` (from `--config` or default location) and merge with CLI overrides.
    pub fn load(
        explicit_config: Option<PathBuf>,
        custom_db: Option<PathBuf>,
        custom_roots: Vec<PathBuf>,
        threads: Option<usize>,
    ) -> Result<Self, String> {
        let is_root = unsafe { libc::geteuid() == 0 };

        let (loaded_path, file_cfg) = if let Some(path) = explicit_config {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("Failed to read config file {}: {e}", path.display()))?;
            let parsed: FileConfig = toml::from_str(&content)
                .map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))?;
            (Some(path), parsed)
        } else {
            let default_cfg_path = default_config_path(is_root);
            if default_cfg_path.exists() {
                let content = fs::read_to_string(&default_cfg_path).map_err(|e| {
                    format!(
                        "Failed to read config file {}: {e}",
                        default_cfg_path.display()
                    )
                })?;
                let parsed: FileConfig = toml::from_str(&content)
                    .map_err(|e| format!("Invalid TOML in {}: {e}", default_cfg_path.display()))?;
                (Some(default_cfg_path), parsed)
            } else {
                (None, FileConfig::default())
            }
        };

        Self::from_file_config(loaded_path, file_cfg, custom_db, custom_roots, threads)
    }

    pub fn from_file_config(
        config_path: Option<PathBuf>,
        file_cfg: FileConfig,
        custom_db: Option<PathBuf>,
        custom_roots: Vec<PathBuf>,
        threads: Option<usize>,
    ) -> Result<Self, String> {
        let is_root = unsafe { libc::geteuid() == 0 };

        let db_path = custom_db
            .or_else(|| file_cfg.db_path.map(expand_tilde_path))
            .unwrap_or_else(|| default_db_path(is_root));
        let lock_path = lock_path_for(&db_path);

        let roots = if !custom_roots.is_empty() {
            custom_roots.into_iter().map(expand_tilde_path).collect()
        } else if let Some(cfg_roots) = file_cfg.roots {
            if cfg_roots.is_empty() {
                default_roots(is_root)
            } else {
                cfg_roots.into_iter().map(expand_tilde_path).collect()
            }
        } else {
            default_roots(is_root)
        };

        let threads = threads
            .or(file_cfg.threads)
            .unwrap_or_else(default_thread_count)
            .max(1);

        let skip_snapshots = file_cfg.skip_snapshots.unwrap_or(true);
        let exclude = ExcludeRules::from_file_config(&file_cfg.exclude);
        let classify = compile_classify_rules(&file_cfg.noise, &file_cfg.types)?;
        let web = WebConfig {
            enabled: file_cfg.web.enabled.unwrap_or(false),
            bind: file_cfg
                .web
                .bind
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_string()),
            port: file_cfg.web.port.unwrap_or(7878),
            open_browser: file_cfg.web.open_browser.unwrap_or(false),
        };

        let editor = EditorConfig {
            cli: file_cfg.editor.cli.filter(|s| !s.trim().is_empty()),
            gui: file_cfg.editor.gui.filter(|s| !s.trim().is_empty()),
        };

        Ok(Self {
            is_root,
            config_path,
            db_path,
            lock_path,
            roots,
            threads,
            skip_snapshots,
            exclude,
            classify,
            web,
            editor,
        })
    }

    /// Deterministic 64-bit FNV-1a hash of roots + classification, noise & exclusion rules.
    /// If this hash differs from an existing index header, `--update` automatically runs a full scan.
    pub fn rules_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        fn mix(h: &mut u64, bytes: &[u8]) {
            for &b in bytes {
                *h ^= b as u64;
                *h = h.wrapping_mul(0x100000001b3);
            }
            *h ^= 0xff;
            *h = h.wrapping_mul(0x100000001b3);
        }

        mix(&mut h, b"flocate-rules-v2");
        mix(
            &mut h,
            if self.skip_snapshots {
                b"snap:1"
            } else {
                b"snap:0"
            },
        );

        for fs in DEFAULT_EXCLUDED_FS_TYPES {
            mix(&mut h, fs.as_bytes());
        }

        let mut extra_fs: Vec<&str> = self
            .exclude
            .extra_fs_types
            .iter()
            .map(String::as_str)
            .collect();
        extra_fs.sort_unstable();
        mix(&mut h, b"extra_fs:");
        for fs in extra_fs {
            mix(&mut h, fs.as_bytes());
        }

        let mut allow_fs: Vec<&str> = self
            .exclude
            .allowed_fs_types
            .iter()
            .map(String::as_str)
            .collect();
        allow_fs.sort_unstable();
        mix(&mut h, b"allow_fs:");
        for fs in allow_fs {
            mix(&mut h, fs.as_bytes());
        }

        mix(&mut h, b"ex_abs:");
        for p in &self.exclude.excluded_abs_paths {
            mix(&mut h, p);
        }

        let mut ex_names: Vec<&[u8]> = self
            .exclude
            .excluded_dir_names
            .iter()
            .map(Vec::as_slice)
            .collect();
        ex_names.sort_unstable();
        mix(&mut h, b"ex_name:");
        for n in ex_names {
            mix(&mut h, n);
        }

        mix(&mut h, b"noise:");
        let mut noise_entries: Vec<(&[u8], u8)> = self
            .classify
            .custom_noise
            .iter()
            .map(|(k, &v)| (k.as_slice(), v))
            .collect();
        noise_entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in noise_entries {
            mix(&mut h, k);
            mix(&mut h, &[v]);
        }

        mix(&mut h, b"types:");
        let mut type_entries: Vec<(&[u8], u16)> = self
            .classify
            .custom_exts
            .iter()
            .map(|(k, v)| (k.as_slice(), v.bits()))
            .collect();
        type_entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (k, v) in type_entries {
            mix(&mut h, k);
            mix(&mut h, &v.to_le_bytes());
        }

        mix(&mut h, b"roots:");
        let mut norm_roots: Vec<Vec<u8>> = self
            .roots
            .iter()
            .map(|r| {
                let resolved = fs::canonicalize(r).unwrap_or_else(|_| r.clone());
                resolved.as_os_str().as_bytes().to_vec()
            })
            .collect();
        norm_roots.sort();
        norm_roots.dedup();
        for root in norm_roots {
            mix(&mut h, &root);
        }

        h
    }
}

fn compile_classify_rules(
    noise: &NoiseFileConfig,
    types: &BTreeMap<String, Vec<String>>,
) -> Result<ClassifyRules, String> {
    let mut custom_noise: HashMap<Vec<u8>, u8> = HashMap::new();
    for name in &noise.level1 {
        if !name.is_empty() {
            custom_noise.insert(name.as_bytes().to_vec(), 1);
        }
    }
    for name in &noise.level2 {
        if !name.is_empty() {
            custom_noise.insert(name.as_bytes().to_vec(), 2);
        }
    }
    for name in &noise.level3 {
        if !name.is_empty() {
            custom_noise.insert(name.as_bytes().to_vec(), 3);
        }
    }
    for name in &noise.clean {
        if !name.is_empty() {
            custom_noise.insert(name.as_bytes().to_vec(), 0);
        }
    }

    let mut custom_exts: HashMap<Vec<u8>, TypeFlags> = HashMap::new();
    for (type_name, exts) in types {
        let tf = TypeFlags::from_name(type_name).ok_or_else(|| {
            format!(
                "Unknown file type '{type_name}' in [types] in config.toml. Available: {}",
                TypeFlags::all_type_names().join(", ")
            )
        })?;
        for ext in exts {
            let trimmed = ext.trim().trim_start_matches('.');
            if !trimmed.is_empty() {
                let lc = trimmed.to_ascii_lowercase().into_bytes();
                custom_exts
                    .entry(lc)
                    .and_modify(|existing| *existing = existing.union(tf))
                    .or_insert(tf);
            }
        }
    }

    Ok(ClassifyRules {
        custom_noise,
        custom_exts,
    })
}

pub fn default_config_path(is_root: bool) -> PathBuf {
    if is_root {
        return PathBuf::from("/etc/flocate/config.toml");
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("flocate").join("config.toml");
        }
    }
    if let Some(home) = env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("flocate")
                .join("config.toml");
        }
    }
    PathBuf::from("/etc/flocate/config.toml")
}

pub fn default_db_path(is_root: bool) -> PathBuf {
    if is_root {
        return PathBuf::from("/var/cache/flocate/index.floc");
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("flocate").join("index.floc");
        }
    }
    if let Some(home) = env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".cache")
                .join("flocate")
                .join("index.floc");
        }
    }
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        if !runtime.is_empty() {
            return PathBuf::from(runtime).join("flocate").join("index.floc");
        }
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/flocate-{uid}/index.floc"))
}

pub fn default_roots(is_root: bool) -> Vec<PathBuf> {
    if is_root {
        return vec![PathBuf::from("/")];
    }
    if let Some(home) = env::var_os("HOME") {
        if !home.is_empty() {
            return vec![PathBuf::from(home)];
        }
    }
    vec![PathBuf::from(".")]
}

pub fn lock_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn expand_tilde(raw: &str) -> String {
    if raw == "~" || raw.starts_with("~/") {
        if let Some(home) = env::var_os("HOME") {
            let home_str = home.to_string_lossy();
            if raw == "~" {
                return home_str.into_owned();
            }
            return format!("{home_str}{}", &raw[1..]);
        }
    }
    raw.to_string()
}

fn expand_tilde_path(p: PathBuf) -> PathBuf {
    match p.to_str() {
        Some(s) if s == "~" || s.starts_with("~/") => PathBuf::from(expand_tilde(s)),
        _ => p,
    }
}

fn default_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 16))
        .unwrap_or(4)
}

pub fn is_excluded_fs_type(fs_type: &str) -> bool {
    if DEFAULT_EXCLUDED_FS_TYPES.contains(&fs_type) {
        return true;
    }
    fs_type.starts_with("fuse.")
}

pub fn is_ignore_exec_mode_fs_type(fs_type: &str) -> bool {
    IGNORE_EXEC_MODE_FS_TYPES.contains(&fs_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_config_and_updates_rules_hash() {
        let toml_a = r#"
roots = ["/tmp"]
threads = 4
skip_snapshots = true

[exclude]
paths = ["/tmp/ignored", "SteamLibrary"]
fs_types = ["iso9660"]
allow_fs_types = ["tmpfs"]

[noise]
level3 = ["my_noisy_dir"]
clean = ["build"]

[types]
conf = ["hcl", ".nix"]
code = ["astro"]
"#;
        let parsed_a: FileConfig = toml::from_str(toml_a).unwrap();
        let cfg_a = RuntimeConfig::from_file_config(None, parsed_a, None, vec![], None).unwrap();

        assert_eq!(cfg_a.threads, 4);
        assert!(cfg_a.exclude.is_excluded_dir(b"/tmp/ignored/sub", b"sub"));
        assert!(
            cfg_a
                .exclude
                .is_excluded_dir(b"/home/u/SteamLibrary", b"SteamLibrary")
        );
        assert!(!cfg_a.exclude.is_excluded_fs_type("tmpfs"));
        assert!(cfg_a.exclude.is_excluded_fs_type("iso9660"));
        assert_eq!(cfg_a.classify.custom_noise.get(&b"build"[..]), Some(&0));
        assert_eq!(
            cfg_a.classify.custom_noise.get(&b"my_noisy_dir"[..]),
            Some(&3)
        );
        assert_eq!(
            cfg_a.classify.custom_exts.get(&b"nix"[..]),
            Some(&TypeFlags::CONF)
        );

        // Changing a single rule MUST change rules_hash!
        let toml_b = toml_a.replace("astro", "gleam");
        let parsed_b: FileConfig = toml::from_str(&toml_b).unwrap();
        let cfg_b = RuntimeConfig::from_file_config(None, parsed_b, None, vec![], None).unwrap();
        assert_ne!(cfg_a.rules_hash(), cfg_b.rules_hash());
    }

    #[test]
    fn rejects_unknown_type_in_config() {
        let bad = r#"
[types]
nonexistent = ["foo"]
"#;
        let parsed: FileConfig = toml::from_str(bad).unwrap();
        assert!(RuntimeConfig::from_file_config(None, parsed, None, vec![], None).is_err());
    }
}
