use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::classify::TypeFlags;
use crate::index::format::{EntryRecord, IndexFile, NO_PARENT};
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchKind, glob_match, match_term_with_mode, passes_prefilter_mode};
use crate::search::query::{Query, is_glob};

/// Ranked search hit referencing an entry inside an `IndexFile`.
#[derive(Clone, Copy, Debug)]
pub struct SearchHit {
    pub entry_idx: u32,
    pub score: i32,
    pub kind: MatchKind,
    /// Which index of an `IndexSet` the entry belongs to (`SOURCE_OWN` or `SOURCE_SHARED`).
    pub source: u8,
    /// Time of change or size, if the query is about it (see `Query::detail`). Otherwise 0.
    pub value: i64,
}

impl SearchHit {
    /// In the chosen order, then best score first, then deterministic by index and entry.
    pub fn cmp_rank(&self, other: &Self, sort: SortOrder) -> std::cmp::Ordering {
        let by_value = match sort {
            SortOrder::Best => std::cmp::Ordering::Equal,
            SortOrder::Changed | SortOrder::Size => other.value.cmp(&self.value),
        };
        by_value
            .then_with(|| other.score.cmp(&self.score))
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.entry_idx.cmp(&other.entry_idx))
    }
}

/// Contextual hints used for ranking tie-breakers (cwd, home, current time).
#[derive(Clone, Debug)]
pub struct SearchContext {
    pub cwd: Option<Vec<u8>>,
    pub home: Option<Vec<u8>>,
    pub now_ns: i64,
}

impl SearchContext {
    pub fn current() -> Self {
        use std::os::unix::ffi::OsStrExt;
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.as_os_str().as_bytes().to_vec());
        let home = std::env::var_os("HOME").map(|h| h.as_bytes().to_vec());
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Self {
            cwd,
            home,
            now_ns: now_secs.saturating_mul(1_000_000_000),
        }
    }
}

/// Statistics returned alongside hits for benchmarking and diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct SearchStats {
    pub total_entries: usize,
    pub prefilter_passed: usize,
    pub total_matches: usize,
}

/// Execute a parallel search against `index` and return ranked hits sorted best-first.
pub fn search_index(
    index: &IndexFile,
    query: &Query,
    ctx: &SearchContext,
) -> (Vec<SearchHit>, SearchStats) {
    search_index_cancellable(index, query, ctx, None, None)
        .expect("search without cancel flag never returns None")
}

/// Cancellable parallel search (used by TUI so typing aborts stale searches immediately).
/// When `top_k` is `Some(k)`, only the top `k` hits are fully sorted (`O(N)` selection),
/// keeping even broad filter queries fast on million-entry indexes.
pub fn search_index_cancellable(
    index: &IndexFile,
    query: &Query,
    ctx: &SearchContext,
    cancel: Option<&AtomicBool>,
    top_k: Option<usize>,
) -> Option<(Vec<SearchHit>, SearchStats)> {
    let (mut hits, stats) = match_index(index, query, ctx, cancel)?;
    rank_hits(&mut hits, top_k, query.sort);
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    Some((hits, stats))
}

/// Sort `hits` best-first, keeping only the best `top_k` if given.
pub(crate) fn rank_hits(hits: &mut Vec<SearchHit>, top_k: Option<usize>, sort: SortOrder) {
    // If fewer hits are needed than total matches, partition first in O(N).
    if let Some(k) = top_k {
        if k > 0 && hits.len() > k {
            hits.select_nth_unstable_by(k, |a, b| a.cmp_rank(b, sort));
            hits.truncate(k);
        }
    }
    // Deterministic sort: highest score first, then entry_idx ascending.
    hits.par_sort_unstable_by(|a, b| a.cmp_rank(b, sort));
}

