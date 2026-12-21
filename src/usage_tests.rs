use super::*;
use crate::config::RuntimeConfig;
use crate::index::walker::{build_full_index, update_index};
use crate::security::is_running_as_root;
use std::fs::Permissions;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Tree(PathBuf);

impl Tree {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("flocate-usage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::set_permissions(&base, Permissions::from_mode(0o700)).unwrap();
        Tree(fs::canonicalize(base).unwrap())
    }

    fn write(&self, rel: &str, size: usize) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; size]).unwrap();
    }

    fn path(&self, rel: &str) -> Vec<u8> {
        self.0.join(rel).as_os_str().as_bytes().to_vec()
    }

    fn cfg(&self, db: &str, roots: &[&str]) -> RuntimeConfig {
        let roots = roots.iter().map(|r| self.0.join(r)).collect();
        RuntimeConfig::resolve(Some(self.0.join(db)), roots, Some(2))
    }

    fn index(&self, db: &str, roots: &[&str]) -> Arc<IndexFile> {
        let cfg = self.cfg(db, roots);
        build_full_index(&cfg).unwrap();
        Arc::new(IndexFile::open(&cfg.db_path).unwrap())
    }

    /// Names and file sizes of the rows.
    fn sizes(&self, set: &IndexSet, rel: &str, largest: bool) -> Vec<(String, u64)> {
        let view = set
            .usage()
            .view(set, Some(&self.path(rel)), largest, Measure::Size, MAX_ROWS)
            .unwrap();
        let sum: u64 = view.rows.iter().map(|r| r.totals.size).sum();
        assert_eq!(sum + view.rest.totals.size, view.total.size);
        let disk: u64 = view.rows.iter().map(|r| r.totals.disk).sum();
        assert!(largest || disk <= view.total.disk);
        view.rows
            .iter()
            .map(|r| {
                let name = Path::new(std::ffi::OsStr::from_bytes(&r.name));
                let name = name.strip_prefix(&self.0).unwrap_or(name);
                (name.display().to_string(), r.totals.size)
            })
            .collect()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.join("sys/hidden"), Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rows(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
    expected.iter().map(|(n, s)| (n.to_string(), *s)).collect()
}

#[test]
fn adds_up_directories_and_finds_the_largest_files() {
    let t = Tree::new("sum");
    t.write("r/a/deep/big", 5000);
    t.write("r/a-b/small", 10); // sorts between r/a and r/a/deep
    t.write("r/a/mid", 300);
    t.write("r/file", 2000);
    let set = IndexSet::own(t.index("i", &["r"]));
    let usage = set.usage();
    assert_eq!(usage.start(&set), Some(t.path("r")));
    assert_eq!(
        t.sizes(&set, "r", false),
        rows(&[("a", 5300), ("file", 2000), ("a-b", 10)])
    );
    assert_eq!(
        t.sizes(&set, "r/a", false),
        rows(&[("deep", 5000), ("mid", 300)])
    );
    assert_eq!(
        t.sizes(&set, "r/a", true),
        rows(&[("deep/big", 5000), ("mid", 300)])
    );

    let view = |rel: &str| usage.view(&set, Some(&t.path(rel)), false, Measure::Disk, MAX_ROWS);
    assert_eq!(view("r/a/deep").unwrap().up, Some(Some(t.path("r/a"))));
    assert_eq!(view("r").unwrap().up, Some(None));
    assert_eq!(view("r").unwrap().total.files, 4);
    assert!(view("r/file").is_none() && view("elsewhere").is_none());

    let places = usage
        .view(&set, None, false, Measure::Disk, MAX_ROWS)
        .unwrap();
    assert_eq!((places.up, places.rows.len()), (None, 1));
    assert!(places.rows[0].can_enter && places.rows[0].space.is_some());
}

#[test]
fn sparse_files_and_hard_links_take_the_space_they_really_use() {
    let t = Tree::new("disk");
    fs::create_dir_all(t.0.join("r/b")).unwrap();
    fs::File::create(t.0.join("r/sparse"))
        .unwrap()
        .set_len(1 << 30)
        .unwrap();
    t.write("r/a/data", 100_000);
    fs::hard_link(t.0.join("r/a/data"), t.0.join("r/b/link")).unwrap();
    let cfg = t.cfg("i", &["r"]);
    // The second update takes the names from the first one.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    update_index(&cfg, true).unwrap();
    assert!(update_index(&cfg, false).unwrap().reused_dirs > 0);
    let set = IndexSet::own(Arc::new(IndexFile::open(&cfg.db_path).unwrap()));

    let view = set
        .usage()
        .view(&set, Some(&t.path("r")), false, Measure::Disk, MAX_ROWS)
        .unwrap();
    assert_eq!(view.total.size, (1 << 30) + 100_000);
    assert!(
        (100_000..1_000_000).contains(&view.total.disk),
        "{:?}",
        view.total
    );
    assert_eq!(view.rows[0].name, b"a");
    let b = set
        .usage()
        .view(&set, Some(&t.path("r/b")), false, Measure::Disk, MAX_ROWS)
        .unwrap();
    assert!(b.rows[0].extra_link && b.rows[0].totals.disk == 0);
}

#[test]
fn own_index_replaces_its_part_of_the_system_index() {
    let t = Tree::new("merge");
    t.write("sys/etc/conf", 100);
    t.write("sys/home/me/old", 1000);
    let shared = t.index("s", &["sys"]);
    fs::remove_file(t.0.join("sys/home/me/old")).unwrap();
    t.write("sys/home/me/new", 3000);
    t.write("sys/srv/data", 50); // not in the system index yet
    let own = t.index("o", &["sys/home/me", "sys/srv"]);
    let set = IndexSet::new(Some(own), Some(shared));

    assert_eq!(set.usage().start(&set), Some(t.path("sys")));
    let sizes = t.sizes(&set, "sys", false);
    assert_eq!(
        sizes,
        rows(&[("home", 3000), ("etc", 100), ("sys/srv", 50)])
    );
    assert_eq!(t.sizes(&set, "sys/home", false), rows(&[("me", 3000)]));
    assert_eq!(t.sizes(&set, "sys/home/me", false), rows(&[("new", 3000)]));
    assert_eq!(
        t.sizes(&set, "sys", true),
        rows(&[("home/me/new", 3000), ("etc/conf", 100), ("srv/data", 50)])
    );
    let me = set
        .usage()
        .view(
            &set,
            Some(&t.path("sys/home/me")),
            false,
            Measure::Disk,
            MAX_ROWS,
        )
        .unwrap();
    assert_eq!(me.up, Some(Some(t.path("sys/home"))));
}

#[test]
fn several_roots_start_with_the_overview() {
    let t = Tree::new("roots");
    t.write("a/x", 10);
    t.write("b/sub/y", 20);
    // A root inside another one is counted as a part of it.
    let set = IndexSet::own(t.index("i", &["a", "b", "b/sub"]));
    assert_eq!(set.usage().start(&set), None);
    let places = set
        .usage()
        .view(&set, None, false, Measure::Size, MAX_ROWS)
        .unwrap();
    let found: Vec<_> = places
        .rows
        .iter()
        .map(|r| (r.path.clone(), r.totals.size))
        .collect();
    assert_eq!(found, [(t.path("b"), 20), (t.path("a"), 10)]);
    assert_eq!(places.total.size, 30);
    let files = set
        .usage()
        .view(&set, None, true, Measure::Size, MAX_ROWS)
        .unwrap();
    assert_eq!(files.rows.len(), 2);
}

#[test]
fn hidden_directories_of_the_system_index_do_not_show_in_the_sums() {
    if is_running_as_root() {
        return; // root bypasses directory permissions
    }
    let t = Tree::new("hidden");
    t.write("sys/open", 100);
    t.write("sys/hidden/secret", 5000);
    let shared = t.index("s", &["sys"]);
    fs::set_permissions(t.0.join("sys/hidden"), Permissions::from_mode(0o000)).unwrap();
    let set = IndexSet::new(None, Some(shared));
    assert_eq!(
        t.sizes(&set, "sys", false),
        rows(&[("open", 100), ("hidden", 0)])
    );
    assert_eq!(t.sizes(&set, "sys", true), rows(&[("open", 100)]));
    let view = |rel: &str| {
        set.usage()
            .view(&set, Some(&t.path(rel)), false, Measure::Disk, MAX_ROWS)
    };
    assert!(view("sys/hidden").is_none());
    let shown = view("sys").unwrap();
    assert!(shown.rows.iter().all(|r| !r.can_enter));
    assert_eq!(shown.total.files, 1);
}

/// The same index, as if it had been made at another time.
fn made_at(index: &str, t: &Tree, created_at: i64) -> Arc<IndexFile> {
    let mut bytes = fs::read(t.0.join(index)).unwrap();
    bytes[16..24].copy_from_slice(&created_at.to_le_bytes());
    Arc::new(IndexFile::from_bytes(bytes).unwrap())
}

#[test]
fn a_stale_own_index_gives_way_where_the_system_index_has_the_same_root() {
    let t = Tree::new("stale");
    t.write("sys/home/me/old", 1000);
    t.write("other/x", 7);
    t.index("o", &["sys/home/me", "other"]);
    fs::remove_file(t.0.join("sys/home/me/old")).unwrap();
    t.write("sys/home/me/new/file", 3000);
    t.index("s", &["sys"]);
    let set = |own_age: i64| {
        let now = 100 * 86_400;
        IndexSet::new(
            Some(made_at("o", &t, now - own_age)),
            Some(made_at("s", &t, now)),
        )
    };
    let fresh = set(3600);
    assert_eq!(
        t.sizes(&fresh, "sys/home/me", false),
        rows(&[("old", 1000)])
    );
    let stale = set(2 * 86_400);
    assert_eq!(
        t.sizes(&stale, "sys/home/me", false),
        rows(&[("new", 3000)])
    );
    assert_eq!(
        t.sizes(&stale, "sys", true),
        rows(&[("home/me/new/file", 3000)])
    );
    // Only the own index has this one.
    assert_eq!(t.sizes(&stale, "other", false), rows(&[("x", 7)]));
}

#[test]
fn a_link_counts_where_it_is_visible_and_permissions_are_checked_again() {
    if is_running_as_root() {
        return; // root bypasses directory permissions
    }
    let t = Tree::new("links");
    t.write("sys/hidden/img", 5000); // comes first in the index
    fs::create_dir(t.0.join("sys/srv")).unwrap();
    fs::hard_link(t.0.join("sys/hidden/img"), t.0.join("sys/srv/img")).unwrap();
    fs::hard_link(t.0.join("sys/hidden/img"), t.0.join("sys/srv/img2")).unwrap();
    let shared = t.index("s", &["sys"]);

    let open = IndexSet::new(None, Some(Arc::clone(&shared)));
    assert_eq!(t.sizes(&open, "sys", true), rows(&[("hidden/img", 5000)]));
    fs::set_permissions(t.0.join("sys/hidden"), Permissions::from_mode(0o000)).unwrap();
    let path = t.path("sys/hidden");
    let usage = open.usage();
    assert!(
        usage
            .view(&open, Some(&path), false, Measure::Disk, MAX_ROWS)
            .is_none()
    );
    let files = usage
        .view(&open, Some(&t.path("sys")), true, Measure::Disk, MAX_ROWS)
        .unwrap();
    assert!(files.rows.is_empty());
    let near = usage
        .nearest_view(&open, Some(&path), false, Measure::Disk)
        .unwrap();
    assert_eq!(near.path, Some(t.path("sys")));

    let set = IndexSet::new(None, Some(shared));
    assert_eq!(t.sizes(&set, "sys", true), rows(&[("srv/img", 5000)]));
    assert_eq!(
        t.sizes(&set, "sys/srv", false),
        rows(&[("img", 5000), ("img2", 0)])
    );
}

#[test]
fn bars_have_a_fixed_width() {
    assert_eq!(bar(0.0, 3), "   ");
    assert_eq!(bar(1.0, 3), "███");
    assert_eq!(bar(0.5, 3), "█▌ ");
    for i in 0..=100 {
        assert_eq!(bar(i as f64 / 100.0, 7).chars().count(), 7);
    }
}
