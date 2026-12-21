use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use memchr::{memchr, memchr_iter, memchr2, memmem};
use rayon::prelude::*;

use crate::classify::TypeFlags;
use crate::index::format::IndexFile;
use crate::output::sanitize_for_terminal;
use crate::search::filter::SortOrder;
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit, search_index_cancellable};
use crate::security::VisibilityChecker;

/// Default max file size read during on-demand content search (2 MiB).
pub const DEFAULT_MAX_GREP_FILE_SIZE: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_SNIPPET_CHARS: usize = 160;
const BINARY_PROBE_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentMatch {
    pub line_no: usize,
    pub line_text: String,
}

#[derive(Clone, Debug)]
pub struct ContentSearchHit {
    pub hit: SearchHit,
    pub content: ContentMatch,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ContentSearchStats {
    pub candidates_considered: usize,
    pub files_read: usize,
    pub total_matches: usize,
}

/// Fast in-RAM check deciding whether an indexed entry is a searchable text file.
/// Skips directories, symlinks, compiled binaries, shared libraries, archives, media, and huge files.
#[inline]
pub fn is_searchable_text_entry(tf: TypeFlags, size: u64, max_size: u64) -> bool {
    if size == 0 || size > max_size {
        return false;
    }
    let skip_mask = TypeFlags::DIR
        .union(TypeFlags::LINK)
        .union(TypeFlags::LIB)
        .union(TypeFlags::ARCHIVE)
        .union(TypeFlags::MEDIA);
    if tf.intersects(skip_mask) {
        return false;
    }
    // Skip executable binaries unless they are also known scripts (e.g. `.sh`, `.py`).
    if tf.contains(TypeFlags::BIN) && !tf.contains(TypeFlags::SCRIPT) {
        return false;
    }
    true
}

/// Files read at a time when the order of the results must be exact.
const ORDERED_BATCH: usize = 1024;

/// Two-stage index-guided parallel content search:
/// 1. Uses `flocate`'s RAM index to filter by filename/type/dir/exclude and skip non-text/huge files.
/// 2. Scans clean directories first (Wave 1) and noisy directories second (Wave 2) in parallel with
///    SIMD `memchr`, stopping early once `max_results` is reached or `cancel` is signalled.
pub fn search_content_cancellable(
    index: &IndexFile,
    query: &Query,
    ctx: &SearchContext,
    cancel: Option<&AtomicBool>,
    max_results: Option<usize>,
    max_file_size: u64,
    enforce_visibility: bool,
) -> Option<(Vec<ContentSearchHit>, ContentSearchStats)> {
    // Stage 1: Filter candidate entries in RAM using the fast index search.
    let (candidate_hits, _) = search_index_cancellable(index, query, ctx, cancel, None)?;
    search_content_in(
        index,
        candidate_hits,
        query,
        cancel,
        max_results,
        max_file_size,
        enforce_visibility,
    )
}

/// Stage 2 of [`search_content_cancellable`]: search inside the files of already ranked hits.
pub fn search_content_in(
    index: &IndexFile,
    candidate_hits: Vec<SearchHit>,
    query: &Query,
    cancel: Option<&AtomicBool>,
    max_results: Option<usize>,
    max_file_size: u64,
    enforce_visibility: bool,
) -> Option<(Vec<ContentSearchHit>, ContentSearchStats)> {
    let pattern = query.content_query.as_deref()?.trim();
    if pattern.is_empty() {
        return Some((Vec::new(), ContentSearchStats::default()));
    }

    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if is_cancelled() {
        return None;
    }

    let entries = index.entries();
    let dirs = index.dirs();

    // Filter out non-text & oversized files in RAM, splitting into clean (Wave 1) vs noisy (Wave 2).
    let mut clean_wave: Vec<SearchHit> = Vec::new();
    let mut noisy_wave: Vec<SearchHit> = Vec::new();

    for hit in candidate_hits {
        let Some(entry) = entries.get(hit.entry_idx as usize) else {
            continue;
        };
        if !is_searchable_text_entry(TypeFlags(entry.type_flags), entry.size, max_file_size) {
            continue;
        }
        let noise = dirs
            .get(entry.dir_id as usize)
            .map(|d| d.noise_level)
            .unwrap_or(0);
        if noise >= 2 && query.sort == SortOrder::Best {
            noisy_wave.push(hit);
        } else {
            clean_wave.push(hit);
        }
    }

    let candidates_considered = clean_wave.len() + noisy_wave.len();
    let files_read = AtomicUsize::new(0);
    let found_count = AtomicUsize::new(0);

    let needle = CompiledNeedle::new(pattern);

    // Wave 1: Clean directories first so relevant user/system files are found immediately.
    // Best-match order is approximate, so one scan may stop anywhere. In the other orders the first
    // results must really be the first: read whole batches in order until there are enough.
    let (batch, batch_limit) = match query.sort {
        SortOrder::Best => (clean_wave.len().max(1), max_results),
        SortOrder::Changed | SortOrder::Size => (ORDERED_BATCH, None),
    };
    let mut results = Vec::new();
    for part in clean_wave.chunks(batch) {
        if max_results.is_some_and(|lim| results.len() >= lim) {
            break;
        }
        results.extend(scan_wave(
            index,
            part,
            &needle,
            max_file_size as usize,
            cancel,
            batch_limit,
            enforce_visibility,
            &found_count,
            &files_read,
        )?);
    }

    // Wave 2: Noisy directories (`.git`, `node_modules`, `target`) only if more results are needed.
    let need_more = max_results.is_none_or(|lim| found_count.load(Ordering::Relaxed) < lim);
    if need_more && !noisy_wave.is_empty() {
        let wave2 = scan_wave(
            index,
            &noisy_wave,
            &needle,
            max_file_size as usize,
            cancel,
            max_results,
            enforce_visibility,
            &found_count,
            &files_read,
        )?;
        results.extend(wave2);
    }

    if is_cancelled() {
        return None;
    }

    // Sort deterministically by filename/context/noise score DESC, then entry_idx ASC.
    results.par_sort_unstable_by(|a, b| a.hit.cmp_rank(&b.hit, query.sort));

    if let Some(lim) = max_results {
        results.truncate(lim);
    }

    let total_matches = results.len();
    Some((
        results,
        ContentSearchStats {
            candidates_considered,
            files_read: files_read.load(Ordering::Relaxed),
            total_matches,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
fn scan_wave(
    index: &IndexFile,
    wave: &[SearchHit],
    needle: &CompiledNeedle,
    max_bytes: usize,
    cancel: Option<&AtomicBool>,
    max_results: Option<usize>,
    enforce_visibility: bool,
    found_count: &AtomicUsize,
    files_read: &AtomicUsize,
) -> Option<Vec<ContentSearchHit>> {
    if wave.is_empty() {
        return Some(Vec::new());
    }
    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let entries = index.entries();

    // Process in chunks so early-stop checks are tight while keeping high rayon parallelism.
    let hits: Vec<ContentSearchHit> = wave
        .par_chunks(64)
        .flat_map_iter(|chunk| {
            let mut local = Vec::new();
            let mut path_buf = Vec::with_capacity(256);
            let mut file_buf = Vec::new();
            let mut vis = VisibilityChecker::default();

            for &hit in chunk {
                if is_cancelled() {
                    break;
                }
                if let Some(lim) = max_results {
                    if found_count.load(Ordering::Relaxed) >= lim {
                        break;
                    }
                }
                let Some(entry) = entries.get(hit.entry_idx as usize) else {
                    continue;
                };
                if index.full_path_into(entry, &mut path_buf).is_none() {
                    continue;
                }
                if enforce_visibility && !vis.is_visible(index, entry, &path_buf) {
                    continue;
                }

                let fs_path = Path::new(OsStr::from_bytes(&path_buf));
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(fs_path)
                else {
                    continue;
                };
                if !file.metadata().is_ok_and(|m| m.file_type().is_file()) {
                    continue;
                }

                file_buf.clear();
                let limit_read = (entry.size as usize).min(max_bytes);
                file_buf.reserve(limit_read.min(64 * 1024));
                let Ok(_) = file.take(max_bytes as u64).read_to_end(&mut file_buf) else {
                    continue;
                };

                files_read.fetch_add(1, Ordering::Relaxed);
                if file_buf.is_empty() {
                    continue;
                }

                // Skip binary files quickly via NUL-byte probe.
                let probe_len = file_buf.len().min(BINARY_PROBE_BYTES);
                if memchr(0, &file_buf[..probe_len]).is_some() {
                    continue;
                }

                if let Some(cm) = needle.find_first_match(&file_buf) {
                    found_count.fetch_add(1, Ordering::Relaxed);
                    local.push(ContentSearchHit { hit, content: cm });
                }
            }

            local
        })
        .collect();

    if is_cancelled() { None } else { Some(hits) }
}

/// Which bytes of `line` belong to an occurrence of the text that a content search looks for.
pub fn content_marks(line: &str, pattern: &str) -> Vec<bool> {
    let mut marks = vec![false; line.len()];
    let needle = pattern.trim().to_lowercase();
    if needle.is_empty() {
        return marks;
    }
    // Lower case can have another length, so remember where each byte came from.
    let mut lower = String::with_capacity(line.len());
    let mut origin = Vec::with_capacity(line.len());
    for (at, ch) in line.char_indices() {
        for l in ch.to_lowercase() {
            lower.push(l);
            origin.extend(std::iter::repeat_n((at, at + ch.len_utf8()), l.len_utf8()));
        }
    }
    for (at, found) in lower.match_indices(&needle) {
        let (start, _) = origin[at];
        let (_, end) = origin[at + found.len() - 1];
        marks[start..end].fill(true);
    }
    marks
}

pub(crate) struct CompiledNeedle {
    lower_bytes: Vec<u8>,
    is_ascii: bool,
    first_lo: u8,
    first_hi: u8,
}

impl CompiledNeedle {
    pub(crate) fn new(pattern: &str) -> Self {
        let is_ascii = pattern.is_ascii();
        let lower_bytes = if is_ascii {
            pattern
                .as_bytes()
                .iter()
                .map(|b| b.to_ascii_lowercase())
                .collect()
        } else {
            pattern.to_lowercase().into_bytes()
        };
        let first_lo = lower_bytes.first().copied().unwrap_or(0);
        let first_hi = first_lo.to_ascii_uppercase();
        Self {
            lower_bytes,
            is_ascii,
            first_lo,
            first_hi,
        }
    }

    /// Whether a single line contains the pattern, by the same rules as [`Self::find_first_match`].
    pub(crate) fn matches_line(&self, line: &[u8]) -> bool {
        if self.lower_bytes.is_empty() {
            return false;
        }
        if self.is_ascii {
            return find_ascii_ci(line, &self.lower_bytes, self.first_lo, self.first_hi).is_some();
        }
        memmem::find(line, &self.lower_bytes).is_some()
            || (!line.is_ascii()
                && memmem::find(
                    String::from_utf8_lossy(line).to_lowercase().as_bytes(),
                    &self.lower_bytes,
                )
                .is_some())
    }

    fn find_first_match(&self, haystack: &[u8]) -> Option<ContentMatch> {
        let nlen = self.lower_bytes.len();
        if nlen == 0 || haystack.len() < nlen {
            return None;
        }

        let owned_text: String;
        let (search_buf, pos): (&[u8], usize) = if self.is_ascii {
            let p = find_ascii_ci(haystack, &self.lower_bytes, self.first_lo, self.first_hi)?;
            (haystack, p)
        } else {
            // For non-ASCII UTF-8 needles, check exact first, then lowercase fallback.
            if let Some(p) = memmem::find(haystack, &self.lower_bytes) {
                (haystack, p)
            } else {
                owned_text = String::from_utf8_lossy(haystack).to_lowercase();
                let p = memmem::find(owned_text.as_bytes(), &self.lower_bytes)?;
                (owned_text.as_bytes(), p)
            }
        };

        let clamped_pos = pos.min(search_buf.len());
        let line_no = 1 + memchr_iter(b'\n', &search_buf[..clamped_pos]).count();

        let line_start = search_buf[..clamped_pos]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let line_end = memchr(b'\n', &search_buf[clamped_pos..])
            .map(|rel| clamped_pos + rel)
            .unwrap_or(search_buf.len());

        let mut raw_line = &search_buf[line_start..line_end];
        if raw_line.ends_with(b"\r") {
            raw_line = &raw_line[..raw_line.len() - 1];
        }
        // Trim leading indentation for clean display snippet
        while raw_line.first().is_some_and(|b| *b == b' ' || *b == b'\t') {
            raw_line = &raw_line[1..];
        }
        // Cap raw slice generously (at most 4 bytes per UTF-8 char), then truncate cleanly by chars.
        let safe_raw = &raw_line[..raw_line.len().min(MAX_SNIPPET_CHARS * 4)];
        let spaced: Vec<u8> = safe_raw
            .iter()
            .map(|&b| if b == b'\t' { b' ' } else { b })
            .collect();
        let mut line_text = sanitize_for_terminal(&spaced);
        if line_text.chars().count() > MAX_SNIPPET_CHARS {
            line_text = line_text.chars().take(MAX_SNIPPET_CHARS).collect();
        }

        Some(ContentMatch { line_no, line_text })
    }
}

/// SIMD-accelerated ASCII case-insensitive substring search using `memchr2`.
fn find_ascii_ci(
    haystack: &[u8],
    lower_needle: &[u8],
    first_lo: u8,
    first_hi: u8,
) -> Option<usize> {
    let nlen = lower_needle.len();
    if haystack.len() < nlen {
        return None;
    }
    let limit = haystack.len() - nlen;
    let mut offset = 0usize;

    while offset <= limit {
        let rel = if first_lo == first_hi {
            memchr(first_lo, &haystack[offset..=limit])?
        } else {
            memchr2(first_lo, first_hi, &haystack[offset..=limit])?
        };
        let pos = offset + rel;
        if haystack[pos..pos + nlen]
            .iter()
            .zip(lower_needle.iter())
            .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return Some(pos);
        }
        offset = pos + 1;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::index::walker::build_full_index;
    use std::fs::{self, File};
    use std::io::Write;

    #[test]
    fn ascii_ci_simd_finds_line_number_and_snippet() {
        let needle = CompiledNeedle::new("worker_processes");
        let data = b"# nginx config\nuser www-data;\n\tWorker_Processes\tauto;\nerror_log /var/log/nginx.log;\n";
        let m = needle.find_first_match(data).unwrap();
        assert_eq!(m.line_no, 3);
        assert_eq!(m.line_text, "Worker_Processes auto;");
    }

    #[test]
    fn non_ascii_ci_computes_accurate_line_number_after_expanding_utf8() {
        // `İ` (2 bytes) lowercases to `i\u{307}` (3 bytes), shifting byte offsets vs raw haystack.
        let data = "line1 İİİİİ\nline2\n  SÖKORD här\nline4\n".as_bytes();
        let needle = CompiledNeedle::new("sökord");
        let m = needle.find_first_match(data).unwrap();
        assert_eq!(m.line_no, 3);
        assert!(m.line_text.contains("sökord"), "snippet: {}", m.line_text);
    }

    #[test]
    fn marks_every_occurrence_in_a_line() {
        let marked = |line: &str, pattern: &str| {
            let marks = content_marks(line, pattern);
            line.char_indices()
                .map(|(i, c)| if marks[i] { c } else { '.' })
                .collect::<String>()
        };
        assert_eq!(marked("listen LISTEN 80", "listen"), "listen.LISTEN...");
        assert_eq!(marked("İİ SÖKORD", "sökord"), "...SÖKORD");
        assert_eq!(marked("abc", "x"), "...");
        assert_eq!(marked("abc", " "), "...");
    }

    #[test]
    fn skips_binaries_and_finds_text_matches_via_index() {
        let dir = std::env::temp_dir().join(format!("flocate-grep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("root");
        fs::create_dir_all(root.join("etc/nginx")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::create_dir_all(root.join("bin")).unwrap();

        let mut f1 = File::create(root.join("etc/nginx/nginx.conf")).unwrap();
        f1.write_all(b"events {}\nhttp {\n    listen 8080;\n}\n")
            .unwrap();

        let mut f2 = File::create(root.join("bin/prog.bin")).unwrap();
        f2.write_all(b"\x7fELF\x00listen 8080\x00").unwrap();

        let db = dir.join("index.floc");
        let cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
        build_full_index(&cfg).unwrap();

        let idx = IndexFile::open(&db).unwrap();
        let q = Query::parse_str("@conf /listen 8080");
        assert_eq!(q.content_query.as_deref(), Some("listen 8080"));

        let ctx = SearchContext::current();
        let (hits, stats) = search_content_cancellable(
            &idx,
            &q,
            &ctx,
            None,
            Some(50),
            DEFAULT_MAX_GREP_FILE_SIZE,
            false,
        )
        .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content.line_no, 3);
        assert!(hits[0].content.line_text.contains("listen 8080;"));
        assert!(stats.files_read >= 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
