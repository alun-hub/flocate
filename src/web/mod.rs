use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::classify::TypeFlags;
use crate::config::{APP_VERSION, RuntimeConfig};
use crate::editor::{open_folder, open_in_gui_editor};
use crate::index::format::{EntryRecord, IndexFile, ensure_safe_parent_dir};
use crate::index::walker::{UpdateReason, update_index};
use crate::output::{format_bytes, sanitize_for_terminal};
use crate::search::content::DEFAULT_MAX_GREP_FILE_SIZE;
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchMode, highlight_positions};
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit};
use crate::search::set::{HitVerifier, IndexSet};
use crate::system_index::{Fingerprint, SystemIndexWatcher, fingerprint};
use crate::tui::preview::{TextView, build_preview};
use crate::usage::{MAX_ROWS, Measure, parent_path};

const INDEX_HTML: &str = include_str!("index.html");
const LOGO_FULL_SVG: &str = include_str!("logo-full.svg");
const LOGO_SVG: &str = include_str!("logo.svg");
const ICON_SVG: &str = include_str!("icon.svg");
const FONT_SANS: &[u8] = include_bytes!("fonts/cantarell.woff2");
const FONT_MONO: &[u8] = include_bytes!("fonts/adwaita-mono-regular.woff2");
const FONT_MONO_BOLD: &[u8] = include_bytes!("fonts/adwaita-mono-bold.woff2");
const MAX_WEB_HITS: usize = 250;
const WEB_TOP_K: usize = 500;
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_HTTP_HEADER_BYTES: u64 = 16 * 1024;
const SESSION_COOKIE_NAME: &str = "flocate_session";

