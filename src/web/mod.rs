use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::classify::TypeFlags;
use crate::config::{APP_VERSION, RuntimeConfig};
use crate::editor::open_in_gui_editor;
use crate::index::format::IndexFile;
use crate::index::walker::{UpdateReason, update_index};
use crate::output::{exists_lstat, format_bytes, format_timestamp_local, sanitize_for_terminal};
use crate::search::content::{DEFAULT_MAX_GREP_FILE_SIZE, search_content_cancellable};
use crate::search::matcher::{MatchMode, highlight_positions};
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, search_index_cancellable};
use crate::security::VisibilityChecker;
use crate::tui::preview::build_preview_at_line;

const INDEX_HTML: &str = include_str!("index.html");
const LOGO_FULL_SVG: &str = include_str!("logo-full.svg");
const LOGO_SVG: &str = include_str!("logo.svg");
const ICON_SVG: &str = include_str!("icon.svg");
const MAX_WEB_HITS: usize = 250;
const WEB_TOP_K: usize = 500;
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_HTTP_HEADER_BYTES: u64 = 16 * 1024;

type IndexFingerprint = (u64, i64, i64, u64); // (inode, mtime_sec, mtime_nsec, file_len)

#[derive(Clone, Debug)]
pub struct WebServerOptions {
    pub bind: String,
    pub port: u16,
    pub open_browser: bool,
    pub no_check: bool,
    pub enforce_visibility: bool,
    pub is_system: bool,
}

struct LoadedIndex {
    index: Option<Arc<IndexFile>>,
    fingerprint: Option<IndexFingerprint>,
}

struct WebState {
    cfg: RuntimeConfig,
    opts: WebServerOptions,
    allowed_hosts: Vec<String>,
    loaded: RwLock<LoadedIndex>,
    pinned_system: bool,
}

impl WebState {
    fn new(
        cfg: RuntimeConfig,
        opts: WebServerOptions,
        preopened: Option<IndexFile>,
    ) -> Self {
        let pinned_system = preopened.is_some();
        let (index, fingerprint) = if let Some(idx) = preopened {
            (Some(Arc::new(idx)), None)
        } else {
            load_index_with_fingerprint(&cfg.db_path)
        };

        let mut allowed_hosts = vec![
            "127.0.0.1".to_string(),
            "localhost".to_string(),
            "[::1]".to_string(),
        ];
        if !allowed_hosts.contains(&opts.bind) {
            allowed_hosts.push(opts.bind.clone());
        }

        Self {
            cfg,
            opts,
            allowed_hosts,
            loaded: RwLock::new(LoadedIndex { index, fingerprint }),
            pinned_system,
        }
    }

    /// Return current `IndexFile`, hot-reloading transparently if `index.floc` was atomically replaced.
    fn current_index(&self) -> Option<Arc<IndexFile>> {
        if !self.pinned_system {
            let cur_fp = file_fingerprint(&self.cfg.db_path);
            let needs_reload = {
                let guard = self.loaded.read().unwrap();
                guard.fingerprint != cur_fp
            };
            if needs_reload {
                let (new_idx, new_fp) = load_index_with_fingerprint(&self.cfg.db_path);
                let mut guard = self.loaded.write().unwrap();
                guard.index = new_idx;
                guard.fingerprint = new_fp;
            }
        }
        self.loaded.read().unwrap().index.clone()
    }

    fn force_reload(&self) {
        if self.pinned_system {
            return;
        }
        let (new_idx, new_fp) = load_index_with_fingerprint(&self.cfg.db_path);
        let mut guard = self.loaded.write().unwrap();
        guard.index = new_idx;
        guard.fingerprint = new_fp;
    }

    fn is_host_allowed(&self, host_header: Option<&str>) -> bool {
        let Some(raw) = host_header else {
            return true;
        };
        let host = strip_port(raw.trim()).to_ascii_lowercase();
        self.allowed_hosts.iter().any(|a| a == &host)
    }
}

