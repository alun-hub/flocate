//! Searches the user's own index and the shared system index as one.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use rayon::prelude::*;

use crate::classify::TypeFlags;
use crate::index::format::{EntryRecord, IndexFile};
use crate::output::{exists_lstat, file_times_and_size, format_timestamp_local};
use crate::search::content::{ContentSearchHit, ContentSearchStats, search_content_in};
use crate::search::filter::Detail;
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit, match_index, path_is_under, rank_hits};
use crate::security::{VisibilityChecker, is_running_as_root, visible_dirs};
use crate::usage::Usage;

/// `SearchHit::source` of hits from the user's own index.
pub const SOURCE_OWN: u8 = 0;
/// `SearchHit::source` of hits from the shared system index, which must be filtered by visibility.
pub const SOURCE_SHARED: u8 = 1;

/// An own index more than this much older than the system index no longer hides system entries
/// below its roots, so an index that was built once and forgotten does not hide newer files.
const STALE_AFTER_SECS: i64 = 24 * 60 * 60;

/// Number of entries and directories the user can find, without double counting the overlap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetCounts {
    pub entries: u64,
    pub dirs: u64,
}

/// One or both of the user's own index and the shared system index.
///
/// Entries of the shared index are only ever returned if the current user can list their
/// directory. Where the indexes overlap, the own index wins: it is normally fresher and follows
/// the user's exclude rules.
#[derive(Default)]
pub struct IndexSet {
    own: Option<Arc<IndexFile>>,
    shared: Option<Arc<IndexFile>>,
    /// Roots of the own index. Empty unless both indexes are present.
    own_roots: Vec<Vec<u8>>,
    own_is_stale: bool,
    counts: OnceLock<SetCounts>,
    usage: OnceLock<Usage>,
}

impl IndexSet {
    pub fn new(own: Option<Arc<IndexFile>>, shared: Option<Arc<IndexFile>>) -> Self {
        let (own_roots, own_is_stale) = match (&own, &shared) {
            (Some(o), Some(s)) => (
                o.roots().into_iter().map(<[u8]>::to_vec).collect(),
                s.header().created_at.saturating_sub(o.header().created_at) > STALE_AFTER_SECS,
            ),
            _ => (Vec::new(), false),
        };
        Self {
            own,
            shared,
            own_roots,
            own_is_stale,
            counts: OnceLock::new(),
            usage: OnceLock::new(),
        }
    }

    pub fn own(index: Arc<IndexFile>) -> Self {
        Self::new(Some(index), None)
    }

    /// The same set with a new version of the user's own index.
    pub fn with_own(&self, own: Arc<IndexFile>) -> Self {
        Self::new(Some(own), self.shared.clone())
    }

    /// Like [`Self::with_own`], also for an own index that was removed.
    pub fn replace_own(&self, own: Option<Arc<IndexFile>>) -> Self {
        Self::new(own, self.shared.clone())
    }

    /// The same set with a new version of the system index.
    pub fn with_system(&self, system: Arc<IndexFile>) -> Self {
        if self.shared.is_none() && is_running_as_root() {
            return self.with_own(system); // for root, the system index is the own one
        }
        Self::new(self.own.clone(), Some(system))
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_none() && self.shared.is_none()
    }

    pub fn index(&self, source: u8) -> Option<&IndexFile> {
        match source {
            SOURCE_OWN => self.own.as_deref(),
            SOURCE_SHARED => self.shared.as_deref(),
            _ => None,
        }
    }

    pub fn entry(&self, source: u8, entry_idx: u32) -> Option<(&IndexFile, &EntryRecord)> {
        let index = self.index(source)?;
        Some((index, index.entries().get(entry_idx as usize)?))
    }

    /// Resolve `hit` and write its full path to `path`. Does not check visibility: only use it for
    /// hits that a [`HitVerifier`] has accepted.
    pub fn resolve(
        &self,
        hit: &SearchHit,
        path: &mut Vec<u8>,
    ) -> Option<(&IndexFile, &EntryRecord)> {
        let (index, entry) = self.entry(hit.source, hit.entry_idx)?;
        index.full_path_into(entry, path)?;
        Some((index, entry))
    }

