use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Instant;

use crate::classify::TypeFlags;
use crate::config::APP_VERSION;
use crate::editor::{open_folder, open_in_gui_editor};
use crate::index::format::{EntryRecord, IndexFile};
use crate::index::walker::{UpdateReason, update_index};
use crate::output::{format_bytes, sanitize_for_terminal};
use crate::search::content::DEFAULT_MAX_GREP_FILE_SIZE;
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchMode, highlight_positions};
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit};
use crate::search::set::{HitVerifier, IndexSet};
use crate::tui::preview::{TextView, build_preview};
use crate::usage::{MAX_ROWS, Measure, parent_path};

use super::http::{json_str, parse_query_params, percent_encode, query_param_bytes};
use super::{MAX_WEB_HITS, WEB_TOP_K, WebState};

pub(super) fn handle_api_stats(state: &WebState) -> String {
    let can_reindex = !state.opts.is_system;
    let Some(set) = state.current_set() else {
        return format!(
            "{{\"ready\":false,\"version\":{},\"db_path\":{},\"can_reindex\":{can_reindex}}}",
            json_str(APP_VERSION),
            json_str(&state.cfg.db_path.display().to_string()),
        );
    };
    let counts = set.counts();

    format!(
        "{{\"ready\":true,\"version\":{},\"db_path\":{},\"entry_count\":{},\"dir_count\":{},\"size_human\":{},\"updated\":{},\"scope\":{},\"can_reindex\":{can_reindex}}}",
        json_str(APP_VERSION),
        json_str(&state.cfg.db_path.display().to_string()),
        counts.entries,
        counts.dirs,
        json_str(&format_bytes(set.file_bytes())),
        json_str(&set.updated_label()),
        json_str(set.scope_label()),
    )
}

pub(super) fn handle_api_search(state: &WebState, params: &HashMap<String, String>) -> String {
    let Some((index_number, set)) = state.current() else {
        return r#"{"ready":false,"error":"No index found. Click Update index or run `flocate --update`."}"#.to_string();
    };

    let raw_q = params.get("q").map(String::as_str).unwrap_or("");
    let type_param = params.get("type").map(String::as_str).unwrap_or("");
    let mode_param = params.get("mode").map(String::as_str).unwrap_or("broad");
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(MAX_WEB_HITS)
        .clamp(1, MAX_WEB_HITS);

    let mut query = Query::parse_str(raw_q);
    if let Some(mode) = MatchMode::from_name(mode_param) {
        query.match_mode = mode;
    }
    if let Some(sort) = params.get("sort").and_then(|s| SortOrder::from_name(s)) {
        query.sort = sort;
    }
    let problem_json = query
        .problem
        .as_deref()
        .map_or("null".to_string(), json_str);
    if !type_param.is_empty() && !type_param.eq_ignore_ascii_case("all") {
        if let Some(tf) = TypeFlags::from_name(type_param) {
            query.type_filter = query.type_filter.union(tf);
        }
    }

    if query.is_empty() {
        return format!(
            "{{\"ready\":true,\"elapsed_ms\":0,\"total_matches\":0,\"is_grep\":false,\"problem\":{problem_json},\"hits\":[]}}"
        );
    }

    let ctx = SearchContext::current();
    let t0 = Instant::now();

    let mut hits_json = Vec::new();
    let mut path_buf = Vec::with_capacity(256);

    let (total_matches, files_scanned, is_grep) = if query.content_query.is_some() {
        let (content_hits, stats) = set
            .search_content(&query, &ctx, None, Some(limit), DEFAULT_MAX_GREP_FILE_SIZE)
            .unwrap_or_default();

        let mut verifier = HitVerifier::new(&set, true);
        for ch in &content_hits {
            let Some((idx, entry)) = verifier.verify(&ch.hit, &mut path_buf) else {
                continue;
            };
            let grep = Some((ch.content.line_no, ch.content.line_text.as_str()));
            hits_json.push(format_hit_json(idx, &ch.hit, entry, &query, grep));
        }
        (stats.total_matches, Some(stats.files_read), true)
    } else {
        let (raw_hits, total) = set
            .search(&query, &ctx, None, Some(WEB_TOP_K))
            .unwrap_or_default();

        let mut verifier = HitVerifier::new(&set, state.opts.no_check);
        for hit in &raw_hits {
            let Some((idx, entry)) = verifier.verify(hit, &mut path_buf) else {
                continue;
            };
            hits_json.push(format_hit_json(idx, hit, entry, &query, None));
            if hits_json.len() >= limit {
                break;
            }
        }
        (total, None, false)
    };

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // A content search stops reading files at the limit, so then there can be more matches.
    let limited = is_grep && total_matches >= limit;
    let scanned_field = match files_scanned {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    };

    format!(
        "{{\"ready\":true,\"elapsed_ms\":{elapsed_ms:.2},\"total_matches\":{total_matches},\"files_scanned\":{scanned_field},\"limited\":{limited},\"index\":{index_number},\"is_grep\":{is_grep},\"problem\":{problem_json},\"hits\":[{}]}}",
        hits_json.join(",")
    )
}