fn file_fingerprint(path: &PathBuf) -> Option<IndexFingerprint> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len()))
}

fn load_index_with_fingerprint(
    path: &PathBuf,
) -> (Option<Arc<IndexFile>>, Option<IndexFingerprint>) {
    let fp = file_fingerprint(path);
    match IndexFile::open(path) {
        Ok(idx) => (Some(Arc::new(idx)), fp),
        Err(_) => (None, fp),
    }
}

/// Start the localhost HTTP server for the Web UI.
pub fn run_web_server(
    cfg: RuntimeConfig,
    opts: WebServerOptions,
    preopened: Option<IndexFile>,
) -> Result<(), String> {
    if cfg.is_root {
        return Err(
            "Refusing to run the unauthenticated Web UI as root. Start it as an unprivileged user (optionally with --system)."
                .to_string(),
        );
    }

    let addr = format!("{}:{}", opts.bind, opts.port);
    let listener = TcpListener::bind(&addr)
        .map_err(|e| format!("Failed to bind web server on {addr}: {e}"))?;

    let display_host = if opts.bind == "0.0.0.0" {
        "127.0.0.1"
    } else {
        opts.bind.as_str()
    };
    let url = format!("http://{display_host}:{}", opts.port);

    eprintln!("flocate {APP_VERSION} Web UI listening on {url}");
    eprintln!("Press Ctrl+C to stop.");

    if opts.open_browser {
        if let Ok(mut child) = Command::new("xdg-open").arg(&url).spawn() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    let state = Arc::new(WebState::new(cfg, opts, preopened));
    let active_conns = Arc::new(AtomicUsize::new(0));

    struct ConnGuard(Arc<AtomicUsize>);
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else {
            continue;
        };
        let prev = active_conns.fetch_add(1, Ordering::Relaxed);
        if prev >= MAX_CONCURRENT_CONNS {
            active_conns.fetch_sub(1, Ordering::Relaxed);
            let _ = write_response(
                &mut stream,
                "503 Service Unavailable",
                "application/json; charset=utf-8",
                br#"{"error":"Too many concurrent connections"}"#,
            );
            continue;
        }
        let st = Arc::clone(&state);
        let guard = ConnGuard(Arc::clone(&active_conns));
        thread::spawn(move || {
            let _guard = guard;
            let _ = handle_connection(stream, &st);
        });
    }

    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
}

