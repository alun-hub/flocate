use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flocate::classify::TypeFlags;
use flocate::config::RuntimeConfig;
use flocate::index::format::{IndexBuilder, IndexFile, NO_CHILD_DIR, NO_PARENT};
use flocate::index::walker::build_full_index;
use flocate::output::{OutputOptions, write_hits};
use flocate::search::query::Query;
use flocate::search::ranker::{SearchContext, search_index};
use flocate::search::set::IndexSet;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("flocate-test-{prefix}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn touch(path: &Path, mode: u32) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let mut f = File::create(path).unwrap();
    let _ = f.write_all(b"test");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Build an in-memory realistic index for deterministic ranking-facit tests.
fn build_ranking_fixture() -> IndexFile {
    let now_ns = 1_760_000_000i64 * 1_000_000_000;
    let mut b = IndexBuilder::new(vec![b"/".to_vec()], 1_760_000_000, 1);

    let d_root = b
        .add_dir(b"/", NO_PARENT, 1, 1, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_etc = b
        .add_dir(b"/etc", d_root, 1, 2, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_etc_nginx = b
        .add_dir(b"/etc/nginx", d_etc, 1, 3, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_etc_systemd = b
        .add_dir(b"/etc/systemd", d_etc, 1, 4, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_usr_lib = b
        .add_dir(b"/usr/lib64", d_root, 1, 5, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_home = b
        .add_dir(b"/home/alun", d_root, 1, 6, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_docs = b
        .add_dir(b"/home/alun/docs", d_home, 1, 7, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_proj = b
        .add_dir(b"/home/alun/proj", d_home, 1, 8, now_ns, now_ns, 0, 0)
        .unwrap();
    let d_git = b
        .add_dir(b"/home/alun/proj/.git", d_proj, 1, 9, now_ns, now_ns, 3, 0)
        .unwrap();
    let d_nm = b
        .add_dir(
            b"/home/alun/proj/node_modules",
            d_proj,
            1,
            10,
            now_ns,
            now_ns,
            3,
            0,
        )
        .unwrap();
    let d_nm_ng = b
        .add_dir(
            b"/home/alun/proj/node_modules/nginx",
            d_nm,
            1,
            11,
            now_ns,
            now_ns,
            3,
            0,
        )
        .unwrap();

    // Directory entries themselves
    b.add_entry(
        d_etc,
        d_etc_nginx,
        b"nginx",
        TypeFlags::DIR.bits(),
        now_ns,
        4096,
    )
    .unwrap();
    b.add_entry(
        d_etc,
        d_etc_systemd,
        b"systemd",
        TypeFlags::DIR.bits(),
        now_ns,
        4096,
    )
    .unwrap();

    // Clean config files
    b.add_entry(
        d_etc_nginx,
        NO_CHILD_DIR,
        b"nginx.conf",
        TypeFlags::CONF.bits(),
        now_ns,
        1024,
    )
    .unwrap();
    b.add_entry(
        d_etc_nginx,
        NO_CHILD_DIR,
        b"nginx.conf.bak",
        TypeFlags::NONE.bits(),
        now_ns,
        1024,
    )
    .unwrap();
    b.add_entry(
        d_etc_nginx,
        NO_CHILD_DIR,
        b"proxy_nginx_extra.conf",
        TypeFlags::CONF.bits(),
        now_ns,
        1024,
    )
    .unwrap();
    b.add_entry(
        d_etc_systemd,
        NO_CHILD_DIR,
        b"foo.service",
        TypeFlags::CONF.bits(),
        now_ns,
        512,
    )
    .unwrap();

    // Noisy duplicates of nginx.conf (must rank BELOW /etc/nginx/nginx.conf!)
    b.add_entry(
        d_git,
        NO_CHILD_DIR,
        b"nginx.conf",
        TypeFlags::CONF.bits(),
        now_ns,
        1024,
    )
    .unwrap();
    b.add_entry(
        d_nm_ng,
        NO_CHILD_DIR,
        b"nginx.conf",
        TypeFlags::CONF.bits(),
        now_ns,
        1024,
    )
    .unwrap();

    // Libraries & SSL files
    b.add_entry(
        d_usr_lib,
        NO_CHILD_DIR,
        b"libssl.so.3",
        TypeFlags::LIB.bits(),
        now_ns,
        900_000,
    )
    .unwrap();
    b.add_entry(
        d_etc,
        NO_CHILD_DIR,
        b"ssl.conf",
        TypeFlags::CONF.bits(),
        now_ns,
        512,
    )
    .unwrap();
    b.add_entry(
        d_docs,
        NO_CHILD_DIR,
        b"ssl_notes.md",
        TypeFlags::DOC.bits(),
        now_ns,
        256,
    )
    .unwrap();

    // Spaces, mixed case, docs, code
    b.add_entry(
        d_docs,
        NO_CHILD_DIR,
        b"Min Fil.pdf",
        TypeFlags::DOC.bits(),
        now_ns,
        12_000,
    )
    .unwrap();
    b.add_entry(
        d_docs,
        NO_CHILD_DIR,
        b"Document 2026.pdf",
        TypeFlags::DOC.bits(),
        now_ns,
        45_000,
    )
    .unwrap();
    b.add_entry(
        d_proj,
        NO_CHILD_DIR,
        b"MyConfigFile.rs",
        TypeFlags::CODE.bits(),
        now_ns,
        2_048,
    )
    .unwrap();
    b.add_entry(
        d_proj,
        NO_CHILD_DIR,
        b"README.md",
        TypeFlags::DOC.bits(),
        now_ns,
        1_024,
    )
    .unwrap();

    let bytes = b.serialize().unwrap();
    IndexFile::from_bytes(bytes).unwrap()
}

fn top_paths(idx: &IndexFile, query_str: &str, dir_filter: Option<&str>) -> Vec<String> {
    let mut q = Query::parse_str(query_str);
    if let Some(d) = dir_filter {
        q.dir_filter = Some(d.as_bytes().to_vec());
    }
    let ctx = SearchContext {
        cwd: None,
        home: Some(b"/home/alun".to_vec()),
        now_ns: 1_760_000_000i64 * 1_000_000_000,
    };
    let (hits, _) = search_index(idx, &q, &ctx);
    let mut buf = Vec::new();
    hits.into_iter()
        .map(|h| {
            let e = &idx.entries()[h.entry_idx as usize];
            idx.full_path_into(e, &mut buf).unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        })
        .collect()
}

#[test]
fn ranking_facit_golden_queries() {
    let idx = build_ranking_fixture();

    // 1. Typo `ngnix` -> /etc/nginx and /etc/nginx/nginx.conf are top 2,
    //    beating .bak, .git, and node_modules duplicates.
    let res = top_paths(&idx, "ngnix", None);
    assert!(res.len() >= 5, "got: {res:?}");
    assert_eq!(res[0], "/etc/nginx", "got: {res:?}");
    assert_eq!(res[1], "/etc/nginx/nginx.conf", "got: {res:?}");
    // With `@conf`, /etc/nginx/nginx.conf is unambiguously #1
    let res_conf = top_paths(&idx, "ngnix @conf", None);
    assert_eq!(res_conf[0], "/etc/nginx/nginx.conf", "got: {res_conf:?}");
    // Noisy copies are still indexed, just ranked lower!
    assert!(res.iter().any(|p| p.contains(".git/nginx.conf")));
    assert!(
        res.iter()
            .any(|p| p.contains("node_modules/nginx/nginx.conf"))
    );
    let pos_clean = res
        .iter()
        .position(|p| p == "/etc/nginx/nginx.conf")
        .unwrap();
    let pos_git = res
        .iter()
        .position(|p| p.contains(".git/nginx.conf"))
        .unwrap();
    let pos_nm = res
        .iter()
        .position(|p| p.contains("node_modules/nginx/nginx.conf"))
        .unwrap();
    assert!(pos_clean < pos_git && pos_clean < pos_nm);

    // 2. Multi-term across dir + filename with typo: `etc ngnix conf`
    let res = top_paths(&idx, "etc ngnix conf", None);
    assert_eq!(res[0], "/etc/nginx/nginx.conf", "got: {res:?}");

    // 3. Exclusion: `ngnix @conf !bak`
    let res = top_paths(&idx, "ngnix @conf !bak", None);
    assert!(!res.iter().any(|p| p.ends_with(".bak")));
    assert_eq!(res[0], "/etc/nginx/nginx.conf");

    // 4. Joined query matching filename with spaces: `minfil` -> `Min Fil.pdf`
    let res = top_paths(&idx, "minfil", None);
    assert_eq!(res[0], "/home/alun/docs/Min Fil.pdf", "got: {res:?}");

    // 5. Quoted phrase query: `"min fil"` -> `Min Fil.pdf`
    let res = top_paths(&idx, r#""min fil""#, None);
    assert_eq!(res[0], "/home/alun/docs/Min Fil.pdf", "got: {res:?}");

    // 6. CamelCase initials: `mcf` -> `MyConfigFile.rs`
    let res = top_paths(&idx, "mcf", None);
    assert_eq!(res[0], "/home/alun/proj/MyConfigFile.rs", "got: {res:?}");

    // 7. Inline type filter: `ssl @lib` -> only libssl.so.3
    let res = top_paths(&idx, "ssl @lib", None);
    assert_eq!(res, vec!["/usr/lib64/libssl.so.3"]);

    // 8. Typo on longer word: `documnt` -> `Document 2026.pdf`
    let res = top_paths(&idx, "documnt", None);
    assert_eq!(res[0], "/home/alun/docs/Document 2026.pdf", "got: {res:?}");

    // 9. Pure filter query without positive terms: `-d /etc @conf`
    let res = top_paths(&idx, "@conf", Some("/etc"));
    assert!(res.contains(&"/etc/nginx/nginx.conf".to_string()));
    assert!(res.contains(&"/etc/systemd/foo.service".to_string()));
    assert!(!res.iter().any(|p| p.starts_with("/home/")));

    // 10. At least one term must match filename: `systemd` matches dir `/etc/systemd`,
    //     NOT unrelated child `/etc/systemd/foo.service`.
    let res = top_paths(&idx, "systemd", None);
    assert_eq!(res, vec!["/etc/systemd"]);
}

#[test]
fn central_system_files_rank_above_similar_names_elsewhere() {
    let now_ns = 1_760_000_000i64 * 1_000_000_000;
    let mut b = IndexBuilder::new(vec![b"/".to_vec()], 1_760_000_000, 1);
    let root = b
        .add_dir(b"/", NO_PARENT, 1, 1, now_ns, now_ns, 0, 0)
        .unwrap();
    let dir = |b: &mut IndexBuilder, path: &str, inode| {
        b.add_dir(path.as_bytes(), root, 1, inode, now_ns, now_ns, 0, 0)
            .unwrap()
    };
    let etc = dir(&mut b, "/etc", 2);
    let bin = dir(&mut b, "/usr/bin", 3);
    let home = dir(&mut b, "/home/alun", 4);
    let src = dir(&mut b, "/home/alun/sudo/src", 5);
    for (d, name) in [
        (etc, "sudoers"),
        (etc, "hosts"),
        (etc, "hosts.conf"),
        (etc, "my_report_old"),
        (bin, "sudo"),
        (home, "sudo"),
        (home, "report"),
        (home, "report-2026.txt"),
        (src, "sudo.c"),
        (src, "sudo.h"),
        (src, "sudo_edit.c"),
        (src, "sudo-logger.c"),
        (src, "host.c"),
        (src, "host-port.c"),
    ] {
        b.add_entry(
            d,
            NO_CHILD_DIR,
            name.as_bytes(),
            TypeFlags::NONE.bits(),
            now_ns,
            10,
        )
        .unwrap();
    }
    let idx = IndexFile::from_bytes(b.serialize().unwrap()).unwrap();

    // Files named exactly `sudo` first, then `/etc/sudoers` before all other names starting with `sudo`.
    let res = top_paths(&idx, "sudo", None);
    assert_eq!(res[2], "/etc/sudoers", "got: {res:?}");
    assert!(
        res[..2].iter().all(|p| p.ends_with("/sudo")),
        "got: {res:?}"
    );
    assert_eq!(top_paths(&idx, "host", None)[0], "/etc/hosts");
    assert_eq!(top_paths(&idx, "hosts", None)[0], "/etc/hosts");
    // A weaker match in /etc does not beat better ones elsewhere.
    let res = top_paths(&idx, "report", None);
    assert_eq!(
        res,
        [
            "/home/alun/report",
            "/home/alun/report-2026.txt",
            "/etc/my_report_old"
        ]
    );
}

#[test]
fn end_to_end_fs_index_permissions_non_utf8_symlinks_and_lazy_lstat() {
    let tmp = TempDir::new("e2e");
    let root = tmp.path.join("tree");
    let db = tmp.path.join("out").join("index.floc");

    touch(&root.join("etc/nginx/nginx.conf"), 0o644);
    touch(&root.join("bin/mytool"), 0o755);
    touch(&root.join("bin/deploy.sh"), 0o755);
    touch(&root.join("lib/libdemo.so.1"), 0o755);
    touch(&root.join("docs/Min Fil.pdf"), 0o644);
    touch(&root.join(".git/objects/nginx.conf"), 0o644);

    // Non-UTF-8 raw-byte filename
    let non_utf8_name = OsStr::from_bytes(b"weird_\xff_name.conf");
    touch(&root.join("etc").join(non_utf8_name), 0o644);

    // Symlink loop pointing back to root (must be indexed as LINK, never followed!)
    symlink(&root, root.join("loop_link")).unwrap();

    let cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
    let stats = build_full_index(&cfg).unwrap();
    assert!(stats.entry_count >= 10);

    // Verify mode 0600 on written index file
    let meta = fs::metadata(&db).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    let idx = IndexFile::open(&db).unwrap();

    // Verify classification of indexed entries
    let mut found_bin = false;
    let mut found_script_bin = false;
    let mut found_lib = false;
    let mut found_link = false;
    let mut found_non_utf8 = false;
    for e in idx.entries() {
        let name = idx.entry_name(e).unwrap();
        let tf = TypeFlags(e.type_flags);
        if name == b"mytool" {
            assert!(tf.contains(TypeFlags::BIN));
            found_bin = true;
        } else if name == b"deploy.sh" {
            assert!(tf.contains(TypeFlags::BIN) && tf.contains(TypeFlags::SCRIPT));
            found_script_bin = true;
        } else if name == b"libdemo.so.1" {
            assert!(tf.contains(TypeFlags::LIB) && !tf.contains(TypeFlags::BIN));
            found_lib = true;
        } else if name == b"loop_link" {
            assert!(tf.contains(TypeFlags::LINK));
            found_link = true;
        } else if name == b"weird_\xff_name.conf" {
            assert!(tf.contains(TypeFlags::CONF));
            found_non_utf8 = true;
        }
    }
    assert!(found_bin && found_script_bin && found_lib && found_link && found_non_utf8);

    // Delete `etc/nginx/nginx.conf` after indexing and verify lazy `lstat` filters it out
    // and falls back to the remaining match (`.git/objects/nginx.conf`), while `--no-check` shows both.
    fs::remove_file(root.join("etc/nginx/nginx.conf")).unwrap();

    let q = Query::parse_str("ngnix");
    let ctx = SearchContext::current();
    let (hits, _) = search_index(&idx, &q, &ctx);
    assert!(hits.len() >= 2);

    let set = IndexSet::own(Arc::new(idx));
    let mut out_checked = Vec::new();
    let n_checked = write_hits(
        &mut out_checked,
        &set,
        &hits,
        &q,
        OutputOptions {
            is_tty: false,
            plain: true,
            print0: false,
            no_check: false,
            limit: Some(10),
            all_matches: false,
        },
    )
    .unwrap();
    // With `lstat` check, the deleted `etc/nginx/nginx.conf` is skipped while surviving matches remain.
    assert_eq!(n_checked, hits.len() - 1);
    let s_checked = String::from_utf8_lossy(&out_checked);
    assert!(!s_checked.contains("/etc/nginx/nginx.conf"));
    assert!(s_checked.contains(".git/objects/nginx.conf"));

    // Verify `-0` NUL-separated output with `--no-check`
    let mut out_nul = Vec::new();
    let n_nul = write_hits(
        &mut out_nul,
        &set,
        &hits,
        &q,
        OutputOptions {
            is_tty: false,
            plain: true,
            print0: true,
            no_check: true,
            limit: None,
            all_matches: false,
        },
    )
    .unwrap();
    assert_eq!(n_nul, hits.len());
    assert_eq!(out_nul.iter().filter(|&&b| b == 0).count(), hits.len());
}