/// Id identifying an entry across both indexes; stays below 2^53, so JavaScript keeps it exact.
pub(super) fn encode_hit_id(source: u8, entry_idx: u32) -> u64 {
    (u64::from(source) << 32) | u64::from(entry_idx)
}

fn decode_hit_id(id: u64) -> Option<(u8, u32)> {
    Some((u8::try_from(id >> 32).ok()?, id as u32))
}

fn format_hit_json(
    idx: &IndexFile,
    hit: &SearchHit,
    entry: &EntryRecord,
    query: &Query,
    grep: Option<(usize, &str)>,
) -> String {
    let dir_bytes = idx.dir_path(entry.dir_id).unwrap_or(b"");
    let name_bytes = idx.entry_name(entry).unwrap_or(b"");
    let id = encode_hit_id(hit.source, hit.entry_idx);
    let (kind_label, tier) = (hit.kind.label(), hit.kind.tier());
    let noise = idx
        .dirs()
        .get(entry.dir_id as usize)
        .map(|d| d.noise_level)
        .unwrap_or(0);
    let tf = TypeFlags(entry.type_flags);
    let badge = tf.primary_badge().trim();

    let mut dir_str = sanitize_for_terminal(dir_bytes);
    if dir_bytes != b"/" && !dir_bytes.ends_with(b"/") {
        dir_str.push('/');
    }
    let name_str = sanitize_for_terminal(name_bytes);
    let full_str = format!("{dir_str}{name_str}");

    let detail_json = query
        .detail()
        .map_or("null".to_string(), |d| json_str(&d.format(hit.value)));
    let marks = highlight_positions(name_bytes, &query.terms);
    let hl_indices: Vec<String> = byte_marks_to_utf16_indices(name_bytes, &marks)
        .into_iter()
        .map(|i| i.to_string())
        .collect();

    let (line_no_json, snippet_json) = match grep {
        Some((ln, snip)) => (ln.to_string(), json_str(snip)),
        None => ("null".to_string(), "null".to_string()),
    };

    format!(
        "{{\"id\":{id},\"dir\":{},\"name\":{},\"path\":{},\"badge\":{},\"noise\":{noise},\"kind\":{},\"tier\":{tier},\"detail\":{detail_json},\"highlights\":[{}],\"line_no\":{line_no_json},\"snippet\":{snippet_json}}}",
        json_str(&dir_str),
        json_str(&name_str),
        json_str(&full_str),
        json_str(badge),
        json_str(kind_label),
        hl_indices.join(",")
    )
}

/// Resolve the `id` parameter to an entry the user may see, along with its full path.
fn resolve_requested_entry(
    set: &IndexSet,
    params: &HashMap<String, String>,
) -> Result<(TypeFlags, Vec<u8>), (&'static str, String)> {
    let Some((source, entry_idx)) = params
        .get("id")
        .and_then(|v| v.parse::<u64>().ok())
        .and_then(decode_hit_id)
    else {
        return Err((
            "400 Bad Request",
            r#"{"error":"Missing or invalid id"}"#.to_string(),
        ));
    };
    if set.entry(source, entry_idx).is_none() {
        return Err((
            "404 Not Found",
            r#"{"error":"Entry not found"}"#.to_string(),
        ));
    }
    let mut path = Vec::with_capacity(256);
    match HitVerifier::new(set, true).verify_id(source, entry_idx, &mut path) {
        Some((_, entry)) => Ok((TypeFlags(entry.type_flags), path)),
        None => Err((
            "403 Forbidden",
            r#"{"error":"Permission denied"}"#.to_string(),
        )),
    }
}

/// Lines sent per preview request. The page asks for more when scrolling.
const PREVIEW_CHUNK_LINES: usize = 500;