fn handle_connection(mut stream: TcpStream, state: &WebState) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let Some(req) = parse_http_request(&mut stream)? else {
        return Ok(());
    };

    // DNS rebinding guard: only accept loopback / configured Host headers.
    if !state.is_host_allowed(req.headers.get("host").map(String::as_str)) {
        return write_response(
            &mut stream,
            "403 Forbidden",
            "application/json; charset=utf-8",
            br#"{"error":"Forbidden Host header"}"#,
        );
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes())
        }
        ("GET", "/logo-full.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", LOGO_FULL_SVG.as_bytes())
        }
        ("GET", "/logo.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", LOGO_SVG.as_bytes())
        }
        ("GET", "/icon.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", ICON_SVG.as_bytes())
        }
        ("GET", "/api/stats") => {
            let body = handle_api_stats(state);
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        ("GET", "/api/search") => {
            let params = parse_query_params(&req.query);
            let body = handle_api_search(state, &params);
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        ("GET", "/api/preview") => {
            let params = parse_query_params(&req.query);
            let (status, body) = handle_api_preview(state, &params);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        ("POST", "/api/open") => {
            let has_header = req
                .headers
                .get("x-flocate-action")
                .is_some_and(|v| v.trim() == "1");
            if !has_header {
                return write_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"error":"Missing X-Flocate-Action header"}"#,
                );
            }
            let params = parse_query_params(&req.query);
            let (status, body) = handle_api_open(state, &params);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        ("POST", "/api/reindex") => {
            // CSRF protection: require custom header that browsers never send cross-origin.
            let has_header = req
                .headers
                .get("x-flocate-action")
                .is_some_and(|v| v.trim() == "1");
            if !has_header {
                return write_response(
                    &mut stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    br#"{"error":"Missing X-Flocate-Action header"}"#,
                );
            }
            let (status, body) = handle_api_reindex(state);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        _ => write_response(
            &mut stream,
            "404 Not Found",
            "application/json; charset=utf-8",
            br#"{"error":"Not found"}"#,
        ),
    }
}

fn parse_http_request(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_HTTP_HEADER_BYTES));
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        return Ok(None);
    };

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut headers = HashMap::new();
    let mut line = String::new();
    let mut header_count = 0usize;
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if header_count > 64 {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    // Drain tiny request body if present (e.g. POST with small Content-Length).
    if let Some(cl) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        let to_read = cl.min(8192);
        let mut sink = vec![0u8; to_read];
        let _ = reader.read_exact(&mut sink);
    }

    Ok(Some(HttpRequest {
        method: method.to_string(),
        path,
        query,
        headers,
    }))
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn handle_api_stats(state: &WebState) -> String {
    let can_reindex = !state.pinned_system && (!state.opts.is_system || state.cfg.is_root);
    let Some(idx) = state.current_index() else {
        return format!(
            "{{\"ready\":false,\"version\":{},\"db_path\":{},\"can_reindex\":{},\"is_system\":{}}}",
            json_str(APP_VERSION),
            json_str(&state.cfg.db_path.display().to_string()),
            can_reindex,
            state.opts.is_system
        );
    };

    let h = idx.header();
    let roots: Vec<String> = idx
        .roots()
        .into_iter()
        .map(|r| json_str(&sanitize_for_terminal(r)))
        .collect();

    format!(
        "{{\"ready\":true,\"version\":{},\"db_path\":{},\"entry_count\":{},\"dir_count\":{},\"size_bytes\":{},\"size_human\":{},\"created_at\":{},\"roots\":[{}],\"can_reindex\":{},\"is_system\":{}}}",
        json_str(APP_VERSION),
        json_str(&state.cfg.db_path.display().to_string()),
        h.entry_count,
        h.dir_count,
        h.file_len,
        json_str(&format_bytes(h.file_len)),
        json_str(&format_timestamp_local(h.created_at)),
        roots.join(","),
        can_reindex,
        state.opts.is_system
    )
}

