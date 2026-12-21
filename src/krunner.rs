//! Search from KRunner and the application launcher of KDE Plasma, over D-Bus (`org.kde.krunner1`).
//!
//! D-Bus starts `flocate --krunner` at the first search, and it ends by itself when it has not been used
//! for a while. It runs without the group of the system index, like the Web UI.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::message::Flags;
use zbus::{Connection, Message, Variant, connection, interface};

use crate::classify::TypeFlags;
use crate::clipboard;
use crate::config::RuntimeConfig;
use crate::editor::is_safe_to_open;
use crate::index::format::IndexFile;
use crate::output::sanitize_for_terminal;
use crate::search::content::{ContentSearchHit, DEFAULT_MAX_GREP_FILE_SIZE};
use crate::search::matcher::MatchMode;
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit};
use crate::search::set::{HitVerifier, IndexSet};
use crate::security::is_running_as_root;
use crate::system_index::{Fingerprint, SystemIndexWatcher};
use crate::web::{
    file_fingerprint, load_index_with_fingerprint, percent_decode_bytes, percent_encode,
};

const BUS_NAME: &str = "io.github.alun_hub.flocate";
const OBJECT_PATH: &str = "/runner";

/// Searches only for files, with everything that the TUI finds.
const PREFIX: &str = "f ";
const MAX_ROWS: usize = 8;
/// Without the prefix, files must not push away programs and settings.
const MAX_ROWS_WITHOUT_PREFIX: usize = 3;
const MIN_LETTERS_WITHOUT_PREFIX: usize = 3;
/// More hits than rows are fetched, since removed files are left out.
const SPARE_HITS: usize = 64;

/// A search starts only when nothing more has been typed for this long.
const TYPING_PAUSE: Duration = Duration::from_millis(60);
const IDLE_EXIT: Duration = Duration::from_secs(10 * 60);

const ACTION_FOLDER: &str = "folder";
const ACTION_COPY: &str = "copy";
const ID_FILE: &str = "file:";
const ID_SEARCH: &str = "search:";

/// Shows the file chosen in the TUI in Dolphin. `$0` is flocate and the rest is the search.
const SEARCH_WINDOW: &str =
    r#"p=$("$0" -i -- "$@") && [ -n "$p" ] && setsid -f dolphin --select "$p" >/dev/null 2>&1"#;

/// id, text, icon, category relevance (0-100), relevance (0-1), properties
type Match = (
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, Variant<'static>>,
);

#[derive(Debug, PartialEq)]
struct Row {
    id: String,
    text: String,
    subtext: String,
    icon: &'static str,
    /// Address of the file, for rows that are files.
    url: Option<String>,
}

/// What was typed: the search, and whether it is only for files.
fn split_prefix(text: &str) -> (&str, bool) {
    let text = text.trim_start();
    match text.strip_prefix(PREFIX) {
        Some(rest) => (rest.trim(), true),
        None => (text.trim(), false),
    }
}

/// `None` if there is nothing to search for.
fn parse(text: &str) -> Option<(Query, bool)> {
    let (text, files_only) = split_prefix(text);
    let mut query = Query::parse_str(text);
    if query.is_empty() {
        return None;
    }
    if files_only {
        // Reading every text file on the computer takes too long for a list that updates while typing.
        let narrowed =
            !query.terms.is_empty() || !query.type_filter.is_empty() || !query.filter.is_empty();
        return (query.content_query.is_none() || narrowed).then_some((query, true));
    }
    if query.terms.is_empty()
        || query.content_query.is_some()
        || text.chars().count() < MIN_LETTERS_WITHOUT_PREFIX
    {
        return None;
    }
    query.match_mode = MatchMode::Substring;
    Some((query, false))
}