    /// How much space each directory takes. Added up the first time it is needed.
    pub fn usage(&self) -> &Usage {
        self.usage.get_or_init(|| Usage::new(self))
    }

    pub(crate) fn own_roots(&self) -> &[Vec<u8>] {
        &self.own_roots
    }

    /// The own index is so old that the system index may know more about the files below its roots.
    pub(crate) fn own_is_stale(&self) -> bool {
        self.own_is_stale
    }

    fn is_below_own_root(&self, dir_path: &[u8]) -> bool {
        self.own_roots
            .iter()
            .any(|root| path_is_under(dir_path, root))
    }

    pub fn counts(&self) -> SetCounts {
        *self.counts.get_or_init(|| {
            let mut counts = SetCounts::default();
            if let Some(own) = &self.own {
                counts.entries += own.header().entry_count;
                counts.dirs += own.header().dir_count;
            }
            if let Some(shared) = &self.shared {
                // Only visible directories may count: the user chooses `own_roots`, so a total that
                // included hidden ones would reveal what is below any path used as a root.
                let counted: Vec<bool> = visible_dirs(shared)
                    .into_iter()
                    .enumerate()
                    .map(|(d, visible)| {
                        visible
                            && shared
                                .dir_path(d as u32)
                                .is_some_and(|p| !self.is_below_own_root(p))
                    })
                    .collect();
                counts.dirs += counted.iter().filter(|c| **c).count() as u64;
                counts.entries += shared
                    .entries()
                    .iter()
                    .filter(|e| counted.get(e.dir_id as usize).copied().unwrap_or(false))
                    .count() as u64;
            }
            counts
        })
    }

    pub fn file_bytes(&self) -> u64 {
        [&self.own, &self.shared]
            .into_iter()
            .flatten()
            .map(|i| i.header().file_len)
            .sum()
    }