fn handle_api_search(state: &WebState, params: &HashMap<String, String>) -> String {
    let Some(idx) = state.current_index() else {
        return r#"{"ready":false,"error":"No index found. Click Reindex or run `flocate --update`."}"#.to_string();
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
    if !type_param.is_empty() && !type_param.eq_ignore_ascii_case("all") {
        if let Some(tf) = TypeFlags::from_name(type_param) {
            query.type_filter = query.type_filter.union(tf);
        }
    }

    if query.is_empty() {
        return r#"{"ready":true,"elapsed_ms":0,"total_matches":0,"is_grep":false,"hits":[]}"#.to_string();
    }

    let ctx = SearchContext::current();
    let t0 = Instant::now();
    let entries = idx.entries();
    let dirs = idx.dirs();
    let enforce_vis = state.opts.enforce_visibility;
    let no_check = state.opts.no_check;

    let mut hits_json = Vec::new();
    let mut path_buf = Vec::with_capacity(256);
    let mut vis = VisibilityChecker::default();

    let (total_matches, files_scanned, is_grep) = if query.content_query.is_some() {
        let (content_hits, stats) = search_content_cancellable(
            &idx,
            &query,
            &ctx,
            None,
            Some(limit),
            DEFAULT_MAX_GREP_FILE_SIZE,
            enforce_vis,
        )
        .unwrap_or_default();

        for ch in content_hits {
            let Some(entry) = entries.get(ch.hit.entry_idx as usize) else {
                continue;
            };
            if idx.full_path_into(entry, &mut path_buf).is_none() {
                continue;
            }
            if enforce_vis && !vis.is_visible(&idx, entry, &path_buf) {
                continue;
            }
            hits_json.push(format_hit_json(
                &idx,
                dirs,
                ch.hit.entry_idx,
                entry,
                ch.hit.kind.label(),
                ch.hit.kind.tier(),
                &query,
                Some((ch.content.line_no, &ch.content.line_text)),
            ));
            if hits_json.len() >= limit {
                break;
            }
        }
        (stats.total_matches, Some(stats.files_read), true)
    } else {
        let (raw_hits, stats) =
            search_index_cancellable(&idx, &query, &ctx, None, Some(WEB_TOP_K))
                .unwrap_or_default();

        for hit in raw_hits {
            let Some(entry) = entries.get(hit.entry_idx as usize) else {
                continue;
            };
            if idx.full_path_into(entry, &mut path_buf).is_none() {
                continue;
            }
            if enforce_vis {
                if !vis.is_visible(&idx, entry, &path_buf) {
                    continue;
                }
            } else if !no_check && !exists_lstat(&path_buf) {
                continue;
            }
            hits_json.push(format_hit_json(
                &idx,
                dirs,
                hit.entry_idx,
                entry,
                hit.kind.label(),
                hit.kind.tier(),
                &query,
                None,
            ));
            if hits_json.len() >= limit {
                break;
            }
        }
        (stats.total_matches, None, false)
    };

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let scanned_field = match files_scanned {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    };

    format!(
        "{{\"ready\":true,\"elapsed_ms\":{elapsed_ms:.2},\"total_matches\":{total_matches},\"files_scanned\":{scanned_field},\"is_grep\":{is_grep},\"hits\":[{}]}}",
        hits_json.join(",")
    )
}

#[allow(clippy::too_many_arguments)]
fn format_hit_json(
    idx: &IndexFile,
    dirs: &[crate::index::format::DirRecord],
    entry_idx: u32,
    entry: &crate::index::format::EntryRecord,
    kind_label: &str,
    tier: u8,
    query: &Query,
    grep: Option<(usize, &str)>,
) -> String {
    let dir_bytes = idx.dir_path(entry.dir_id).unwrap_or(b"");
    let name_bytes = idx.entry_name(entry).unwrap_or(b"");
    let noise = dirs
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
        "{{\"id\":{entry_idx},\"dir\":{},\"name\":{},\"path\":{},\"badge\":{},\"noise\":{noise},\"kind\":{},\"tier\":{tier},\"highlights\":[{}],\"line_no\":{line_no_json},\"snippet\":{snippet_json}}}",
        json_str(&dir_str),
        json_str(&name_str),
        json_str(&full_str),
        json_str(badge),
        json_str(kind_label),
        hl_indices.join(",")
    )
}

