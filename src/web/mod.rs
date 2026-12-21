use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use crate::config::{APP_VERSION, RuntimeConfig};
use crate::index::format::{IndexFile, ensure_safe_parent_dir};
use crate::search::set::IndexSet;
use crate::system_index::{Fingerprint, SystemIndexWatcher, fingerprint};

mod api;
mod http;

use std::sync::OnceLock;

use api::{
    handle_api_open, handle_api_preview, handle_api_reindex, handle_api_search, handle_api_stats,
    handle_api_usage,
};
use http::{
    HttpRequest, ParseOutcome, SESSION_COOKIE_NAME, parse_http_request, strip_port,
    write_auth_redirect, write_response, write_unauthorized_json,
};
pub use http::{json_str, parse_query_params, percent_decode};
pub(crate) use http::{percent_decode_bytes, percent_encode};

const INDEX_HTML_TEMPLATE: &str = include_str!("index.html");
const STYLE_CSS: &str = include_str!("style.css");
const APP_JS: &str = include_str!("app.js");
const VIEWS_JS: &str = include_str!("views.js");

fn index_html() -> &'static str {
    static HTML: OnceLock<String> = OnceLock::new();
    HTML.get_or_init(|| {
        INDEX_HTML_TEMPLATE
            .replace("/*__FLOCATE_STYLE__*/", STYLE_CSS)
            .replace("/*__FLOCATE_APP_JS__*/", APP_JS)
            .replace("/*__FLOCATE_VIEWS_JS__*/", VIEWS_JS)
    })
}
const LOGO_FULL_SVG: &str = include_str!("logo-full.svg");
const LOGO_SVG: &str = include_str!("logo.svg");
const ICON_SVG: &str = include_str!("icon.svg");
const FONT_SANS: &[u8] = include_bytes!("fonts/cantarell.woff2");
const FONT_MONO: &[u8] = include_bytes!("fonts/adwaita-mono-regular.woff2");
const FONT_MONO_BOLD: &[u8] = include_bytes!("fonts/adwaita-mono-bold.woff2");
const MAX_WEB_HITS: usize = 250;
const WEB_TOP_K: usize = 500;
const MAX_CONCURRENT_CONNS: usize = 32;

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
            loaded: RwLock::new(LoadedIndex {
                set,
                fingerprint,
                number: 1,
                earlier: Vec::new(),
            }),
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
            return Err((
                "400 Bad Request",
                r#"{"error":"Missing or invalid index number"}"#.to_string(),
            ));
        };
        let loaded = self.loaded.read().unwrap();
        if loaded.number == number {
            return Ok(Arc::clone(&loaded.set));
        }
        loaded
            .earlier
            .iter()
            .find(|(n, _)| *n == number)
            .map(|(_, set)| Arc::clone(set))
            .ok_or_else(|| {
                (
                    "410 Gone",
                    r#"{"error":"The index has been updated. Search again."}"#.to_string(),
                )
            })
    }

    /// Load the user's own index if its file has changed, or anyway if `force` is set.
    fn reload_own(&self, force: bool) {
        if self.opts.is_system {
            return;
        }
        let changed = |loaded: &LoadedIndex| {
            force || loaded.fingerprint != file_fingerprint(&self.cfg.db_path)
        };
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
        ("GET", "/logo-full.svg") => write_response(
            &mut stream,
            "200 OK",
            "image/svg+xml",
            LOGO_FULL_SVG.as_bytes(),
        ),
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
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                index_html().as_bytes(),
            )
        }
        ("GET", "/api/stats") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let body = handle_api_stats(state);
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
        }
        ("GET", "/api/search") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let params = parse_query_params(&req.query);
            let body = handle_api_search(state, &params);
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
        }
        ("GET", "/api/preview") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let params = parse_query_params(&req.query);
            let (status, body) = handle_api_preview(state, &params);
            write_response(
                &mut stream,
                status,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
        }
        ("GET", "/api/usage") => {
            if !state.is_authenticated(&req) {
                return write_unauthorized_json(&mut stream);
            }
            let (status, body) = handle_api_usage(state, &req.query);
            write_response(
                &mut stream,
                status,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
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
            write_response(
                &mut stream,
                status,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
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
            write_response(
                &mut stream,
                status,
                "application/json; charset=utf-8",
                body.as_bytes(),
            )
        }
        _ => write_response(
            &mut stream,
            "404 Not Found",
            "application/json; charset=utf-8",
            br#"{"error":"Not found"}"#,
        ),
    }
}

#[cfg(test)]
mod tests;