/// The rows for `text`. Empty if cancelled.
fn find(set: &IndexSet, text: &str, cancel: &AtomicBool) -> Vec<Row> {
    let Some((query, files_only)) = parse(text) else {
        return Vec::new();
    };
    let ctx = SearchContext {
        cwd: None,
        ..SearchContext::current()
    };
    let hits: Vec<(SearchHit, Option<String>)> = if query.content_query.is_some() {
        set.search_content(
            &query,
            &ctx,
            Some(cancel),
            Some(MAX_ROWS),
            DEFAULT_MAX_GREP_FILE_SIZE,
        )
        .map(|(hits, _)| {
            hits.into_iter()
                .map(|h| (h.hit, Some(content_label(&h))))
                .collect()
        })
    } else {
        set.search(&query, &ctx, Some(cancel), Some(SPARE_HITS))
            .map(|(hits, _)| hits.into_iter().map(|h| (h, None)).collect())
    }
    .unwrap_or_default();

    let limit = if files_only {
        MAX_ROWS
    } else {
        MAX_ROWS_WITHOUT_PREFIX
    };
    let mut verifier = HitVerifier::new(set, false);
    let mut path = Vec::new();
    let mut rows = Vec::new();
    for (hit, line) in hits {
        if rows.len() == limit || cancel.load(Ordering::Relaxed) {
            break;
        }
        // Only names that start with what was typed are certain enough among programs.
        if !files_only && hit.kind.tier() > 1 {
            continue;
        }
        if let Some((_, entry)) = verifier.verify(&hit, &mut path) {
            rows.push(file_row(
                &path,
                TypeFlags(entry.type_flags),
                line,
                ctx.home.as_deref(),
            ));
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    if files_only && query.problem.is_none() {
        let (search, _) = split_prefix(text);
        let text = if rows.is_empty() {
            "No files found. Search in flocate"
        } else {
            "Show all in flocate"
        };
        rows.push(Row {
            id: format!("{ID_SEARCH}{search}"),
            text: text.to_string(),
            subtext: search.to_string(),
            icon: "system-search",
            url: None,
        });
    }
    rows
}

fn content_label(hit: &ContentSearchHit) -> String {
    let line = sanitize_for_terminal(hit.content.line_text.trim().as_bytes());
    format!("{}: {line}", hit.content.line_no)
}

fn file_row(path: &[u8], types: TypeFlags, line: Option<String>, home: Option<&[u8]>) -> Row {
    let split = path.iter().rposition(|&b| b == b'/').unwrap_or(0);
    let name = if path.len() > 1 {
        &path[split + 1..]
    } else {
        path
    };
    let folder = if split == 0 {
        &b"/"[..]
    } else {
        &path[..split]
    };
    let short = home
        .filter(|home| home.len() > 1)
        .and_then(|home| folder.strip_prefix(home))
        .filter(|rest| rest.is_empty() || rest.starts_with(b"/"))
        .map(|rest| [b"~", rest].concat());
    let mut subtext = sanitize_for_terminal(short.as_deref().unwrap_or(folder));
    if let Some(line) = line {
        subtext = format!("{subtext} – {line}");
    }
    let encoded = percent_encode(path);
    Row {
        id: format!("{ID_FILE}{encoded}"),
        text: sanitize_for_terminal(name),
        subtext,
        icon: icon_name(name, types),
        url: Some(format!("file://{encoded}")),
    }
}

fn icon_name(name: &[u8], types: TypeFlags) -> &'static str {
    if types.contains(TypeFlags::DIR) {
        return "folder";
    }
    let ext = name
        .iter()
        .rposition(|&b| b == b'.')
        .map_or(&b""[..], |dot| &name[dot + 1..]);
    match ext.to_ascii_lowercase().as_slice() {
        b"pdf" => "application-pdf",
        b"png" | b"jpg" | b"jpeg" | b"gif" | b"webp" | b"svg" | b"heic" | b"avif" | b"bmp"
        | b"tif" | b"tiff" => "image-x-generic",
        b"mp4" | b"mkv" | b"webm" | b"avi" | b"mov" | b"m4v" => "video-x-generic",
        b"mp3" | b"flac" | b"ogg" | b"opus" | b"wav" | b"m4a" => "audio-x-generic",
        b"doc" | b"docx" | b"odt" | b"rtf" => "x-office-document",
        b"xls" | b"xlsx" | b"ods" | b"csv" => "x-office-spreadsheet",
        b"ppt" | b"pptx" | b"odp" => "x-office-presentation",
        _ if types.contains(TypeFlags::ARCHIVE) => "package-x-generic",
        _ if types.contains(TypeFlags::SCRIPT) => "text-x-script",
        _ if types.contains(TypeFlags::BIN) => "application-x-executable",
        _ => "text-x-generic",
    }
}

struct Loaded {
    set: Arc<IndexSet>,
    fingerprint: Option<Fingerprint>,
    watcher: Option<SystemIndexWatcher>,
}

struct State {
    db_path: PathBuf,
    /// This program, for the search window.
    program: PathBuf,
    loaded: Mutex<Loaded>,
    /// Stops the search that is running.
    cancel: Mutex<Arc<AtomicBool>>,
    last_used: Mutex<Instant>,
}

impl State {
    fn touch(&self) {
        *self.last_used.lock().unwrap() = Instant::now();
    }

    /// Stop the running search, and return the flag of the next one.
    fn replace_search(&self) -> Arc<AtomicBool> {
        let next = Arc::new(AtomicBool::new(false));
        std::mem::replace(&mut *self.cancel.lock().unwrap(), Arc::clone(&next))
            .store(true, Ordering::Relaxed);
        next
    }

    /// The indexes, after loading those that have been replaced.
    fn current_set(&self) -> Arc<IndexSet> {
        let mut loaded = self.loaded.lock().unwrap();
        if let Some(system) = loaded.watcher.as_mut().and_then(SystemIndexWatcher::newer) {
            loaded.set = Arc::new(loaded.set.with_system(Arc::new(system)));
        }
        if loaded.fingerprint != file_fingerprint(&self.db_path) {
            let (own, fingerprint) = load_index_with_fingerprint(&self.db_path);
            loaded.set = Arc::new(loaded.set.replace_own(own));
            loaded.fingerprint = fingerprint;
        }
        Arc::clone(&loaded.set)
    }

    fn search(&self, text: &str, cancel: &AtomicBool) -> Vec<Row> {
        if parse(text).is_none() {
            return Vec::new();
        }
        std::thread::sleep(TYPING_PAUSE);
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let set = self.current_set();
        if !set.is_empty() {
            return find(&set, text, cancel);
        }
        if !split_prefix(text).1 {
            return Vec::new();
        }
        vec![Row {
            id: ID_SEARCH.to_string(), // flocate then offers to build the index
            text: "flocate has no index yet. Create it now".to_string(),
            subtext: String::new(),
            icon: "system-search",
            url: None,
        }]
    }
}

struct Runner {
    state: Arc<State>,
    /// Lets the next window come to the front on Wayland.
    activation_token: Mutex<Option<String>>,
}

#[interface(name = "org.kde.krunner1")]
impl Runner {
    fn actions(&self) -> Vec<(String, String, String)> {
        [
            (ACTION_FOLDER, "Show in folder", "document-open-folder"),
            (ACTION_COPY, "Copy path", "edit-copy-path"),
        ]
        .map(|(id, text, icon)| (id.to_string(), text.to_string(), icon.to_string()))
        .to_vec()
    }

    #[zbus(name = "Match")]
    async fn find_matches(&self, query: String) -> Vec<Match> {
        self.state.touch();
        let cancel = self.state.replace_search();
        let state = Arc::clone(&self.state);
        let files_only = split_prefix(&query).1;
        let rows = blocking::unblock(move || state.search(&query, &cancel)).await;
        self.state.touch();
        rows.into_iter()
            .enumerate()
            .map(|(i, row)| to_match(row, i, files_only))
            .collect()
    }

    async fn run(
        &self,
        #[zbus(connection)] conn: &Connection,
        match_id: String,
        action_id: String,
    ) {
        self.state.touch();
        let token = self.activation_token.lock().unwrap().take();
        if let Err(msg) = run_match(conn, &self.state.program, &match_id, &action_id, token).await {
            eprintln!("flocate: {msg}");
            notify(conn, &msg).await;
        }
    }

    fn teardown(&self) {
        self.state.replace_search();
    }

    fn set_activation_token(&self, token: String) {
        *self.activation_token.lock().unwrap() = Some(token).filter(|t| !t.is_empty());
    }
}

fn to_match(row: Row, position: usize, files_only: bool) -> Match {
    let mut properties = HashMap::from([("subtext".to_string(), Variant::from(row.subtext))]);
    match row.url {
        Some(url) => properties.insert("urls".to_string(), Variant::from(vec![url])),
        None => properties.insert("actions".to_string(), Variant::from(Vec::<String>::new())),
    };
    let category = if files_only { 100 } else { 30 };
    let relevance = 1.0 - position as f64 * 0.05;
    (
        row.id,
        row.text,
        row.icon.to_string(),
        category,
        relevance,
        properties,
    )
}

async fn run_match(
    conn: &Connection,
    program: &Path,
    id: &str,
    action: &str,
    token: Option<String>,
) -> Result<(), String> {
    if let Some(search) = id.strip_prefix(ID_SEARCH) {
        let mut cmd = in_own_scope("konsole");
        cmd.args([
            "--separate",
            "--hide-menubar",
            "--hide-tabbar",
            "-e",
            "sh",
            "-c",
            SEARCH_WINDOW,
        ]);
        cmd.arg(program).args(search.split_whitespace());
        return start(cmd, token);
    }
    let encoded = id.strip_prefix(ID_FILE).ok_or("Unknown search result.")?;
    let bytes = percent_decode_bytes(encoded);
    let path = Path::new(OsStr::from_bytes(&bytes));
    let shown = sanitize_for_terminal(&bytes);
    if !path.is_absolute() {
        return Err(format!("Not a full path: {shown}"));
    }
    if action == ACTION_COPY {
        return copy(conn, &bytes).await;
    }
    path.symlink_metadata()
        .map_err(|e| format!("{shown}: {e}"))?;
    let mut cmd = in_own_scope("xdg-open");
    // Programs, scripts and launchers are never started, only shown.
    if action == ACTION_FOLDER || !(path.is_dir() || is_safe_to_open(path)) {
        let url = format!("file://{}", percent_encode(&bytes));
        let args = (vec![url], token.clone().unwrap_or_default());
        let name = "org.freedesktop.FileManager1";
        if conn
            .call_method(
                Some(name),
                "/org/freedesktop/FileManager1",
                Some(name),
                "ShowItems",
                &args,
            )
            .await
            .is_ok()
        {
            return Ok(());
        }
        cmd.arg(path.parent().unwrap_or(path));
    } else {
        cmd.arg(path);
    }
    start(cmd, token)
}

/// Copy with Klipper, or else with a clipboard program. Klipper only takes text.
async fn copy(conn: &Connection, path: &[u8]) -> Result<(), String> {
    if let Ok(text) = std::str::from_utf8(path) {
        let name = "org.kde.klipper";
        let interface = "org.kde.klipper.klipper";
        if conn
            .call_method(
                Some(name),
                "/klipper",
                Some(interface),
                "setClipboardContents",
                &text,
            )
            .await
            .is_ok()
        {
            return Ok(());
        }
    }
    let path = path.to_vec();
    match blocking::unblock(move || clipboard::copy(&path, &mut io::sink())).await {
        Ok(clipboard::Copied::Clipboard) => Ok(()),
        _ => Err("The path could not be copied.".to_string()),
    }
}

/// Systemd may end everything that this service started together with it, so windows get a scope of their own.
fn in_own_scope(program: &str) -> Command {
    let has_systemd_run = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("systemd-run").is_file())
    });
    if !has_systemd_run {
        return Command::new(program);
    }
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "--collect", "--quiet", "--", program]);
    cmd
}

