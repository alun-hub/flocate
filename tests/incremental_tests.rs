use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use flocate::classify::TypeFlags;
use flocate::config::RuntimeConfig;
use flocate::index::format::{DIR_FLAG_UNCERTAIN, IndexFile};
use flocate::index::walker::{UpdateReason, update_index};

static INC_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = INC_SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("flocate-inc-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Simple deterministic PRNG (xorshift64) so randomized tests are reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, max: usize) -> usize {
        (self.next_u64() as usize) % max
    }
}

fn write_file_mode(path: &Path, body: &[u8], mode: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = File::create(path).unwrap();
    f.write_all(body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[derive(Debug, PartialEq, Eq)]
struct DirSnapshot {
    path: Vec<u8>,
    parent_id: u32,
    dev_id: u64,
    inode: u64,
    noise_level: u8,
}

#[derive(Debug, PartialEq, Eq)]
struct EntrySnapshot {
    full_path: Vec<u8>,
    type_flags: u16,
    size: u64,
    mtime_ns: i64,
    has_child_dir: bool,
}

fn snapshot_index(idx: &IndexFile) -> (Vec<DirSnapshot>, Vec<EntrySnapshot>) {
    let dirs = idx
        .dirs()
        .iter()
        .enumerate()
        .map(|(i, d)| DirSnapshot {
            path: idx.dir_path(i as u32).unwrap().to_vec(),
            parent_id: d.parent_id,
            dev_id: d.dev_id,
            inode: d.inode,
            noise_level: d.noise_level,
        })
        .collect();

    let mut buf = Vec::new();
    let entries = idx
        .entries()
        .iter()
        .map(|e| {
            idx.full_path_into(e, &mut buf).unwrap();
            EntrySnapshot {
                full_path: buf.clone(),
                type_flags: e.type_flags,
                size: e.size,
                mtime_ns: e.mtime_ns,
                has_child_dir: e.child_dir_id != flocate::index::format::NO_CHILD_DIR
                    && e.link_number().is_none(),
            }
        })
        .collect();

    (dirs, entries)
}

#[test]
fn randomized_incremental_matches_full_and_respects_uncertain() {
    let tmp = TempDir::new("rand");
    let root = tmp.0.join("tree");
    let db_inc = tmp.0.join("inc.floc");
    let db_full = tmp.0.join("full.floc");

    // 1. Create a realistic multi-level directory tree.
    let subdirs = [
        "etc/nginx",
        "etc/systemd/system",
        "home/docs/2025",
        "home/docs/2026",
        "home/projects/alpha/src",
        "home/projects/alpha/.git/objects",
        "home/projects/beta/node_modules/pkg",
        "usr/local/bin",
        "usr/lib64",
        "var/log/app",
    ];
    for sd in &subdirs {
        fs::create_dir_all(root.join(sd)).unwrap();
    }

    let mut rng = Rng(0x5eed_cafe_1234_5678);
    let exts = ["conf", "rs", "txt", "sh", "so.1", "log", "pdf"];
    let mut tracked_files: Vec<PathBuf> = Vec::new();

    for (di, sd) in subdirs.iter().enumerate() {
        for fi in 0..6 {
            let ext = exts[(di + fi) % exts.len()];
            let name = if fi % 3 == 0 {
                format!("My File {di}_{fi}.{ext}")
            } else {
                format!("item_{di}_{fi}.{ext}")
            };
            let p = root.join(sd).join(name);
            let mode = if ext == "sh" { 0o755 } else { 0o644 };
            write_file_mode(&p, format!("body-{di}-{fi}").as_bytes(), mode);
            tracked_files.push(p);
        }
    }
    symlink(root.join("etc/nginx"), root.join("etc/nginx_link")).unwrap();

    // Wait just past the 2-second UNCERTAIN window so clean dirs are reusable on incremental runs.
    std::thread::sleep(Duration::from_millis(2200));

    let cfg_inc = RuntimeConfig::resolve(Some(db_inc.clone()), vec![root.clone()], Some(4));
    let cfg_full = RuntimeConfig::resolve(Some(db_full.clone()), vec![root.clone()], Some(4));

    // 2. Initial build (no existing index -> full).
    let s1 = update_index(&cfg_inc, false).unwrap();
    assert_eq!(s1.reason, UpdateReason::NoExistingIndex);
    assert_eq!(s1.reused_dirs, 0);

    // 3. No-op incremental update: EVERY directory should be reused!
    let s2 = update_index(&cfg_inc, false).unwrap();
    assert_eq!(s2.reason, UpdateReason::Incremental);
    assert_eq!(s2.reused_dirs, s2.dir_count);
    assert_eq!(s2.rescanned_dirs, 0);

    // 4. Perform seeded randomized structural mutations across part of the tree
    //    (leaving other branches untouched so incremental reuse + deep traversal are both exercised).
    let mutable_dirs = [
        "etc/nginx",
        "home/docs/2026",
        "home/projects/alpha/src",
        "usr/local/bin",
        "var/log/app",
    ];

    // 4a. Create random new files in deep subdirs
    for step in 0..12 {
        let target_dir = mutable_dirs[rng.range(mutable_dirs.len())];
        let ext = exts[rng.range(exts.len())];
        let p = root.join(target_dir).join(format!("added_{step}.{ext}"));
        write_file_mode(&p, b"newly-added", if ext == "sh" { 0o755 } else { 0o644 });
    }

    // 4b. Delete several existing files
    for _ in 0..8 {
        if tracked_files.is_empty() {
            break;
        }
        let idx = rng.range(tracked_files.len());
        let victim = tracked_files.swap_remove(idx);
        let _ = fs::remove_file(victim);
    }

    // 4c. Rename a few files
    for step in 0..4 {
        if tracked_files.is_empty() {
            break;
        }
        let idx = rng.range(tracked_files.len());
        let src = tracked_files.swap_remove(idx);
        if src.exists() {
            let dst = src.with_file_name(format!("renamed_{step}.conf"));
            fs::rename(&src, &dst).unwrap();
        }
    }

    // 4d. Create a brand new nested subtree
    write_file_mode(
        &root.join("home/docs/2026/quarterly/Q4 Report.pdf"),
        b"pdf-content",
        0o644,
    );

    // 4e. Delete an entire subtree (`home/projects/beta/node_modules`)
    fs::remove_dir_all(root.join("home/projects/beta/node_modules")).unwrap();

    // 4f. Rename a directory (`etc/systemd/system` -> `etc/systemd/units`)
    fs::rename(
        root.join("etc/systemd/system"),
        root.join("etc/systemd/units"),
    )
    .unwrap();

    // 4g. Add a new symlink & remove old symlink
    fs::remove_file(root.join("etc/nginx_link")).unwrap();
    symlink(
        root.join("etc/nginx/added_0.conf"),
        root.join("etc/latest.conf"),
    )
    .unwrap();

    // 4h. Change files in place, which leaves their directory unchanged, so it is reused.
    let mut in_place: Vec<PathBuf> = fs::read_dir(root.join("home/docs/2025"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    in_place.sort();
    fs::write(&in_place[0], b"longer than it was before").unwrap();
    fs::set_permissions(&in_place[1], fs::Permissions::from_mode(0o755)).unwrap();

    // 5. Run incremental update AND full build, then compare exact equivalence!
    let s_inc = update_index(&cfg_inc, false).unwrap();
    let s_full = update_index(&cfg_full, true).unwrap();

    assert_eq!(s_inc.reason, UpdateReason::Incremental);
    assert!(
        s_inc.reused_dirs > 0,
        "expected untouched dirs to be reused, got reused={}",
        s_inc.reused_dirs
    );
    assert!(
        s_inc.rescanned_dirs > 0,
        "expected mutated dirs to be rescanned, got rescanned={}",
        s_inc.rescanned_dirs
    );
    assert_eq!(s_full.reason, UpdateReason::ForcedFull);

    let idx_inc = IndexFile::open(&db_inc).unwrap();
    let idx_full = IndexFile::open(&db_full).unwrap();

    let (dirs_inc, entries_inc) = snapshot_index(&idx_inc);
    let (dirs_full, entries_full) = snapshot_index(&idx_full);

    assert_eq!(
        dirs_inc, dirs_full,
        "directory tables diverged between incremental and full"
    );
    assert_eq!(
        entries_inc, entries_full,
        "entry tables diverged between incremental and full"
    );

    // 6. Verify UNCERTAIN directories are marked right after mutations and ALWAYS rescanned next run.
    let uncertain_count = idx_inc
        .dirs()
        .iter()
        .filter(|d| (d.flags & DIR_FLAG_UNCERTAIN) != 0)
        .count() as u64;
    assert!(
        uncertain_count > 0,
        "recently mutated directories must be flagged DIR_FLAG_UNCERTAIN"
    );

    let s_after = update_index(&cfg_inc, false).unwrap();
    assert_eq!(s_after.reason, UpdateReason::Incremental);
    assert!(
        s_after.rescanned_dirs >= uncertain_count,
        "UNCERTAIN dirs ({uncertain_count}) must be rescanned on next update (rescanned={})",
        s_after.rescanned_dirs
    );
}

#[test]
fn config_toml_rules_hash_change_triggers_automatic_full_reindex() {
    let tmp = TempDir::new("rules");
    let root = tmp.0.join("root");
    let db = tmp.0.join("index.floc");
    let cfg_path = tmp.0.join("config.toml");

    write_file_mode(&root.join("infra/main.hcl"), b"resource {}", 0o644);
    write_file_mode(&root.join("generated/foo.txt"), b"hello", 0o644);
    write_file_mode(&root.join("skip_me/secret.txt"), b"secret", 0o644);

    // Initial config without custom rules
    let toml_v1 = format!(
        "roots = [\"{}\"]\ndb_path = \"{}\"\n",
        root.display(),
        db.display()
    );
    fs::write(&cfg_path, &toml_v1).unwrap();

    let cfg1 = RuntimeConfig::load(Some(cfg_path.clone()), None, vec![], Some(2)).unwrap();
    let s1 = update_index(&cfg1, false).unwrap();
    assert_eq!(s1.reason, UpdateReason::NoExistingIndex);

    let idx1 = IndexFile::open(&db).unwrap();
    assert!(
        idx1.entries()
            .iter()
            .any(|e| idx1.entry_name(e) == Some(b"secret.txt"))
    );
    let hcl_before = idx1
        .entries()
        .iter()
        .find(|e| idx1.entry_name(e) == Some(b"main.hcl"))
        .unwrap();
    assert!(!TypeFlags(hcl_before.type_flags).contains(TypeFlags::CONF));

    // Update config.toml with custom type, noise, and exclusion rules
    let toml_v2 = format!(
        r#"
roots = ["{}"]
db_path = "{}"

[exclude]
paths = ["skip_me"]

[noise]
level3 = ["generated"]

[types]
conf = ["hcl"]
"#,
        root.display(),
        db.display()
    );
    fs::write(&cfg_path, &toml_v2).unwrap();

    let cfg2 = RuntimeConfig::load(Some(cfg_path.clone()), None, vec![], Some(2)).unwrap();
    // Run WITHOUT force_full — rules_hash change must automatically trigger full reindex!
    let s2 = update_index(&cfg2, false).unwrap();
    assert_eq!(s2.reason, UpdateReason::RulesChanged);

    let idx2 = IndexFile::open(&db).unwrap();
    assert!(
        !idx2
            .entries()
            .iter()
            .any(|e| idx2.entry_name(e) == Some(b"secret.txt")),
        "excluded dir `skip_me` must no longer be indexed"
    );

    let hcl_after = idx2
        .entries()
        .iter()
        .find(|e| idx2.entry_name(e) == Some(b"main.hcl"))
        .unwrap();
    assert!(
        TypeFlags(hcl_after.type_flags).contains(TypeFlags::CONF),
        "custom [types] conf=[\"hcl\"] must classify main.hcl as CONF"
    );

    let gen_dir = idx2
        .dirs()
        .iter()
        .enumerate()
        .find(|(i, _)| idx2.dir_path(*i as u32).unwrap().ends_with(b"/generated"))
        .unwrap()
        .1;
    assert_eq!(gen_dir.noise_level, 3);
}