/// Find and score all matches in `index`, in no particular order. Does not apply `query.filter`, which
/// needs the files on disk: `IndexSet` does that.
pub(crate) fn match_index(
    index: &IndexFile,
    query: &Query,
    ctx: &SearchContext,
    cancel: Option<&AtomicBool>,
) -> Option<(Vec<SearchHit>, SearchStats)> {
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));

    if is_cancelled() {
        return None;
    }

    let dirs = index.dirs();
    let entries = index.entries();
    let num_dirs = dirs.len();

    // 1. Precompute directory scope filter (`-d`).
    let dir_allowed: Option<Vec<bool>> = query.dir_filter.as_ref().map(|df| {
        let mut allowed = vec![false; num_dirs];
        let is_abs = df.starts_with(b"/");
        let df_lower: Vec<u8> = df.iter().map(|b| b.to_ascii_lowercase()).collect();

        for d in 0..num_dirs {
            let parent = dirs[d].parent_id;
            if parent != NO_PARENT && (parent as usize) < d && allowed[parent as usize] {
                allowed[d] = true;
                continue;
            }
            if let Some(dp) = index.dir_path(d as u32) {
                if is_abs {
                    if path_is_under(dp, df) {
                        allowed[d] = true;
                    }
                } else if contains_ascii_ci(dp, &df_lower) {
                    allowed[d] = true;
                }
            }
        }
        allowed
    });

    // 2. Precompute directory context bonuses (cwd / home) once per directory.
    let dir_context_bonus: Vec<i32> = (0..num_dirs)
        .map(|d| {
            let mut bonus = 0;
            if let Some(dp) = index.dir_path(d as u32) {
                if let Some(cwd) = ctx.cwd.as_deref() {
                    if path_is_under(dp, cwd) {
                        bonus += 600;
                    }
                }
                if let Some(home) = ctx.home.as_deref() {
                    if path_is_under(dp, home) {
                        bonus += 200;
                    }
                }
            }
            bonus
        })
        .collect();

    // Directories that hold the system's own configuration and commands.
    let dir_central_bonus: Vec<i32> = (0..num_dirs)
        .map(|d| index.dir_path(d as u32).map_or(0, central_dir_bonus))
        .collect();

    // 3. Precompute per-term directory match scores (inherited by all descendant dirs!).
    //    Only needed when there are >= 2 positive terms (since for 1 term, the single term
    //    MUST match the filename).
    let match_mode = query.match_mode;
    let dir_term_scores: Vec<Vec<i32>> = if query.terms.len() >= 2 {
        query
            .terms
            .iter()
            .map(|term| {
                let mut scores = vec![0i32; num_dirs];
                for d in 0..num_dirs {
                    let parent = dirs[d].parent_id;
                    let inherited = if parent != NO_PARENT && (parent as usize) < d {
                        let ps = scores[parent as usize];
                        if ps > 20 {
                            ps - 20
                        } else if ps > 0 {
                            1
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    let own = index
                        .dir_path(d as u32)
                        .and_then(|dp| {
                            let seg = basename_segment(dp);
                            match_term_with_mode(term, seg, match_mode).map(|m| m.score)
                        })
                        .unwrap_or(0);
                    scores[d] = inherited.max(own);
                }
                scores
            })
            .collect()
    } else {
        Vec::new()
    };

    // 4. Parallel chunked scan over all entries.
    if is_cancelled() {
        return None;
    }
    let chunk_size = 8192usize;
    let type_filter = query.type_filter;
    let term_count = query.terms.len();

    let (hits, prefilter_passed): (Vec<SearchHit>, usize) = entries
        .par_chunks(chunk_size)
        .enumerate()
        .map(|(chunk_idx, chunk)| {
            if is_cancelled() {
                return (Vec::new(), 0usize);
            }
            let base_idx = chunk_idx * chunk_size;
            let mut local_hits = Vec::new();
            let mut local_prefilter = 0usize;

            for (offset, entry) in chunk.iter().enumerate() {
                if !type_filter.is_empty() && !TypeFlags(entry.type_flags).intersects(type_filter) {
                    continue;
                }

                let dir_id = entry.dir_id as usize;
                if dir_id >= num_dirs {
                    continue;
                }
                if let Some(ref allowed) = dir_allowed {
                    if !allowed[dir_id] {
                        continue;
                    }
                }

                let name = match index.entry_name(entry) {
                    Some(n) => n,
                    None => continue,
                };

                let (match_score, hit_kind) = if term_count == 0 {
                    // Pure filter query (e.g. `flocate -d /etc @conf`): list all matching entries.
                    local_prefilter += 1;
                    (5_000, MatchKind::Exact)
                } else if term_count == 1 {
                    // Fast single-term path: single term must match filename.
                    let term = &query.terms[0];
                    if !passes_prefilter_mode(term, name, match_mode) {
                        continue;
                    }
                    local_prefilter += 1;
                    match match_term_with_mode(term, name, match_mode) {
                        Some(m) => (m.score, m.kind),
                        None => continue,
                    }
                } else {
                    // Multi-term path: every term matches filename OR dir; >= 1 term matches filename.
                    let mut pre_ok = true;
                    let mut any_name_candidate = false;
                    for (ti, term) in query.terms.iter().enumerate() {
                        let in_dir = dir_term_scores[ti][dir_id] > 0;
                        let name_pre = passes_prefilter_mode(term, name, match_mode);
                        if name_pre {
                            any_name_candidate = true;
                        }
                        if !in_dir && !name_pre {
                            pre_ok = false;
                            break;
                        }
                    }
                    if !pre_ok || !any_name_candidate {
                        continue;
                    }
                    local_prefilter += 1;

                    let mut total = 0i32;
                    let mut name_hits = 0usize;
                    let mut all_ok = true;
                    let mut worst_kind = MatchKind::Exact;

                    for (ti, term) in query.terms.iter().enumerate() {
                        let name_match = match_term_with_mode(term, name, match_mode);
                        let dir_sc = dir_term_scores[ti][dir_id];
                        match (name_match, dir_sc > 0) {
                            (Some(nm), true) => {
                                name_hits += 1;
                                worst_kind = worst_kind.min(nm.kind);
                                total += nm.score.max((dir_sc * 55) / 100) + 150;
                            }
                            (Some(nm), false) => {
                                name_hits += 1;
                                worst_kind = worst_kind.min(nm.kind);
                                total += nm.score;
                            }
                            (None, true) => {
                                total += (dir_sc * 55) / 100;
                            }
                            (None, false) => {
                                all_ok = false;
                                break;
                            }
                        }
                    }

                    if !all_ok || name_hits == 0 {
                        continue;
                    }
                    if name_hits == term_count {
                        total += 400;
                    }
                    (total, worst_kind)
                };

                // Apply exclusions (`!bak`, `--exclude`) only on matched candidates.
                if !query.excludes.is_empty() {
                    let dir_bytes = index.dir_path(entry.dir_id).unwrap_or(b"");
                    if is_excluded(&query.excludes, dir_bytes, name) {
                        continue;
                    }
                }

                let final_score = compute_final_score(
                    match_score,
                    entry,
                    dirs[dir_id].path_len as usize,
                    dirs[dir_id].noise_level,
                    dir_context_bonus[dir_id]
                        + scale_central_bonus(dir_central_bonus[dir_id], hit_kind),
                    ctx.now_ns,
                );

                local_hits.push(SearchHit {
                    entry_idx: (base_idx + offset) as u32,
                    score: final_score,
                    kind: hit_kind,
                    source: 0,
                    value: 0,
                });
            }

            (local_hits, local_prefilter)
        })
        .reduce(
            || (Vec::new(), 0usize),
            |(mut a, pa), (mut b, pb)| {
                if a.len() < b.len() {
                    std::mem::swap(&mut a, &mut b);
                }
                a.extend(b);
                (a, pa + pb)
            },
        );

    if is_cancelled() {
        return None;
    }

    let total_matches = hits.len();

    Some((
        hits,
        SearchStats {
            total_entries: entries.len(),
            prefilter_passed,
            total_matches,
        },
    ))
}

/// Bonus for files directly in the central system directories, and less for those in direct
/// subdirectories of `/etc` such as `/etc/ssh`. Together with the rules for noisy directories this
/// lets `sudo` find `/etc/sudoers` among thousands of files whose names also start with `sudo`.
fn central_dir_bonus(dir: &[u8]) -> i32 {
    match dir {
        b"/etc" => 1_500, // `host` -> `/etc/hosts` beats `host.c` elsewhere, but not a file named `host`
        b"/usr/bin" | b"/usr/sbin" | b"/bin" | b"/sbin" | b"/usr/local/bin"
        | b"/usr/local/sbin" => 500,
        _ => match dir.strip_prefix(b"/etc/") {
            Some(b"alternatives") => 0, // only links to commands
            Some(rest) if !rest.contains(&b'/') => 500,
            _ => 0,
        },
    }
}

/// The full bonus only applies where the query is the start of the name, which is where many other files
/// compete. Files with exactly the right name are found anyway and should not be pushed down, and a weak
/// match in a central directory must not beat a clearly better one elsewhere.
#[inline]
fn scale_central_bonus(bonus: i32, kind: MatchKind) -> i32 {
    match kind {
        MatchKind::Exact | MatchKind::ExactStem => bonus.min(500),
        MatchKind::Prefix => bonus,
        MatchKind::Substring => bonus / 2,
        MatchKind::Subsequence | MatchKind::Typo | MatchKind::Scattered => bonus / 4,
    }
}

#[inline]
fn compute_final_score(
    match_score: i32,
    entry: &EntryRecord,
    dir_path_len: usize,
    noise_level: u8,
    context_bonus: i32,
    now_ns: i64,
) -> i32 {
    let full_len = (dir_path_len + 1 + entry.name_len as usize).min(256) as i32;
    let length_penalty = full_len * 3;

    // Modest freshness bonus (kept small since incremental updates don't track content mtime).
    let age_secs = now_ns.saturating_sub(entry.mtime_ns) / 1_000_000_000;
    let freshness_bonus = if age_secs < 0 {
        0
    } else if age_secs <= 86_400 {
        180
    } else if age_secs <= 86_400 * 7 {
        110
    } else if age_secs <= 86_400 * 30 {
        60
    } else if age_secs <= 86_400 * 365 {
        20
    } else {
        0
    };

    let noise_penalty = match noise_level {
        0 => 0,
        1 => 800,
        2 => 2_000,
        _ => 3_800,
    };

    match_score + context_bonus + freshness_bonus - length_penalty - noise_penalty
}

#[inline]
fn basename_segment(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(pos) if pos + 1 < path.len() => &path[pos + 1..],
        _ => path,
    }
}