    /// Which indexes are searched, e.g. `personal + system index`.
    pub fn scope_label(&self) -> &'static str {
        match (&self.own, &self.shared) {
            (Some(_), Some(_)) => "personal + system index",
            (Some(_), None) if is_running_as_root() => "system index",
            (Some(_), None) => "personal index",
            (None, Some(_)) => "system index",
            (None, None) => "no index",
        }
    }

    /// When the searched indexes were last updated.
    pub fn updated_label(&self) -> String {
        let at = |i: &Arc<IndexFile>| format_timestamp_local(i.header().created_at);
        match (&self.own, &self.shared) {
            (Some(o), Some(s)) => format!("{} (personal), {} (system)", at(o), at(s)),
            (Some(i), None) | (None, Some(i)) => at(i),
            (None, None) => String::new(),
        }
    }

    /// Unordered hits per index, after removing shared entries that are hidden from the user or
    /// already covered by the own index, and after applying `query.filter`. Hiding must happen before
    /// anything is counted or cut off: otherwise counts would reveal hidden files and hidden hits could
    /// crowd out visible ones.
    fn candidates(
        &self,
        query: &Query,
        ctx: &SearchContext,
        cancel: Option<&AtomicBool>,
    ) -> Option<Candidates> {
        let mut result = Candidates::default();
        let dedup = self.own_is_stale && self.shared.is_some();

        if let Some(own) = &self.own {
            result.own = match_index(own, query, ctx, cancel)?.0;
        }

        if let Some(shared) = &self.shared {
            let (mut hits, _) = match_index(shared, query, ctx, cancel)?;
            let mut own_paths: HashSet<Vec<u8>> = HashSet::new();
            let mut path = Vec::with_capacity(256);
            if dedup {
                for hit in &result.own {
                    if self.resolve(hit, &mut path).is_some() {
                        own_paths.insert(path.clone());
                    }
                }
            }
            let mut vis = VisibilityChecker::default();
            hits.retain_mut(|hit| {
                hit.source = SOURCE_SHARED;
                let Some(entry) = shared.entries().get(hit.entry_idx as usize) else {
                    return false;
                };
                let Some(dir_path) = shared.dir_path(entry.dir_id) else {
                    return false;
                };
                if self.is_below_own_root(dir_path) {
                    if !dedup || shared.full_path_into(entry, &mut path).is_none() {
                        return false;
                    }
                    if own_paths.contains(&path) {
                        return false;
                    }
                }
                vis.is_parent_visible(shared, entry)
            });
            result.shared = hits;
        }
        // Only now, so that an entry of the own index hides its older copy whether it matches or not.
        for (index, hits) in [
            (&self.own, &mut result.own),
            (&self.shared, &mut result.shared),
        ] {
            if let Some(index) = index {
                apply_file_filter(index, hits, query, cancel)?;
            }
        }
        Some(result)
    }

    /// Search all indexes. Returns the best `top_k` hits and the total number of matches, or
    /// `None` if cancelled.
    pub fn search(
        &self,
        query: &Query,
        ctx: &SearchContext,
        cancel: Option<&AtomicBool>,
        top_k: Option<usize>,
    ) -> Option<(Vec<SearchHit>, usize)> {
        let found = self.candidates(query, ctx, cancel)?;
        let mut hits = found.own;
        hits.extend(found.shared);
        let total = hits.len();
        rank_hits(&mut hits, top_k, query.sort);
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        Some((hits, total))
    }

    /// Search inside the files matched by `query` in all indexes. `None` if cancelled.
    pub fn search_content(
        &self,
        query: &Query,
        ctx: &SearchContext,
        cancel: Option<&AtomicBool>,
        max_results: Option<usize>,
        max_file_size: u64,
    ) -> Option<(Vec<ContentSearchHit>, ContentSearchStats)> {
        let mut found = self.candidates(query, ctx, cancel)?;
        // Files are read best-first, since reading stops after `max_results` matches.
        rank_hits(&mut found.own, None, query.sort);
        rank_hits(&mut found.shared, None, query.sort);
        let mut hits = Vec::new();
        let mut stats = ContentSearchStats::default();
        for (index, candidates, enforce_visibility) in [
            (&self.own, found.own, false),
            (&self.shared, found.shared, true),
        ] {
            let Some(index) = index else { continue };
            let (part, part_stats) = search_content_in(
                index,
                candidates,
                query,
                cancel,
                max_results,
                max_file_size,
                enforce_visibility,
            )?;
            hits.extend(part);
            stats.candidates_considered += part_stats.candidates_considered;
            stats.files_read += part_stats.files_read;
        }
        hits.sort_unstable_by(|a, b| a.hit.cmp_rank(&b.hit, query.sort));
        if let Some(lim) = max_results {
            hits.truncate(lim);
        }
        stats.total_matches = hits.len();
        Some((hits, stats))
    }
}

/// Up to this many files are looked up on disk, which takes a moment. With more, the times and sizes from
/// the last update of the index are used.
const MAX_LIVE_LOOKUPS: usize = 100_000;

/// Set `value` of all hits and remove those that `query.filter` excludes. The index does not know about
/// files changed since its last update, so ask the disk. `None` if cancelled.
fn apply_file_filter(
    index: &IndexFile,
    hits: &mut Vec<SearchHit>,
    query: &Query,
    cancel: Option<&AtomicBool>,
) -> Option<()> {
    let Some(detail) = query.detail() else {
        return Some(());
    };
    let live = hits.len() <= MAX_LIVE_LOOKUPS;
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let kept: Vec<Vec<SearchHit>> = hits
        .par_chunks(1024)
        .map(|chunk| {
            if cancelled() {
                return Vec::new();
            }
            let mut path = Vec::with_capacity(256);
            let mut kept = Vec::with_capacity(chunk.len());
            for hit in chunk {
                let Some(entry) = index.entries().get(hit.entry_idx as usize) else {
                    continue;
                };
                let found = if live && index.full_path_into(entry, &mut path).is_some() {
                    file_times_and_size(&path)
                } else {
                    None
                };
                let (changed, bytes) = found.unwrap_or((entry.mtime_ns, entry.size));
                let is_dir = TypeFlags(entry.type_flags).contains(TypeFlags::DIR);
                let size = if is_dir {
                    -1
                } else {
                    i64::try_from(bytes).unwrap_or(i64::MAX)
                };
                if query.filter.changed.is_some_and(|r| !r.contains(changed))
                    || query.filter.size.is_some_and(|r| !r.contains(size))
                {
                    continue;
                }
                let value = match detail {
                    Detail::Changed => changed,
                    Detail::Size => size,
                };
                kept.push(SearchHit { value, ..*hit });
            }
            kept
        })
        .collect();
    if cancelled() {
        return None;
    }
    *hits = kept.concat();
    Some(())
}