/// Metadata and a part of the contents of an entry, with the numbers of all lines that match the content
/// search in `q`. The part starts at line `from`, or else surrounds `line` or the first match.
/// All line numbers are 1-based.
pub(super) fn handle_api_preview(
    state: &WebState,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    let set = match state.set_of_request(params) {
        Ok(set) => set,
        Err(response) => return response,
    };
    let (type_flags, path_buf) = match resolve_requested_entry(&set, params) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let preview = build_preview(&path_buf, type_flags);
    let query = Query::parse_str(params.get("q").map_or("", String::as_str));
    let text = TextView::load(&path_buf, query.content_query.as_deref());

    let contents = match &text {
        Some(text) => {
            let number = |key: &str| params.get(key).and_then(|v| v.parse::<usize>().ok());
            let count = text.line_count();
            let start = match number("from") {
                Some(from) => from.saturating_sub(1),
                None => number("line")
                    .or(text.matches.first().map(|m| m + 1))
                    .unwrap_or(1)
                    .min(count)
                    .saturating_sub(PREVIEW_CHUNK_LINES / 2),
            }
            .min(count);
            let end = start.saturating_add(PREVIEW_CHUNK_LINES).min(count);
            let lines: Vec<String> = (start..end).map(|i| json_str(&text.line(i))).collect();
            let matches: Vec<String> = text.matches.iter().map(|m| (m + 1).to_string()).collect();
            format!(
                "\"lines\":[{}],\"first_line\":{},\"line_count\":{count},\"matches\":[{}],\"truncated\":{}",
                lines.join(","),
                start + 1,
                matches.join(","),
                text.truncated
            )
        }
        None => {
            let lines: Vec<String> = preview.body_lines.iter().map(|s| json_str(s)).collect();
            format!(
                "\"lines\":[{}],\"first_line\":null,\"matches\":[]",
                lines.join(",")
            )
        }
    };
    let meta_json: Vec<String> = preview.metadata_lines.iter().map(|s| json_str(s)).collect();
    (
        "200 OK",
        format!(
            "{{\"title\":{},\"metadata\":[{}],{contents}}}",
            json_str(&preview.body_title),
            meta_json.join(",")
        ),
    )
}

/// The space taken by what is in a directory. The directory is `path`, or the folder of the search result with
/// the number `id`, or else where indexing started. One that is not in the index, e.g. since it has been
/// removed, gives the closest one above it and `moved`. `path=top` is the overview of file systems.
pub(super) fn handle_api_usage(state: &WebState, query: &str) -> (&'static str, String) {
    let params = parse_query_params(query);
    let Some((index_number, set)) = state.current() else {
        return (
            "200 OK",
            r#"{"error":"There is no index yet. Update the index first."}"#.to_string(),
        );
    };
    let usage = set.usage();
    let measure = if params.get("by").is_some_and(|v| v == "size") {
        Measure::Size
    } else {
        Measure::Disk
    };
    let largest = params.get("files").is_some_and(|v| v == "1");
    let view = |path: Option<&[u8]>| usage.view(&set, path, largest, measure, MAX_ROWS);

    // File names need not be valid text, so paths are passed as bytes.
    let path = query_param_bytes(query, "path").unwrap_or_default();
    let found = if params.contains_key("id") {
        let hit = state
            .set_of_request(&params)
            .and_then(|of_hit| resolve_requested_entry(&of_hit, &params));
        match hit {
            Ok((tf, path)) if tf.contains(TypeFlags::DIR) => view(Some(&path)),
            Ok((_, path)) => parent_path(&path).and_then(|p| view(Some(p))),
            Err(response) => return response,
        }
    } else if path == b"top" {
        view(None)
    } else if !path.is_empty() {
        usage.nearest_view(&set, Some(&path), largest, measure)
    } else {
        None
    };
    let Some(view) = found.or_else(|| view(usage.start(&set).as_deref())) else {
        return (
            "404 Not Found",
            r#"{"error":"This folder is not in the index."}"#.to_string(),
        );
    };

    let moved = !path.is_empty() && path != b"top" && view.path.as_ref() != Some(&path);
    let address = |path: Option<&[u8]>| json_str(&path.map_or("top".to_string(), percent_encode));
    let rows: Vec<String> = view
        .rows
        .iter()
        .map(|row| {
            format!(
                "{{\"id\":{},\"name\":{},\"path\":{},\"address\":{},\"badge\":{},\"amount\":{},\"share\":{:.4},\"note\":{},\"can_enter\":{}}}",
                row.entry.map_or("null".to_string(), |(source, idx)| encode_hit_id(source, idx).to_string()),
                json_str(&(sanitize_for_terminal(&row.name) + row.slash())),
                json_str(&sanitize_for_terminal(&row.path)),
                address(Some(&row.path)),
                json_str(row.type_flags.primary_badge().trim()),
                json_str(&format_bytes(row.totals.get(measure))),
                row.share(&view),
                json_str(&row.note()),
                row.can_enter,
            )
        })
        .collect();
    let body = format!(
        "{{\"index\":{index_number},\"title\":{},\"address\":{},\"up\":{},\"is_top\":{},\"moved\":{moved},\"total\":{},\"updated\":{},\"rest\":{},\"rows\":[{}]}}",
        json_str(&view.title()),
        address(view.path.as_deref()),
        view.up
            .as_ref()
            .map_or("null".to_string(), |up| address(up.as_deref())),
        view.path.is_none(),
        json_str(&view.total.describe()),
        json_str(&set.updated_label()),
        view.rest
            .describe(measure)
            .map_or("null".to_string(), |r| json_str(&r)),
        rows.join(",")
    );
    ("200 OK", body)
}