#[inline]
pub(crate) fn path_is_under(path: &[u8], prefix: &[u8]) -> bool {
    if prefix == b"/" {
        return path.starts_with(b"/");
    }
    if path == prefix {
        return true;
    }
    path.len() > prefix.len() && path.starts_with(prefix) && path[prefix.len()] == b'/'
}

fn contains_ascii_ci(haystack: &[u8], lower_needle: &[u8]) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    if haystack.len() < lower_needle.len() {
        return false;
    }
    let first = lower_needle[0];
    for i in 0..=(haystack.len() - lower_needle.len()) {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + lower_needle.len()]
                .iter()
                .zip(lower_needle.iter())
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

fn is_excluded(excludes: &[Vec<u8>], dir_path: &[u8], name: &[u8]) -> bool {
    for ex in excludes {
        if is_glob(ex) {
            // `!*.bak` or `!node*`: the name itself, or that of a directory above it.
            let mut names = dir_path
                .split(|&b| b == b'/')
                .filter(|part| !part.is_empty());
            if glob_match(ex, name, None) || names.any(|part| glob_match(ex, part, None)) {
                return true;
            }
            continue;
        }
        if contains_ascii_ci(name, ex) || contains_ascii_ci(dir_path, ex) {
            return true;
        }
    }
    false
}