#[derive(Default)]
struct Candidates {
    own: Vec<SearchHit>,
    shared: Vec<SearchHit>,
}

/// Checks hits just before they are shown. Entries of the shared index must always be visible to
/// the user; `no_check` only skips the existence check for entries of the user's own index.
pub struct HitVerifier<'a> {
    set: &'a IndexSet,
    vis: VisibilityChecker,
    no_check: bool,
}

impl<'a> HitVerifier<'a> {
    pub fn new(set: &'a IndexSet, no_check: bool) -> Self {
        Self {
            set,
            vis: VisibilityChecker::default(),
            no_check,
        }
    }

    /// Resolve `hit` if it may be shown, writing its full path to `path`.
    pub fn verify(
        &mut self,
        hit: &SearchHit,
        path: &mut Vec<u8>,
    ) -> Option<(&'a IndexFile, &'a EntryRecord)> {
        self.verify_id(hit.source, hit.entry_idx, path)
    }

    pub fn verify_id(
        &mut self,
        source: u8,
        entry_idx: u32,
        path: &mut Vec<u8>,
    ) -> Option<(&'a IndexFile, &'a EntryRecord)> {
        let set: &'a IndexSet = self.set;
        let (index, entry) = set.entry(source, entry_idx)?;
        index.full_path_into(entry, path)?;
        let ok = if source == SOURCE_OWN {
            self.no_check || exists_lstat(path)
        } else {
            self.vis.is_visible(index, entry, path)
        };
        ok.then_some((index, entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::index::format::IndexBuilder;
    use crate::index::walker::build_full_index;
    use crate::search::content::DEFAULT_MAX_GREP_FILE_SIZE;
    use std::fs::{self, Permissions};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Tree {
        base: PathBuf,
    }

    impl Tree {
        /// `sys/home/me` is indexed by the own index, all of `sys` by the shared one.
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("flocate-set-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            fs::set_permissions(&base, Permissions::from_mode(0o700)).unwrap();
            let tree = Self {
                base: fs::canonicalize(&base).unwrap(),
            };
            tree.write("sys/etc/zebra.conf", "needle etc\n");
            tree.write("sys/home/me/zebra.txt", "needle home\n");
            tree.write("sys/home/other/zebra-secret.txt", "needle secret\n");
            tree
        }

        fn write(&self, rel: &str, content: &str) {
            let p = self.base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }

        fn index(&self, db: &str, root: &str) -> Arc<IndexFile> {
            let db = self.base.join(db);
            let cfg = RuntimeConfig::resolve(Some(db.clone()), vec![self.base.join(root)], Some(2));
            build_full_index(&cfg).unwrap();
            Arc::new(IndexFile::open(&db).unwrap())
        }

        fn paths(&self, set: &IndexSet, q: &str) -> (Vec<String>, usize) {
            let (hits, total) = set
                .search(&Query::parse_str(q), &SearchContext::current(), None, None)
                .unwrap();
            let mut verifier = HitVerifier::new(set, false);
            let mut path = Vec::new();
            let mut out: Vec<String> = hits
                .iter()
                .filter(|h| verifier.verify(h, &mut path).is_some())
                .map(|h| {
                    let mut p = Vec::new();
                    set.resolve(h, &mut p).unwrap();
                    let full = Path::new(std::ffi::OsStr::from_bytes(&p));
                    full.strip_prefix(&self.base).unwrap().display().to_string()
                })
                .collect();
            out.sort();
            (out, total)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::set_permissions(
                self.base.join("sys/home/other"),
                Permissions::from_mode(0o700),
            );
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn merges_indexes_without_duplicates_and_prefers_own_below_its_roots() {
        let t = Tree::new("merge");
        // Known to the system index but not to the own one, like an entry the user has excluded.
        t.write("sys/home/me/zebra-excluded.txt", "");
        let shared = t.index("shared.floc", "sys");
        fs::remove_file(t.base.join("sys/home/me/zebra-excluded.txt")).unwrap();
        // Created after the system index was built: only the own index knows about it.
        t.write("sys/home/me/zebra-new.txt", "");
        let own = t.index("own.floc", "sys/home/me");
        let set = IndexSet::new(Some(own), Some(shared));

        let (paths, total) = t.paths(&set, "zebra");
        assert_eq!(
            paths,
            [
                "sys/etc/zebra.conf",
                "sys/home/me/zebra-new.txt",
                "sys/home/me/zebra.txt",
                "sys/home/other/zebra-secret.txt",
            ]
        );
        assert_eq!(total, 4);
        assert_eq!(set.scope_label(), "personal + system index");
        // etc, home, me, other + zebra.conf, zebra-secret.txt + zebra.txt, zebra-new.txt
        assert_eq!(set.counts().entries, 8);
    }

    #[test]
    fn filters_and_orders_use_the_files_on_disk_in_both_indexes() {
        use crate::search::filter::SortOrder;

        let tree = Tree::new("filter");
        tree.write("sys/home/me/zebra.d/x", "");
        let age = |rel: &str, days: u64| {
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
            fs::File::options()
                .append(true)
                .open(tree.base.join(rel))
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let (etc, home, other) = (
            "sys/etc/zebra.conf",
            "sys/home/me/zebra.txt",
            "sys/home/other/zebra-secret.txt",
        );
        for rel in [etc, home, other] {
            age(rel, 100);
        }
        let set = IndexSet::new(
            Some(tree.index("own.floc", "sys/home/me")),
            Some(tree.index("shared.floc", "sys")),
        );
        // Changed after both indexes were built.
        tree.write(etc, &"needle\n".repeat(1000));
        age(etc, 1);
        age(home, 3);

        assert_eq!(
            tree.paths(&set, "zebra.conf changed:2d"),
            (vec![etc.to_string()], 1)
        );
        assert_eq!(
            tree.paths(&set, "zebra changed:..50d"),
            (vec![other.to_string()], 1)
        );
        assert_eq!(
            tree.paths(&set, "zebra size:5K"),
            (vec![etc.to_string()], 1)
        );
        // The directory zebra.d has no size.
        assert_eq!(tree.paths(&set, "zebra size:0").1, 3);

        let ordered = |q: &str, sort, limit| {
            let mut query = Query::parse_str(q);
            query.sort = sort;
            let ctx = SearchContext::current();
            let hits: Vec<SearchHit> = if query.content_query.is_some() {
                let (found, _) = set
                    .search_content(&query, &ctx, None, limit, DEFAULT_MAX_GREP_FILE_SIZE)
                    .unwrap();
                found.iter().map(|h| h.hit).collect()
            } else {
                set.search(&query, &ctx, None, limit).unwrap().0
            };
            hits.iter()
                .map(|h| {
                    let mut p = Vec::new();
                    set.resolve(h, &mut p).unwrap();
                    String::from_utf8(p)
                        .unwrap()
                        .strip_prefix(tree.base.to_str().unwrap())
                        .unwrap()[1..]
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ordered("zebra @doc", SortOrder::Changed, None),
            [home, other]
        );
        assert_eq!(ordered("zebra size:0", SortOrder::Size, Some(1)), [etc]);
        assert_eq!(
            ordered("zebra /needle", SortOrder::Changed, None),
            [etc, home, other]
        );
        assert_eq!(ordered("zebra /needle", SortOrder::Changed, Some(1)), [etc]);
        assert_eq!(
            ordered("zebra", SortOrder::Size, None).last().unwrap(),
            "sys/home/me/zebra.d"
        );
    }

    #[test]
    fn hits_from_both_indexes_are_ranked_together() {
        let t = Tree::new("rank");
        t.write("sys/etc/report", "");
        t.write("sys/home/me/old-report-draft.txt", "");
        let set = IndexSet::new(
            Some(t.index("own.floc", "sys/home/me")),
            Some(t.index("shared.floc", "sys")),
        );
        let ctx = SearchContext::current();
        let (hits, total) = set
            .search(&Query::parse_str("report"), &ctx, None, Some(1))
            .unwrap();
        assert_eq!((hits.len(), total), (1, 2));
        assert_eq!(hits[0].source, SOURCE_SHARED, "exact match must win");
    }

    #[test]
    fn hidden_shared_entries_are_never_returned_counted_or_read() {
        if is_running_as_root() {
            return; // root bypasses directory permissions
        }
        let t = Tree::new("hidden");
        let set = IndexSet::new(
            Some(t.index("own.floc", "sys/home/me")),
            Some(t.index("shared.floc", "sys")),
        );
        fs::set_permissions(t.base.join("sys/home/other"), Permissions::from_mode(0o000)).unwrap();

        let (paths, total) = t.paths(&set, "zebra");
        assert_eq!(paths, ["sys/etc/zebra.conf", "sys/home/me/zebra.txt"]);
        assert_eq!(total, 2);

        // Neither the total nor the effect of an own root may reveal what is below a hidden path.
        let count_with_root = |root: &str| {
            let mut b = IndexBuilder::new(
                vec![t.base.join(root).as_os_str().as_bytes().to_vec()],
                i64::MAX / 4,
                1,
            );
            b.add_dir(b"/", crate::index::format::NO_PARENT, 1, 1, 0, 0, 0, 0)
                .unwrap();
            let own = Arc::new(IndexFile::from_bytes(b.serialize().unwrap()).unwrap());
            IndexSet::new(Some(own), set.shared.clone()).counts()
        };
        assert_eq!(
            count_with_root("sys/home/other"),
            count_with_root("sys/home/missing")
        );
        assert_ne!(
            count_with_root("sys/etc"),
            count_with_root("sys/home/missing")
        );

        // `no_check` must not disable the visibility check.
        let shared = set.index(SOURCE_SHARED).unwrap();
        let secret = shared
            .entries()
            .iter()
            .position(|e| shared.entry_name(e) == Some(b"zebra-secret.txt"))
            .unwrap() as u32;
        let mut path = Vec::new();
        let mut verifier = HitVerifier::new(&set, true);
        assert!(
            verifier
                .verify_id(SOURCE_SHARED, secret, &mut path)
                .is_none()
        );

        let (hits, stats) = set
            .search_content(
                &Query::parse_str("zebra /needle"),
                &SearchContext::current(),
                None,
                Some(50),
                DEFAULT_MAX_GREP_FILE_SIZE,
            )
            .unwrap();
        let mut lines: Vec<_> = hits.iter().map(|h| h.content.line_text.as_str()).collect();
        lines.sort();
        assert_eq!(lines, ["needle etc", "needle home"]);
        assert_eq!((stats.total_matches, stats.files_read), (2, 2));
    }

    #[test]
    fn stale_own_index_does_not_hide_newer_system_entries() {
        let build = |created_at, root: &[u8], names: &[&[u8]]| {
            let mut b = IndexBuilder::new(vec![root.to_vec()], created_at, 1);
            let d = b
                .add_dir(root, crate::index::format::NO_PARENT, 1, 1, 0, 0, 0, 0)
                .unwrap();
            for n in names {
                b.add_entry(d, crate::index::format::NO_CHILD_DIR, n, 0, 0, 0)
                    .unwrap();
            }
            Arc::new(IndexFile::from_bytes(b.serialize().unwrap()).unwrap())
        };
        // `/` is listable by everyone, so no real files are needed to pass the visibility check.
        let day = STALE_AFTER_SECS;
        let total = |own_age| {
            let set = IndexSet::new(
                Some(build(10 * day - own_age, b"/", &[b"zebra-a", b"zebra-b"])),
                Some(build(10 * day, b"/", &[b"zebra-b", b"zebra-c"])),
            );
            set.search(
                &Query::parse_str("zebra"),
                &SearchContext::current(),
                None,
                None,
            )
            .unwrap()
            .1
        };
        assert_eq!(total(day), 2, "fresh: own index alone covers its roots");
        assert_eq!(total(day + 1), 3, "stale: union of both without duplicates");
    }
}