const LOGIN_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Sign in to flocate</title>
  <link rel="icon" type="image/svg+xml" href="/icon.svg">
  <script>
    let chosen = null;
    try { chosen = localStorage.getItem("flocate-theme"); } catch { /* storage is blocked */ }
    // A link to a search keeps its part after #, which the browser does not send.
    window.addEventListener("DOMContentLoaded", () => {
      document.querySelector("form").action = "/auth" + location.hash;
    });
    const dark = chosen ? chosen === "dark" : window.matchMedia("(prefers-color-scheme: dark)").matches;
    document.documentElement.dataset.theme = dark ? "dark" : "light";
  </script>
  <style>
    @font-face { font-family: "Cantarell Web"; src: url("/fonts/cantarell.woff2") format("woff2"); font-weight: 100 800; }
    :root { color-scheme: light; --paper: #ffffff; --ink: #202124; --ink-soft: #5f6368; --edge: #dadce0; --accent: #1a73e8; --on-accent: #ffffff; --lift: 0 1px 6px rgb(32 33 36 / .28); }
    :root[data-theme="dark"] { color-scheme: dark; --paper: #1b1d22; --ink: #e6edf3; --ink-soft: #9aa7b8; --edge: #3a4250; --accent: #58a6ff; --on-accent: #11161d; --lift: 0 1px 6px rgb(0 0 0 / .5); }
    * { box-sizing: border-box; }
    body {
      margin: 0; padding: clamp(32px, 11vh, 120px) clamp(20px, 7vw, 112px);
      font: 400 17px/1.45 "Cantarell Web", Cantarell, system-ui, sans-serif;
      background: var(--paper); color: var(--ink);
    }
    main { max-width: 640px; margin: 0 auto; }
    .logo { display: block; width: 240px; margin: 0 0 32px -2px; }
    h1 { font-size: 24px; font-weight: 800; line-height: 1.25; margin: 0 0 8px; }
    p { color: var(--ink-soft); margin: 0 0 24px; }
    code { font-family: ui-monospace, monospace; color: var(--ink); }
    form {
      display: flex; align-items: center; gap: 8px; height: 56px; padding: 0 8px 0 24px;
      border: 1px solid var(--edge); border-radius: 999px;
    }
    form:hover, form:focus-within { box-shadow: var(--lift); }
    input { flex: 1; min-width: 0; border: 0; outline: 0; background: none; color: inherit; font: inherit; }
    input::placeholder { color: var(--ink-soft); opacity: 1; }
    button {
      border: 0; border-radius: 999px; padding: 6px 16px; cursor: pointer;
      background: var(--accent); color: var(--on-accent); font: inherit; font-weight: 600;
    }
    button:hover { filter: brightness(1.1); }
    button:focus-visible { outline: 3px solid var(--accent); outline-offset: 2px; }
  </style>
</head>
<body>
  <main>
    <img src="/logo.svg" alt="flocate" class="logo">
    <h1>Open the link from your terminal</h1>
    <p><code>flocate --web</code> prints a link that signs you in. You can also paste the token at the end of that link here.</p>
    <form method="POST" action="/auth">
      <input type="password" name="token" placeholder="Token" aria-label="Token" autocomplete="off" required autofocus>
      <button type="submit">Sign in</button>
    </form>
  </main>
</body>
</html>"#;

#[derive(Clone, Debug)]
pub struct WebServerOptions {
    pub bind: String,
    pub port: u16,
    pub open_browser: bool,
    pub no_check: bool,
    /// Search only the shared system index.
    pub is_system: bool,
}

/// Replaced indexes that are kept, since a page can show results from before an update.
const KEPT_SETS: usize = 4;

struct LoadedIndex {
    set: Arc<IndexSet>,
    /// Of the user's own index.
    fingerprint: Option<Fingerprint>,
    /// Number of `set`. Ids of results are only valid together with it.
    number: u64,
    /// Earlier sets, the latest last.
    earlier: Vec<(u64, Arc<IndexSet>)>,
}

impl LoadedIndex {
    fn replace(&mut self, set: IndexSet) {
        let old = std::mem::replace(&mut self.set, Arc::new(set));
        self.earlier.push((self.number, old));
        if self.earlier.len() > KEPT_SETS {
            self.earlier.remove(0);
        }
        self.number += 1;
    }
}

struct WebState {
    cfg: RuntimeConfig,
    opts: WebServerOptions,
    allowed_hosts: Vec<String>,
    loaded: RwLock<LoadedIndex>,
    system_watcher: Mutex<Option<SystemIndexWatcher>>,
    auth_token: String,
}

impl WebState {
    fn new(
        cfg: RuntimeConfig,
        opts: WebServerOptions,
        shared: Option<Arc<IndexFile>>,
        system_watcher: Option<SystemIndexWatcher>,
        auth_token: String,
    ) -> Self {
        let (own, fingerprint) = if opts.is_system {
            (None, None)
        } else {
            load_index_with_fingerprint(&cfg.db_path)
        };
        let set = Arc::new(IndexSet::new(own, shared));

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
            loaded: RwLock::new(LoadedIndex { set, fingerprint, number: 1, earlier: Vec::new() }),
            system_watcher: Mutex::new(system_watcher),
            auth_token,
        }
    }

    /// The indexes to search and their number, after loading those that have been replaced. `None` if
    /// there is nothing to search.
    fn current(&self) -> Option<(u64, Arc<IndexSet>)> {
        self.reload_own(false);
        // Held until the index is in use, so that a request never continues with the older one.
        let mut watcher = self.system_watcher.lock().unwrap();
        if let Some(system) = watcher.as_mut().and_then(SystemIndexWatcher::newer) {
            let mut loaded = self.loaded.write().unwrap();
            let set = loaded.set.with_system(Arc::new(system));
            loaded.replace(set);
        }
        drop(watcher);
        let loaded = self.loaded.read().unwrap();
        (!loaded.set.is_empty()).then(|| (loaded.number, Arc::clone(&loaded.set)))
    }

    fn current_set(&self) -> Option<Arc<IndexSet>> {
        self.current().map(|(_, set)| set)
    }

    /// The indexes that the results with the number in `index` came from. The same id can be another file
    /// after an update, so the current ones must not be used instead.
    fn set_of_request(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<Arc<IndexSet>, (&'static str, String)> {
        let Some(number) = params.get("index").and_then(|v| v.parse::<u64>().ok()) else {
            return Err(("400 Bad Request", r#"{"error":"Missing or invalid index number"}"#.to_string()));
        };
        let loaded = self.loaded.read().unwrap();
        if loaded.number == number {
            return Ok(Arc::clone(&loaded.set));
        }
        loaded.earlier.iter().find(|(n, _)| *n == number).map(|(_, set)| Arc::clone(set)).ok_or_else(|| {
            ("410 Gone", r#"{"error":"The index has been updated. Search again."}"#.to_string())
        })
    }

    /// Load the user's own index if its file has changed, or anyway if `force` is set.
    fn reload_own(&self, force: bool) {
        if self.opts.is_system {
            return;
        }
        let changed = |loaded: &LoadedIndex| force || loaded.fingerprint != file_fingerprint(&self.cfg.db_path);
        if !changed(&self.loaded.read().unwrap()) {
            return;
        }
        let mut loaded = self.loaded.write().unwrap();
        if !changed(&loaded) {
            return; // another request was faster
        }
        let (own, fingerprint) = load_index_with_fingerprint(&self.cfg.db_path);
        let set = loaded.set.replace_own(own);
        loaded.replace(set);
        loaded.fingerprint = fingerprint;
    }

    fn is_host_allowed(&self, host_header: Option<&str>) -> bool {
        let Some(raw) = host_header else {
            return false;
        };
        let host = strip_port(raw.trim()).to_ascii_lowercase();
        self.allowed_hosts.iter().any(|a| a == &host)
    }

    fn is_valid_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.auth_token.as_bytes(), candidate.trim().as_bytes())
    }

    fn is_authenticated(&self, req: &HttpRequest) -> bool {
        if let Some(hdr) = req.headers.get("x-flocate-token") {
            if self.is_valid_token(hdr) {
                return true;
            }
        }
        if let Some(cookie_hdr) = req.headers.get("cookie") {
            for part in cookie_hdr.split(';') {
                if let Some((k, v)) = part.trim().split_once('=') {
                    if k.trim() == SESSION_COOKIE_NAME && self.is_valid_token(v) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn generate_auth_token() -> Result<String, String> {
    let mut urandom = File::open("/dev/urandom")
        .map_err(|e| format!("Failed to open /dev/urandom for Web UI auth token: {e}"))?;
    let mut bytes = [0u8; 32];
    urandom
        .read_exact(&mut bytes)
        .map_err(|e| format!("Failed to read random bytes for Web UI auth token: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_token_file(db_path: &Path, token: &str) -> Option<PathBuf> {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".web-token");
    let dest = PathBuf::from(os);
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if ensure_safe_parent_dir(parent).is_err() {
        return None;
    }
    let tmp = parent.join(format!(".flocate-web-token.tmp.{}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(token.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    if fs::rename(&tmp, &dest).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    Some(dest)
}

fn is_loopback_bind(bind: &str) -> bool {
    let trimmed = bind.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn file_fingerprint(path: &PathBuf) -> Option<Fingerprint> {
    Some(fingerprint(&fs::metadata(path).ok()?))
}

pub(crate) fn load_index_with_fingerprint(
    path: &PathBuf,
) -> (Option<Arc<IndexFile>>, Option<Fingerprint>) {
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
    shared: Option<Arc<IndexFile>>,
    system_watcher: Option<SystemIndexWatcher>,
) -> Result<(), String> {
    if cfg.is_root {
        return Err(
            "Refusing to run the Web UI as root, since it could then serve every file on this computer. Run `flocate --web` without sudo (it includes the system index), or use `sudo flocate` in the terminal."
                .to_string(),
        );
    }

    if !is_loopback_bind(&opts.bind) {
        return Err(format!(
            "Refusing to bind unencrypted Web UI on non-loopback address '{}'. Bind to 127.0.0.1 or ::1 (use an SSH tunnel for remote access).",
            opts.bind
        ));
    }

    let auth_token = generate_auth_token()?;
    let token_file = write_token_file(&cfg.db_path, &auth_token);

    let addr = format!("{}:{}", opts.bind, opts.port);
    let listener = TcpListener::bind(&addr)
        .map_err(|e| format!("Failed to bind web server on {addr}: {e}"))?;

    let url = format!("http://{}:{}/?token={auth_token}", opts.bind, opts.port);

    eprintln!("flocate {APP_VERSION} Web UI listening on {url}");
    if let Some(ref tf) = token_file {
        eprintln!("Session token saved (0600): {}", tf.display());
    }
    eprintln!("Press Ctrl+C to stop.");

    if opts.open_browser {
        if let Ok(mut child) = Command::new("xdg-open").arg(&url).spawn() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    let state = Arc::new(WebState::new(cfg, opts, shared, system_watcher, auth_token));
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
    body: String,
}

enum ParseOutcome {
    Empty,
    Request(HttpRequest),
    BadRequest,
    TooLarge,
}

fn handle_connection(mut stream: TcpStream, state: &WebState) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let req = match parse_http_request(&mut stream)? {
        ParseOutcome::Empty => return Ok(()),
        ParseOutcome::BadRequest => {
            return write_response(
                &mut stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                br#"{"error":"Malformed HTTP request"}"#,
            );
        }
        ParseOutcome::TooLarge => {
            return write_response(
                &mut stream,
                "431 Request Header Fields Too Large",
                "application/json; charset=utf-8",
                br#"{"error":"Request headers too large"}"#,
            );
        }
        ParseOutcome::Request(r) => r,
    };

    // DNS rebinding guard: require a valid loopback Host header (fail-closed).
    if !state.is_host_allowed(req.headers.get("host").map(String::as_str)) {
        return write_response(
            &mut stream,
            "403 Forbidden",
            "application/json; charset=utf-8",
            br#"{"error":"Forbidden Host header"}"#,
        );
    }

    match (req.method.as_str(), req.path.as_str()) {
        // Static logos and fonts (needed on both login and main views).
        ("GET", "/logo-full.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", LOGO_FULL_SVG.as_bytes())
        }
        ("GET", "/logo.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", LOGO_SVG.as_bytes())
        }
        ("GET", "/icon.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", ICON_SVG.as_bytes())
        }
        ("GET", "/fonts/cantarell.woff2") => {
            write_response(&mut stream, "200 OK", "font/woff2", FONT_SANS)
        }
        ("GET", "/fonts/adwaita-mono-regular.woff2") => {
            write_response(&mut stream, "200 OK", "font/woff2", FONT_MONO)
        }
        ("GET", "/fonts/adwaita-mono-bold.woff2") => {
            write_response(&mut stream, "200 OK", "font/woff2", FONT_MONO_BOLD)
        }
        ("POST", "/auth") => {
            let params = parse_query_params(&req.body);
            if let Some(tok) = params.get("token") {
                if state.is_valid_token(tok) {
                    return write_auth_redirect(&mut stream, &state.auth_token);
                }
            }
            write_response(
                &mut stream,
                "401 Unauthorized",
                "text/html; charset=utf-8",
                LOGIN_HTML.as_bytes(),
            )
        }
        ("GET", "/") | ("GET", "/index.html") => {
            let params = parse_query_params(&req.query);
            if let Some(tok) = params.get("token") {
                if state.is_valid_token(tok) {
                    return write_auth_redirect(&mut stream, &state.auth_token);
                }
            }
            if !state.is_authenticated(&req) {
                return write_response(
                    &mut stream,
                    "401 Unauthorized",
                    "text/html; charset=utf-8",
                    LOGIN_HTML.as_bytes(),
                );
            }
            write_response(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes())
        }
        ("GET", "/api/stats") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let body = handle_api_stats(state);
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        ("GET", "/api/search") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let params = parse_query_params(&req.query);
            let body = handle_api_search(state, &params);
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", body.as_bytes())
        }
        ("GET", "/api/preview") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let params = parse_query_params(&req.query);
            let (status, body) = handle_api_preview(state, &params);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        ("GET", "/api/usage") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let (status, body) = handle_api_usage(state, &req.query);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        ("POST", "/api/open") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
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
            let (status, body) = handle_api_open(state, &req.query);
            write_response(&mut stream, status, "application/json; charset=utf-8", body.as_bytes())
        }
        ("POST", "/api/reindex") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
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

fn parse_http_request(stream: &mut TcpStream) -> std::io::Result<ParseOutcome> {
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_HTTP_HEADER_BYTES));
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(ParseOutcome::Empty);
    }
    if !request_line.ends_with('\n') {
        return Ok(ParseOutcome::TooLarge);
    }

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(ParseOutcome::BadRequest);
    };
    let Some(target) = parts.next() else {
        return Ok(ParseOutcome::BadRequest);
    };
    if parts.next().is_none() {
        return Ok(ParseOutcome::BadRequest);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut headers = HashMap::new();
    let mut line = String::new();
    let mut header_count = 0usize;
    let mut saw_header_end = false;
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            saw_header_end = true;
            break;
        }
        if !line.ends_with('\n') {
            return Ok(ParseOutcome::TooLarge);
        }
        header_count += 1;
        if header_count > 64 {
            return Ok(ParseOutcome::TooLarge);
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            // Reject duplicate Host headers to prevent Host header confusion.
            if key == "host" && headers.contains_key("host") {
                return Ok(ParseOutcome::BadRequest);
            }
            headers.insert(key, v.trim().to_string());
        } else {
            return Ok(ParseOutcome::BadRequest);
        }
    }

    if !saw_header_end {
        if reader.get_ref().limit() == 0 {
            return Ok(ParseOutcome::TooLarge);
        }
        return Ok(ParseOutcome::BadRequest);
    }

    // Read small request body if present (e.g. `POST /auth` form body).
    let mut body = String::new();
    if let Some(cl) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        let to_read = cl.min(4096);
        let mut buf = vec![0u8; to_read];
        if reader.read_exact(&mut buf).is_ok() {
            body = String::from_utf8_lossy(&buf).into_owned();
        }
    }

    Ok(ParseOutcome::Request(HttpRequest {
        method: method.to_string(),
        path,
        query,
        headers,
        body,
    }))
}

fn write_unauthorized_json(stream: &mut TcpStream) -> std::io::Result<()> {
    write_response(
        stream,
        "401 Unauthorized",
        "application/json; charset=utf-8",
        br#"{"error":"Authentication required"}"#,
    )
}

fn write_auth_redirect(stream: &mut TcpStream, token: &str) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 302 Found\r\n\
         Location: /\r\n\
         Set-Cookie: {SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/\r\n\
         Content-Length: 0\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    stream.flush()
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
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; font-src 'self'; form-action 'self'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn handle_api_stats(state: &WebState) -> String {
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

fn handle_api_search(state: &WebState, params: &HashMap<String, String>) -> String {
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
    let problem_json = query.problem.as_deref().map_or("null".to_string(), json_str);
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
fn encode_hit_id(source: u8, entry_idx: u32) -> u64 {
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

    let detail_json = query.detail().map_or("null".to_string(), |d| json_str(&d.format(hit.value)));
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
        return Err(("400 Bad Request", r#"{"error":"Missing or invalid id"}"#.to_string()));
    };
    if set.entry(source, entry_idx).is_none() {
        return Err(("404 Not Found", r#"{"error":"Entry not found"}"#.to_string()));
    }
    let mut path = Vec::with_capacity(256);
    match HitVerifier::new(set, true).verify_id(source, entry_idx, &mut path) {
        Some((_, entry)) => Ok((TypeFlags(entry.type_flags), path)),
        None => Err(("403 Forbidden", r#"{"error":"Permission denied"}"#.to_string())),
    }
}

/// Lines sent per preview request. The page asks for more when scrolling.
const PREVIEW_CHUNK_LINES: usize = 500;

/// Metadata and a part of the contents of an entry, with the numbers of all lines that match the content
/// search in `q`. The part starts at line `from`, or else surrounds `line` or the first match.
/// All line numbers are 1-based.
fn handle_api_preview(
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
            format!("\"lines\":[{}],\"first_line\":null,\"matches\":[]", lines.join(","))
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
fn handle_api_usage(state: &WebState, query: &str) -> (&'static str, String) {
    let params = parse_query_params(query);
    let Some((index_number, set)) = state.current() else {
        return ("200 OK", r#"{"error":"There is no index yet. Update the index first."}"#.to_string());
    };
    let usage = set.usage();
    let measure = if params.get("by").is_some_and(|v| v == "size") { Measure::Size } else { Measure::Disk };
    let largest = params.get("files").is_some_and(|v| v == "1");
    let view = |path: Option<&[u8]>| usage.view(&set, path, largest, measure, MAX_ROWS);

    // File names need not be valid text, so paths are passed as bytes.
    let path = query_param_bytes(query, "path").unwrap_or_default();
    let found = if params.contains_key("id") {
        let hit = state.set_of_request(&params).and_then(|of_hit| resolve_requested_entry(&of_hit, &params));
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
        return ("404 Not Found", r#"{"error":"This folder is not in the index."}"#.to_string());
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
        view.up.as_ref().map_or("null".to_string(), |up| address(up.as_deref())),
        view.path.is_none(),
        json_str(&view.total.describe()),
        json_str(&set.updated_label()),
        view.rest.describe(measure).map_or("null".to_string(), |r| json_str(&r)),
        rows.join(",")
    );
    ("200 OK", body)
}

/// Open the file with the number `id` in the editor, or with `folder=1` its folder in the file manager. Places
/// in the disk usage view that have no number are given as `path` instead, and can only be opened as folders.
fn handle_api_open(state: &WebState, query: &str) -> (&'static str, String) {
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
    let place = query_param_bytes(query, "path").filter(|_| as_folder && !params.contains_key("id"));
    let (type_flags, path_buf) = match place {
        // Only directories that are in the index and that the user may see.
        Some(path) if set.usage().view(&set, Some(&path), false, Measure::Disk, 0).is_some() => {
            (TypeFlags::DIR, path)
        }
        Some(_) => {
            return ("404 Not Found", r#"{"error":"This folder is not in the index."}"#.to_string());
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
                ("200 OK", format!("{{\"ok\":true,\"folder\":{}}}", json_str(&shown)))
            }
            Err(msg) => ("500 Internal Server Error", format!("{{\"error\":{}}}", json_str(&msg))),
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

fn handle_api_reindex(state: &WebState) -> (&'static str, String) {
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

/// The value of a parameter as it is, also when it is not valid text.
fn query_param_bytes(query: &str, key: &str) -> Option<Vec<u8>> {
    query.split('&').filter_map(|pair| pair.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| percent_decode_bytes(v))
}

/// Keeps `/`, so that paths stay readable in the address of the page.
pub(crate) fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

pub(crate) fn percent_decode_bytes(input: &str) -> Vec<u8> {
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
    out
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
    use crate::search::set::{SOURCE_OWN, SOURCE_SHARED};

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
    fn host_guard_allows_loopback_and_rejects_external_or_missing() {
        let cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
            "test-secret-token".into(),
        );
        assert!(st.is_host_allowed(Some("127.0.0.1:7878")));
        assert!(st.is_host_allowed(Some("localhost:7878")));
        assert!(st.is_host_allowed(Some("[::1]:7878")));
        assert!(!st.is_host_allowed(Some("evil.example.com:7878")));
        assert!(!st.is_host_allowed(None));
    }

    #[test]
    fn session_auth_validates_cookie_and_header() {
        let cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
            "s3cr3t-token".into(),
        );

        let mk_req = |headers: HashMap<String, String>| HttpRequest {
            method: "GET".into(),
            path: "/api/stats".into(),
            query: String::new(),
            headers,
            body: String::new(),
        };

        assert!(!st.is_authenticated(&mk_req(HashMap::new())));

        let mut h_cookie = HashMap::new();
        h_cookie.insert("cookie".into(), "foo=bar; flocate_session=s3cr3t-token".into());
        assert!(st.is_authenticated(&mk_req(h_cookie)));

        let mut h_bad = HashMap::new();
        h_bad.insert("cookie".into(), "flocate_session=wrong".into());
        assert!(!st.is_authenticated(&mk_req(h_bad)));

        let mut h_hdr = HashMap::new();
        h_hdr.insert("x-flocate-token".into(), "s3cr3t-token".into());
        assert!(st.is_authenticated(&mk_req(h_hdr)));
    }

    #[test]
    fn usage_follows_folders_with_any_name() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("flocate-web-du-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let odd = base.join(std::ffi::OsString::from_vec(b"root/a&b \xff%41".to_vec()));
        fs::create_dir_all(&odd).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(odd.join("big"), vec![1; 3000]).unwrap();
        fs::write(base.join("root/small"), vec![1; 1000]).unwrap();
        let cfg = RuntimeConfig::resolve(Some(base.join("index.floc")), vec![base.join("root")], Some(2));
        update_index(&cfg, true).unwrap();
        let opts = WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 7878,
            open_browser: false,
            no_check: false,
            is_system: false,
        };
        let st = WebState::new(cfg, opts, None, None, "test-token".into());
        let field = |body: &str, key: &str| -> String {
            let rest = body.split_once(&format!("\"{key}\":")).unwrap().1;
            rest.trim_start_matches('"').split(['"', ',']).next().unwrap().to_string()
        };

        let (status, start) = handle_api_usage(&st, "by=size");
        assert_eq!(status, "200 OK");
        assert!(start.contains("\"share\":0.7500") && start.contains("\"amount\":\"1000 B\""), "{start}");
        let first_row = start.split_once("\"rows\":").unwrap().1;
        let address = field(first_row, "address");
        assert!(address.ends_with("/root/a%26b%20%FF%2541"), "{address}");

        let (_, sub) = handle_api_usage(&st, &format!("by=size&path={address}"));
        assert!(sub.contains("\"name\":\"big\""), "{sub}");
        assert_eq!(field(&sub, "up"), field(&start, "address"));
        // A result of a search leads to the folder it is in.
        let id = field(sub.split_once("\"rows\":").unwrap().1, "id");
        assert_eq!(handle_api_usage(&st, &format!("by=size&index=1&id={id}")).1, sub);

        let (_, files) = handle_api_usage(&st, "files=1");
        assert!(files.contains("/big\"") && files.contains("\"name\":\"small\""), "{files}");
        let (_, top) = handle_api_usage(&st, "path=top");
        assert!(top.contains("\"is_top\":true") && top.contains("\"up\":null"), "{top}");
        // Roots have no number, so their folders are opened by path. Others are refused before anything starts.
        assert!(top.contains("\"id\":null"), "{top}");
        if !st.cfg.is_root {
            for path in ["/nowhere", "/", &format!("{address}/big")] {
                let (code, _) = handle_api_open(&st, &format!("index=1&folder=1&path={path}"));
                assert_eq!(code, "404 Not Found", "{path}");
            }
            let (code, _) = handle_api_open(&st, &format!("index=1&path={address}"));
            assert_eq!(code, "400 Bad Request"); // not in the editor
        }
        let (_, near) = handle_api_usage(&st, &format!("by=size&path={address}/gone/deeper"));
        assert_eq!(near, sub.replace("\"moved\":false", "\"moved\":true"));
        let (_, near) = handle_api_usage(&st, "path=/nowhere");
        assert!(near.contains("\"is_top\":true") && near.contains("\"moved\":true"), "{near}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hidden_files_do_not_affect_match_count_or_crowd_out_visible_hits() {
        use std::os::unix::fs::PermissionsExt;
        if crate::security::is_running_as_root() {
            return; // root bypasses directory permissions
        }
        let base = std::env::temp_dir().join(format!("flocate-count-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (open, hidden) = (base.join("root/open"), base.join("root/hidden"));
        fs::create_dir_all(&open).unwrap();
        fs::create_dir_all(&hidden).unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        // The visible file ranks below more than WEB_TOP_K exact hidden matches.
        fs::write(open.join("my-long-zebra-notes-archive.txt"), "").unwrap();
        for i in 0..=WEB_TOP_K {
            let dir = hidden.join(i.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("zebra"), "").unwrap();
        }
        let cfg = RuntimeConfig::resolve(
            Some(base.join("index.floc")),
            vec![base.join("root")],
            Some(2),
        );
        update_index(&cfg, true).unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();

        let shared = IndexFile::open(&base.join("index.floc")).unwrap();
        let secret_id = shared
            .entries()
            .iter()
            .position(|e| shared.entry_name(e) == Some(b"zebra"))
            .unwrap() as u32;
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: true,
                is_system: true,
            },
            Some(Arc::new(shared)),
            None,
            "test-token".into(),
        );
        let res = handle_api_search(&st, &parse_query_params("q=zebra"));
        let id = format!("index=1&id={}", encode_hit_id(SOURCE_SHARED, secret_id));
        let (preview_code, _) = handle_api_preview(&st, &parse_query_params(&id));
        let (open_code, _) = handle_api_open(&st, &id);
        let (reindex_code, _) = handle_api_reindex(&st);
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&base);

        assert_eq!([preview_code, open_code, reindex_code], ["403 Forbidden"; 3]);
        assert!(res.contains("\"total_matches\":1,"), "res: {res}");
        assert!(res.contains("my-long-zebra-notes-archive.txt"), "res: {res}");
    }

    #[test]
    fn web_api_stats_search_grep_preview_and_reindex() {
        let base = std::env::temp_dir().join(format!("flocate-web-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let db = base.join("index.floc");
        fs::create_dir_all(root.join("etc/nginx")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            root.join("etc/nginx/nginx.conf"),
            "events {}\nhttp {\n    listen 8080;\n}\n",
        )
        .unwrap();

        let mut cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
        cfg.is_root = false; // root may not open files
        let st = WebState::new(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
            "test-token".into(),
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
        let (number, set) = st.current().unwrap();
        let idx = set.index(SOURCE_OWN).unwrap();
        let entry_id = idx
            .entries()
            .iter()
            .position(|e| idx.entry_name(e) == Some(b"nginx.conf"))
            .unwrap();
        let (pcode, pbody) = handle_api_preview(
            &st,
            &parse_query_params(&format!("index={number}&id={entry_id}&line=3&q=@conf+%2Flisten")),
        );
        assert_eq!(pcode, "200 OK");
        assert!(pbody.contains("\"first_line\":1,"), "preview: {pbody}");
        assert!(pbody.contains("\"matches\":[3]"), "preview: {pbody}");
        assert!(pbody.contains("listen 8080;"), "preview: {pbody}");

        // Open endpoint rejects missing id and directories, and opens regular files
        let (mcode, _) = handle_api_open(&st, "index=2");
        assert_eq!(mcode, "400 Bad Request");

        let dir_id = idx
            .entries()
            .iter()
            .position(|e| idx.entry_name(e) == Some(b"nginx"))
            .unwrap();
        let (dcode, dbody) = handle_api_open(&st, &format!("index={number}&id={dir_id}"));
        assert_eq!(dcode, "400 Bad Request");
        assert!(dbody.contains("Only files"), "dir open: {dbody}");

        let mut open_cfg = RuntimeConfig::resolve(Some(db.clone()), vec![root.clone()], Some(2));
        open_cfg.editor.gui = Some("true".to_string());
        open_cfg.is_root = false; // root may not open files
        let open_st = WebState::new(
            open_cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 7878,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
            "test-token".into(),
        );
        let (ocode, obody) = handle_api_open(
            &open_st,
            &format!("index=1&id={entry_id}&line=3"),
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
    fn refuses_web_server_as_root() {
        let mut cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        cfg.is_root = true;
        let res = run_web_server(
            cfg,
            WebServerOptions {
                bind: "127.0.0.1".into(),
                port: 0,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("root"));
    }

    #[test]
    fn preview_sends_parts_of_long_files_and_all_matches() {
        let base = std::env::temp_dir().join(format!("flocate-webprev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("root")).unwrap();
        let body: String = (1..=2000)
            .map(|i| if [7, 1200, 1990].contains(&i) { format!("Root {i}\n") } else { format!("line {i}\n") })
            .collect();
        fs::write(base.join("root/big.conf"), body).unwrap();
        let cfg = RuntimeConfig::resolve(Some(base.join("i.floc")), vec![base.join("root")], Some(1));
        crate::index::walker::build_full_index(&cfg).unwrap();
        let opts = WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 0,
            open_browser: false,
            no_check: false,
            is_system: false,
        };
        let st = WebState::new(cfg, opts, None, None, "token".into());
        let set = st.current_set().unwrap();
        let idx = set.index(SOURCE_OWN).unwrap();
        let id = idx.entries().iter().position(|e| idx.entry_name(e) == Some(b"big.conf")).unwrap();
        let get = |rest: &str| handle_api_preview(&st, &parse_query_params(&format!("index=1&id={id}{rest}"))).1;

        let first = get("&q=big+%2Froot");
        assert!(first.contains("\"matches\":[7,1200,1990]") && first.contains("\"first_line\":1,"));
        assert!(first.contains("\"line 500\"") && !first.contains("\"line 501\""));
        let jump = get("&q=big+%2Froot&line=1200");
        assert!(jump.contains("\"Root 1200\"") && jump.contains("\"first_line\":951,"));
        let more = get("&q=big+%2Froot&from=1801");
        assert!(more.contains("\"line 2000\"") && more.contains("\"line_count\":2000"));
        // Without a content search, and beyond the end.
        assert!(get("&q=big").contains("\"matches\":[]"));
        assert!(get(&format!("&from={}", usize::MAX)).contains("\"lines\":[]"));
        assert!(get(&format!("&line={}", usize::MAX)).contains("\"line 2000\""));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn results_still_refer_to_the_same_file_after_an_update() {
        let base = std::env::temp_dir().join(format!("flocate-webids-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("root")).unwrap();
        fs::write(base.join("root/m.txt"), "the right one\n").unwrap();
        let cfg = RuntimeConfig::resolve(Some(base.join("i.floc")), vec![base.join("root")], Some(1));
        crate::index::walker::build_full_index(&cfg).unwrap();
        let opts = WebServerOptions {
            bind: "127.0.0.1".into(),
            port: 0,
            open_browser: false,
            no_check: false,
            is_system: false,
        };
        let st = WebState::new(cfg.clone(), opts, None, None, "token".into());
        let (number, set) = st.current().unwrap();
        let idx = set.index(SOURCE_OWN).unwrap();
        let id = idx.entries().iter().position(|e| idx.entry_name(e) == Some(b"m.txt")).unwrap();
        let preview = || {
            handle_api_preview(&st, &parse_query_params(&format!("index={number}&id={id}")))
        };

        // Another program updates the index, and the ids move.
        for i in 0..KEPT_SETS {
            fs::write(base.join(format!("root/a{i}.txt")), "a wrong one\n").unwrap();
            crate::index::walker::build_full_index(&cfg).unwrap();
            let search = handle_api_search(&st, &parse_query_params("q=m.txt&mode=exact"));
            assert!(search.contains(&format!("\"index\":{}", number + 1 + i as u64)), "{search}");
            assert!(preview().1.contains("the right one"));
        }
        fs::write(base.join("root/b.txt"), "").unwrap();
        crate::index::walker::build_full_index(&cfg).unwrap();
        st.current().unwrap();
        assert_eq!(preview().0, "410 Gone");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_non_loopback_bind() {
        let mut cfg = RuntimeConfig::resolve(None, vec![], Some(2));
        cfg.is_root = false;
        let res = run_web_server(
            cfg,
            WebServerOptions {
                bind: "0.0.0.0".into(),
                port: 0,
                open_browser: false,
                no_check: false,
                is_system: false,
            },
            None,
            None,
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("non-loopback"));
    }
}