/// Open the file with the number `id` in the editor, or with `folder=1` its folder in the file manager. Places
/// in the disk usage view that have no number are given as `path` instead, and can only be opened as folders.
pub(super) fn handle_api_open(state: &WebState, query: &str) -> (&'static str, String) {
    let params = &parse_query_params(query);
    if state.cfg.is_root {
        return (
            "403 Forbidden",
            r#"{"error":"Opening a graphical editor as root is disabled."}"#.to_string(),
        );
    }
    let set = match state.set_of_request(params) {
        Ok(set) => set,
        Err(response) => return response,
    };
    let as_folder = params.get("folder").is_some_and(|v| v == "1");
    let place =
        query_param_bytes(query, "path").filter(|_| as_folder && !params.contains_key("id"));
    let (type_flags, path_buf) = match place {
        // Only directories that are in the index and that the user may see.
        Some(path)
            if set
                .usage()
                .view(&set, Some(&path), false, Measure::Disk, 0)
                .is_some() =>
        {
            (TypeFlags::DIR, path)
        }
        Some(_) => {
            return (
                "404 Not Found",
                r#"{"error":"This folder is not in the index."}"#.to_string(),
            );
        }
        None => match resolve_requested_entry(&set, params) {
            Ok(found) => found,
            Err(response) => return response,
        },
    };
    if as_folder {
        let is_dir = type_flags.contains(TypeFlags::DIR);
        return match open_folder(Path::new(OsStr::from_bytes(&path_buf)), is_dir) {
            Ok(folder) => {
                let shown = sanitize_for_terminal(folder.as_os_str().as_bytes());
                (
                    "200 OK",
                    format!("{{\"ok\":true,\"folder\":{}}}", json_str(&shown)),
                )
            }
            Err(msg) => (
                "500 Internal Server Error",
                format!("{{\"error\":{}}}", json_str(&msg)),
            ),
        };
    }
    let focus_line = params.get("line").and_then(|v| v.parse::<usize>().ok());
    if type_flags.contains(TypeFlags::DIR) {
        return (
            "400 Bad Request",
            r#"{"error":"Only files can be opened in the editor."}"#.to_string(),
        );
    }

    let fs_path = Path::new(OsStr::from_bytes(&path_buf));
    match open_in_gui_editor(&state.cfg.editor, fs_path, focus_line) {
        Ok(editor) => (
            "200 OK",
            format!("{{\"ok\":true,\"editor\":{}}}", json_str(&editor)),
        ),
        Err(msg) => {
            let status = if msg.contains("Only files") {
                "400 Bad Request"
            } else {
                "500 Internal Server Error"
            };
            (status, format!("{{\"error\":{}}}", json_str(&msg)))
        }
    }
}

pub(super) fn handle_api_reindex(state: &WebState) -> (&'static str, String) {
    if state.opts.is_system {
        return (
            "403 Forbidden",
            r#"{"error":"Reindexing the shared system index requires root."}"#.to_string(),
        );
    }
    match update_index(&state.cfg, false) {
        Ok(stats) => {
            state.reload_own(true);
            let mode = match stats.reason {
                UpdateReason::Incremental => "incremental",
                _ => "full",
            };
            (
                "200 OK",
                format!(
                    "{{\"ok\":true,\"mode\":{},\"entry_count\":{},\"dir_count\":{},\"elapsed_ms\":{}}}",
                    json_str(mode),
                    stats.entry_count,
                    stats.dir_count,
                    stats.elapsed_ms
                ),
            )
        }
        Err(e) => (
            "500 Internal Server Error",
            format!("{{\"error\":{}}}", json_str(&e.to_string())),
        ),
    }
}

pub(super) fn byte_marks_to_utf16_indices(raw_bytes: &[u8], marks: &[bool]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut byte_pos = 0usize;
    let mut utf16_pos = 0usize;

    for chunk in raw_bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let blen = ch.len_utf8();
            let marked = marks
                .get(byte_pos..byte_pos + blen)
                .is_some_and(|s| s.iter().any(|&m| m));
            let emitted_u16 = if ch.is_control() {
                if (ch as u32) <= 0xff { 4 } else { 1 }
            } else {
                ch.len_utf16()
            };
            if marked {
                for off in 0..emitted_u16 {
                    out.push(utf16_pos + off);
                }
            }
            byte_pos += blen;
            utf16_pos += emitted_u16;
        }
        let inv = chunk.invalid();
        if !inv.is_empty() {
            let blen = inv.len();
            let marked = marks
                .get(byte_pos..byte_pos + blen)
                .is_some_and(|s| s.iter().any(|&m| m));
            if marked {
                out.push(utf16_pos);
            }
            byte_pos += blen;
            utf16_pos += 1; // U+FFFD
        }
    }
    out
}