fn handle_api_preview(
    state: &WebState,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    let Some(idx) = state.current_index() else {
        return ("404 Not Found", r#"{"error":"Index not loaded"}"#.to_string());
    };
    let Some(id) = params.get("id").and_then(|v| v.parse::<u32>().ok()) else {
        return ("400 Bad Request", r#"{"error":"Missing or invalid id"}"#.to_string());
    };
    let focus_line = params.get("line").and_then(|v| v.parse::<usize>().ok());

    let Some(entry) = idx.entries().get(id as usize) else {
        return ("404 Not Found", r#"{"error":"Entry not found"}"#.to_string());
    };
    let mut path_buf = Vec::with_capacity(256);
    if idx.full_path_into(entry, &mut path_buf).is_none() {
        return ("404 Not Found", r#"{"error":"Path unavailable"}"#.to_string());
    }

    if state.opts.enforce_visibility {
        let mut vis = VisibilityChecker::default();
        if !vis.is_visible(&idx, entry, &path_buf) {
            return ("403 Forbidden", r#"{"error":"Permission denied"}"#.to_string());
        }
    }

    let preview = build_preview_at_line(&path_buf, TypeFlags(entry.type_flags), focus_line);
    let meta_json: Vec<String> = preview.metadata_lines.iter().map(|s| json_str(s)).collect();
    let lines_json: Vec<String> = preview.body_lines.iter().map(|s| json_str(s)).collect();
    let hl_json = match preview.highlight_body_line {
        Some(i) => i.to_string(),
        None => "null".to_string(),
    };

    (
        "200 OK",
        format!(
            "{{\"title\":{},\"metadata\":[{}],\"lines\":[{}],\"highlight_line\":{hl_json}}}",
            json_str(&preview.body_title),
            meta_json.join(","),
            lines_json.join(",")
        ),
    )
}

fn handle_api_open(
    state: &WebState,
    params: &HashMap<String, String>,
) -> (&'static str, String) {
    if state.cfg.is_root {
        return (
            "403 Forbidden",
            r#"{"error":"Opening a graphical editor as root is disabled."}"#.to_string(),
        );
    }
    let Some(idx) = state.current_index() else {
        return ("404 Not Found", r#"{"error":"Index not loaded"}"#.to_string());
    };
    let Some(id) = params.get("id").and_then(|v| v.parse::<u32>().ok()) else {
        return ("400 Bad Request", r#"{"error":"Missing or invalid id"}"#.to_string());
    };
    let focus_line = params.get("line").and_then(|v| v.parse::<usize>().ok());

    let Some(entry) = idx.entries().get(id as usize) else {
        return ("404 Not Found", r#"{"error":"Entry not found"}"#.to_string());
    };
    if TypeFlags(entry.type_flags).contains(TypeFlags::DIR) {
        return (
            "400 Bad Request",
            r#"{"error":"Only files can be opened in the editor."}"#.to_string(),
        );
    }

    let mut path_buf = Vec::with_capacity(256);
    if idx.full_path_into(entry, &mut path_buf).is_none() {
        return ("404 Not Found", r#"{"error":"Path unavailable"}"#.to_string());
    }

    if state.opts.enforce_visibility {
        let mut vis = VisibilityChecker::default();
        if !vis.is_visible(&idx, entry, &path_buf) {
            return ("403 Forbidden", r#"{"error":"Permission denied"}"#.to_string());
        }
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

fn handle_api_reindex(state: &WebState) -> (&'static str, String) {
    if state.pinned_system || (state.opts.is_system && !state.cfg.is_root) {
        return (
            "403 Forbidden",
            r#"{"error":"Reindexing the shared system index requires root."}"#.to_string(),
        );
    }
    match update_index(&state.cfg, false) {
        Ok(stats) => {
            state.force_reload();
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

fn byte_marks_to_utf16_indices(raw_bytes: &[u8], marks: &[bool]) -> Vec<usize> {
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

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        if let Some(end) = host.find(']') {
            return &host[..=end];
        }
        return host;
    }
    match host.split_once(':') {
        Some((h, _)) => h,
        None => host,
    }
}

pub fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_url_query_params() {
        let m = parse_query_params("q=etc+ngnix+%2Flisten%2080&mode=exact&type=conf");
        assert_eq!(m.get("q").map(String::as_str), Some("etc ngnix /listen 80"));
        assert_eq!(m.get("mode").map(String::as_str), Some("exact"));
        assert_eq!(m.get("type").map(String::as_str), Some("conf"));
    }

    #[test]
    fn escapes_json_strings_safely() {
        assert_eq!(json_str("a\"b\\c\nd\x01"), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }

    #[test]
    fn host_guard_allows_loopback_and_rejects_external() {
        let cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                enforce_visibility: false,
                is_system: false,
            },
            None,
        );
        assert!(st.is_host_allowed(Some("127.0.0.1:7878")));
        assert!(st.is_host_allowed(Some("localhost:7878")));
        assert!(st.is_host_allowed(Some("[::1]:7878")));
        assert!(!st.is_host_allowed(Some("evil.example.com:7878")));
    }

    #[test]
    fn web_api_stats_search_grep_preview_and_reindex() {
        let base = std::env::temp_dir().join(format!("flocate-web-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let db = base.join("index.floc");
        fs::create_dir_all(root.join("etc/nginx")).unwrap();
        fs::write(
            root.join("etc/nginx/nginx.conf"),
            "events {}\nhttp {\n    listen 8080;\n}\n",
        )
        .unwrap();

        let cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                enforce_visibility: false,
                is_system: false,
            },
            None,
        );

        // Before indexing: ready=false
        assert!(handle_api_stats(&st).contains("\"ready\":false"));

        // Reindex via API
        let (code, body) = handle_api_reindex(&st);
        assert_eq!(code, "200 OK");
        assert!(body.contains("\"ok\":true"), "body: {body}");

        // Stats now ready=true
        let stats = handle_api_stats(&st);
        assert!(stats.contains("\"ready\":true"), "stats: {stats}");

        // Filename typo search
        let res = handle_api_search(&st, &parse_query_params("q=ngnix&type=conf&mode=typo"));
        assert!(res.contains("nginx.conf"), "res: {res}");

        // Content grep search via `/listen 8080`
        let grep_res = handle_api_search(&st, &parse_query_params("q=@conf+%2Flisten+8080"));
        assert!(grep_res.contains("\"is_grep\":true"), "grep: {grep_res}");
        assert!(grep_res.contains("\"line_no\":3"), "grep: {grep_res}");

        // Preview entry with focus line
        let idx = st.current_index().unwrap();
        let entry_id = idx
            .entries()
            .iter()
            .position(|e| idx.entry_name(e) == Some(b"nginx.conf"))
            .unwrap();
        let (pcode, pbody) = handle_api_preview(
            &st,
            &parse_query_params(&format!("id={entry_id}&line=3")),
        );
        assert_eq!(pcode, "200 OK");
        assert!(pbody.contains("Contents (line 3)"), "preview: {pbody}");
        assert!(pbody.contains("listen 8080;"), "preview: {pbody}");

        // Open endpoint rejects missing id and directories, and opens regular files
        let (mcode, _) = handle_api_open(&st, &parse_query_params(""));
        assert_eq!(mcode, "400 Bad Request");

        let dir_id = idx
            .entries()
            .iter()
            .position(|e| idx.entry_name(e) == Some(b"nginx"))
            .unwrap();
        let (dcode, dbody) = handle_api_open(&st, &parse_query_params(&format!("id={dir_id}")));
        assert_eq!(dcode, "400 Bad Request");
        assert!(dbody.contains("Only files"), "dir open: {dbody}");

        let mut open_cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
        open_cfg.editor.gui = Some("true".to_string());
        let open_st = WebState::new(
            open_cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                enforce_visibility: false,
                is_system: false,
            },
            None,
        );
        let (ocode, obody) = handle_api_open(
            &open_st,
            &parse_query_params(&format!("id={entry_id}&line=3")),
        );
        assert_eq!(ocode, "200 OK", "open file: {obody}");
        assert!(obody.contains("\"ok\":true"), "open file: {obody}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn utf16_highlight_indices_match_non_ascii_filenames() {
        // "åäö_config.toml": 'å','ä','ö' are 2 UTF-8 bytes each (6 bytes) -> 3 UTF-16 code units.
        let name = "åäö_config.toml".as_bytes();
        let q = Query::parse_str("config");
        let marks = highlight_positions(name, &q.terms);
        let u16_indices = byte_marks_to_utf16_indices(name, &marks);
        // UTF-16 positions of "config" in "åäö_config.toml" are 4..10
        assert_eq!(u16_indices, vec![4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn refuses_unauthenticated_web_server_as_root() {
        let mut cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        cfg.is_root = true;
        let res = run_web_server(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 0,
                open_browser: false,
                no_check: false,
                enforce_visibility: false,
                is_system: false,
            },
            None,
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("root"));
    }
}