fn start(mut cmd: Command, token: Option<String>) -> Result<(), String> {
    if let Some(token) = token {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{} could not be started: {e}", cmd.get_program().display()))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

async fn notify(conn: &Connection, message: &str) {
    let name = "org.freedesktop.Notifications";
    let hints: HashMap<&str, Variant<'_>> = HashMap::new();
    let actions: Vec<&str> = Vec::new();
    let body = message.replace('&', "&amp;").replace('<', "&lt;");
    let args = (
        "flocate",
        0u32,
        "system-search",
        "flocate",
        body.as_str(),
        actions,
        hints,
        -1i32,
    );
    // Without waiting for an answer, since KRunner waits for ours.
    let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
        .destination(name)
        .interface(name)
        .with_flags(Flags::NO_REPLY_EXPECTED)
        .build(&args);
    if let Ok(message) = message {
        let _ = conn.send(&message).await;
    }
}

/// Answer searches until nobody has asked for a while.
pub fn run_krunner(
    cfg: &RuntimeConfig,
    system: Option<Arc<IndexFile>>,
    watcher: Option<SystemIndexWatcher>,
) -> Result<(), String> {
    if is_running_as_root() {
        return Err("--krunner is not available as root.".to_string());
    }
    let (own, fingerprint) = load_index_with_fingerprint(&cfg.db_path);
    let state = Arc::new(State {
        db_path: cfg.db_path.clone(),
        program: std::env::current_exe().unwrap_or_else(|_| "flocate".into()),
        loaded: Mutex::new(Loaded {
            set: Arc::new(IndexSet::new(own, system)),
            fingerprint,
            watcher,
        }),
        cancel: Mutex::default(),
        last_used: Mutex::new(Instant::now()),
    });
    let runner = Runner {
        state: Arc::clone(&state),
        activation_token: Mutex::new(None),
    };
    zbus::block_on(async {
        let _conn = connection::Builder::session()
            .name(BUS_NAME)
            .serve_at(OBJECT_PATH, runner)
            .build()
            .await?;
        // The connection answers in the background.
        blocking::unblock(move || {
            loop {
                let idle = state.last_used.lock().unwrap().elapsed();
                match IDLE_EXIT.checked_sub(idle) {
                    Some(left) if !left.is_zero() => std::thread::sleep(left),
                    _ => break,
                }
            }
        })
        .await;
        Ok(())
    })
    .map_err(|e: zbus::Error| format!("The D-Bus service could not be started: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::walker::build_full_index;
    use std::fs;

    #[test]
    fn only_the_prefix_gives_all_searches() {
        assert!(parse("f ").is_none() && parse("").is_none() && parse("ab").is_none());
        assert!(parse("@conf").is_none(), "a filter alone needs the prefix");
        assert!(parse("abc /text").is_none() && parse("/etc/fstab").is_none());
        assert_eq!(parse("abc").unwrap().0.match_mode, MatchMode::Substring);
        assert_eq!(parse("f ab").unwrap().0.match_mode, MatchMode::Typo);
        assert!(parse("f @conf changed:7d").unwrap().1);
        assert!(parse("f /text").is_none() && parse("f @conf /text").is_some());
        assert!(!parse("firefox").unwrap().1);
    }

    #[test]
    fn rows_describe_files() {
        let row = file_row(
            "/home/me/å b/x.PDF".as_bytes(),
            TypeFlags::DOC,
            None,
            Some(b"/home/me"),
        );
        assert_eq!(
            (row.text.as_str(), row.subtext.as_str(), row.icon),
            ("x.PDF", "~/å b", "application-pdf")
        );
        assert_eq!(row.url.as_deref(), Some("file:///home/me/%C3%A5%20b/x.PDF"));
        let row = file_row(b"/home/me2/a", TypeFlags::DIR, None, Some(b"/home/me"));
        assert_eq!((row.subtext.as_str(), row.icon), ("/home/me2", "folder"));
        assert_eq!(file_row(b"/etc", TypeFlags::DIR, None, None).subtext, "/");

        // Names that are not text survive the way to KRunner and back.
        let row = file_row(b"/a/\xff%41\n", TypeFlags::DOC, None, None);
        assert_eq!(
            percent_decode_bytes(row.id.strip_prefix(ID_FILE).unwrap()),
            b"/a/\xff%41\n"
        );
    }

    #[test]
    fn finds_misspelled_names_only_with_the_prefix() {
        let base = std::env::temp_dir().join(format!("flocate-krunner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("files")).unwrap();
        for name in ["nginx.conf", "my-nginx.txt", "gone-nginx"] {
            fs::write(base.join("files").join(name), "listen 80\n").unwrap();
        }
        let cfg = RuntimeConfig::resolve(Some(base.join("db")), vec![base.join("files")], Some(2));
        build_full_index(&cfg).unwrap();
        fs::remove_file(base.join("files/gone-nginx")).unwrap();
        let set = IndexSet::own(Arc::new(IndexFile::open(&base.join("db")).unwrap()));
        let texts = |q: &str| -> Vec<String> {
            find(&set, q, &AtomicBool::new(false))
                .into_iter()
                .map(|r| r.text)
                .collect()
        };

        assert_eq!(texts("nginx"), ["nginx.conf"]);
        assert!(texts("ngnix").is_empty());
        assert_eq!(
            texts("f ngnix"),
            ["nginx.conf", "my-nginx.txt", "Show all in flocate"]
        );
        assert_eq!(texts("f qqqqqq"), ["No files found. Search in flocate"]);
        let found = find(&set, "f @conf /listen", &AtomicBool::new(false));
        assert!(found[0].subtext.ends_with(" – 1: listen 80"), "{found:?}");
        assert!(find(&set, "f nginx", &AtomicBool::new(true)).is_empty());
        fs::remove_dir_all(&base).unwrap();
    }
}
