pub mod preview;
mod render;
mod state;
mod usage;

use render::{ROW_MARKER, draw_ui, text_width};
pub use state::{DisplayHit, TuiOptions, TuiState};
use state::{KeyOutcome, SearchJob, SearchReply, handle_key};

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Color;

use crate::classify::TypeFlags;
use crate::clipboard::{self, Copied};
use crate::config::RuntimeConfig;
use crate::editor::{open_folder, open_in_cli_editor};
use crate::index::format::IndexFile;
use crate::index::walker::{IndexStats, update_index};
use crate::output::{format_with_commas, sanitize_for_terminal};
use crate::search::content::DEFAULT_MAX_GREP_FILE_SIZE;
use crate::search::ranker::SearchContext;
use crate::search::set::{HitVerifier, IndexSet};
use crate::system_index::{SystemIndexWatcher, fingerprint};
use crate::tui::usage::UsagePane;
use crate::usage::{Measure, parent_path};

const TUI_TOP_K: usize = 500;
const TUI_MAX_VERIFIED: usize = 250;
const UPDATING_INDEX: &str = "Updating the index…";

/// Explicit 256-color charcoal background for the selected row so it NEVER collides
/// with ANSI 16-color `DarkGray` foregrounds on any terminal color scheme.
const SELECTED_BG: Color = Color::Indexed(237);
const SELECTED_DIR_FG: Color = Color::Indexed(252);
const NOISE_DIR_FG: Color = Color::Indexed(244);
const NOISE_NAME_FG: Color = Color::Indexed(247);
const MUTED_UI_FG: Color = Color::Indexed(248);

pub const TYPE_PILLS: &[(&str, TypeFlags)] = &[
    ("All", TypeFlags::NONE),
    ("Dir", TypeFlags::DIR),
    ("Bin", TypeFlags::BIN),
    ("Conf", TypeFlags::CONF),
    ("Lib", TypeFlags::LIB),
    ("Scr", TypeFlags::SCRIPT),
    ("Doc", TypeFlags::DOC),
    ("Code", TypeFlags::CODE),
];

/// How often to look for an index that another program has updated.
const LOOK_FOR_NEW_INDEX: Duration = Duration::from_secs(2);

/// RAII wrapper managing `/dev/tty` raw mode & alternate screen so terminal is ALWAYS restored.
struct TtyTerminal {
    terminal: Terminal<CrosstermBackend<File>>,
}

impl TtyTerminal {
    fn open() -> Result<Self, String> {
        let mut tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|e| format!("Failed to open /dev/tty for interactive mode: {e}"))?;

        enable_raw_mode().map_err(|e| format!("Failed to enable raw mode: {e}"))?;
        if let Err(e) = execute!(tty, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("Failed to enter alternate screen: {e}"));
        }

        let backend = CrosstermBackend::new(tty);
        let terminal = Terminal::new(backend).map_err(|e| {
            let _ = disable_raw_mode();
            format!("Failed to initialize TUI terminal: {e}")
        })?;

        Ok(Self { terminal })
    }

    fn suspend(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }

    fn resume(&mut self) -> Result<(), String> {
        enable_raw_mode().map_err(|e| format!("Failed to re-enable raw mode: {e}"))?;
        execute!(self.terminal.backend_mut(), EnterAlternateScreen)
            .map_err(|e| format!("Failed to re-enter alternate screen: {e}"))?;
        self.terminal
            .clear()
            .map_err(|e| format!("Failed to clear TUI terminal: {e}"))?;
        Ok(())
    }
}

impl Drop for TtyTerminal {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

/// Launch interactive TUI rendered strictly on `/dev/tty`.
/// Returns `Ok(Some(raw_path_bytes))` on Enter, `Ok(None)` on Esc/Ctrl+C.
pub fn run_tui(
    mut set: Arc<IndexSet>,
    mut system_watcher: Option<SystemIndexWatcher>,
    opts: TuiOptions,
) -> Result<Option<Vec<u8>>, String> {
    let mut tty = TtyTerminal::open()?;
    let mut state = TuiState::new(&opts);
    if let Some((path, measure)) = &opts.initial_usage {
        state.usage = UsagePane::open(Arc::clone(&set), path.as_deref(), *measure);
    }

    let (job_tx, job_rx) = mpsc::channel::<SearchJob>();
    let (reply_tx, reply_rx) = mpsc::channel::<SearchReply>();

    let no_check = opts.no_check;
    let ctx = SearchContext::current();

    thread::spawn(move || {
        while let Ok(mut job) = job_rx.recv() {
            while let Ok(newer) = job_rx.try_recv() {
                job.cancel.store(true, Ordering::Relaxed);
                job = newer;
            }
            if job.cancel.load(Ordering::Relaxed) {
                continue;
            }

            let t0 = Instant::now();

            if job.query.content_query.is_some() {
                let Some((content_hits, stats)) = job.set.search_content(
                    &job.query,
                    &ctx,
                    Some(&job.cancel),
                    Some(TUI_MAX_VERIFIED),
                    DEFAULT_MAX_GREP_FILE_SIZE,
                ) else {
                    continue;
                };
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let mut verifier = HitVerifier::new(&job.set, true);
                let mut path_buf = Vec::with_capacity(256);
                let display_hits: Vec<DisplayHit> = content_hits
                    .into_iter()
                    .filter(|ch| verifier.verify(&ch.hit, &mut path_buf).is_some())
                    .map(|ch| DisplayHit {
                        hit: ch.hit,
                        content: Some(ch.content),
                    })
                    .collect();
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let _ = reply_tx.send(SearchReply {
                    gen_id: job.gen_id,
                    set: Arc::clone(&job.set),
                    hits: display_hits,
                    total_matches: stats.total_matches,
                    files_scanned: Some(stats.files_read),
                    elapsed_ms,
                    query: job.query,
                });
                continue;
            }

            let Some((raw_hits, total_matches)) =
                job.set
                    .search(&job.query, &ctx, Some(&job.cancel), Some(TUI_TOP_K))
            else {
                continue;
            };

            let mut verified = Vec::with_capacity(raw_hits.len().min(TUI_MAX_VERIFIED));
            let mut verifier = HitVerifier::new(&job.set, no_check);
            let mut path_buf = Vec::with_capacity(256);
            for hit in raw_hits {
                if job.cancel.load(Ordering::Relaxed) || verified.len() >= TUI_MAX_VERIFIED {
                    break;
                }
                if verifier.verify(&hit, &mut path_buf).is_some() {
                    verified.push(DisplayHit { hit, content: None });
                }
            }

            if job.cancel.load(Ordering::Relaxed) {
                continue;
            }

            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = reply_tx.send(SearchReply {
                gen_id: job.gen_id,
                set: Arc::clone(&job.set),
                hits: verified,
                total_matches,
                files_scanned: None,
                elapsed_ms,
                query: job.query,
            });
        }
    });

    // Searches use `latest_set`. `set` is what the shown hits refer to: the two differ from an update
    // of the index until the next search is done.
    let mut latest_set = Arc::clone(&set);
    let mut index_update: Option<mpsc::Receiver<IndexUpdate>> = None;
    let own_path = opts.update_cfg.as_ref().map(|cfg| cfg.db_path.clone());
    let own_version = || {
        std::fs::metadata(own_path.as_ref()?)
            .ok()
            .map(|m| fingerprint(&m))
    };
    let mut own_seen = own_version();
    let mut last_look = Instant::now();

    let mut active_cancel = Arc::new(AtomicBool::new(false));
    if !state.is_landing_mode() {
        dispatch_search(&mut state, &latest_set, &job_tx, &mut active_cancel);
    }

    let mut selected_output: Option<Vec<u8>> = None;

    loop {
        let mut got_reply = false;
        while let Ok(reply) = reply_rx.try_recv() {
            let reply_set = Arc::clone(&reply.set);
            if state.apply_reply(reply) && !Arc::ptr_eq(&set, &reply_set) {
                set = reply_set;
                state.preview_key = None; // the same number can now be another file
            }
            got_reply = true;
        }
        let update = index_update.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("the update stopped".into())),
        });
        if let Some(result) = update {
            index_update = None;
            state.updating_index = false;
            match result {
                Ok((own, stats)) => {
                    state.status_notice = Some(format!(
                        "Index updated in {} ms: {} files and folders.",
                        stats.elapsed_ms,
                        format_with_commas(stats.entry_count)
                    ));
                    own_seen = own_version();
                    latest_set = Arc::new(latest_set.with_own(own));
                    if let Some(pane) = &mut state.usage {
                        pane.use_index(&latest_set);
                    }
                    if state.is_landing_mode() {
                        set = Arc::clone(&latest_set);
                    } else {
                        dispatch_search(&mut state, &latest_set, &job_tx, &mut active_cancel);
                    }
                }
                Err(err) => {
                    state.status_notice = Some(format!("The index could not be updated: {err}"));
                }
            }
        }
        // Indexes updated by a timer or another program are used from the next search on. The results on
        // the screen stay as they are, so that nothing moves while the user reads them.
        if index_update.is_none() && last_look.elapsed() >= LOOK_FOR_NEW_INDEX {
            last_look = Instant::now();
            let own_now = own_version();
            if own_now.is_some() && own_now != own_seen {
                own_seen = own_now;
                if let Some(Ok(own)) = own_path.as_deref().map(IndexFile::open) {
                    latest_set = Arc::new(latest_set.with_own(Arc::new(own)));
                }
            }
            if let Some(system) = system_watcher.as_mut().and_then(SystemIndexWatcher::newer) {
                latest_set = Arc::new(latest_set.with_system(Arc::new(system)));
            }
            if state.is_landing_mode() {
                set = Arc::clone(&latest_set);
            }
        }
        if !state.is_landing_mode() && (got_reply || state.preview_key.is_none()) {
            state.refresh_preview_if_needed(&set);
        }

        tty.terminal
            .draw(|frame| draw_ui(frame, &mut state, &set))
            .map_err(|e| format!("TUI render error: {e}"))?;

        if event::poll(Duration::from_millis(16)).map_err(|e| format!("Event poll error: {e}"))? {
            if let Event::Key(key) = event::read().map_err(|e| format!("Input read error: {e}"))? {
                if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
                    continue;
                }
                state.status_notice = None;
                let outcome = match &mut state.usage {
                    Some(pane) => pane.handle_key(&latest_set, key),
                    None => handle_key(&mut state, key),
                };
                match outcome {
                    KeyOutcome::QuitCancel => break,
                    KeyOutcome::ShowUsage => {
                        // The folder of the selected result, else where indexing started.
                        let folder = selected_path(&state, &set).and_then(|(path, is_dir)| {
                            if is_dir {
                                Some(path)
                            } else {
                                parent_path(&path).map(<[u8]>::to_vec)
                            }
                        });
                        let open = |path: Option<&[u8]>| {
                            UsagePane::open(Arc::clone(&latest_set), path, Measure::default())
                        };
                        state.usage = folder
                            .and_then(|f| open(Some(&f)))
                            .or_else(|| open(latest_set.usage().start(&latest_set).as_deref()));
                    }
                    KeyOutcome::CloseUsage => state.usage = None,
                    KeyOutcome::OpenEditor if state.usage.is_some() => {
                        state.status_notice = match selected_path(&state, &set) {
                            Some((_, true)) => {
                                Some("Cannot open a directory in the editor.".into())
                            }
                            Some((path, false)) => {
                                tty.suspend();
                                let result = open_in_cli_editor(
                                    &opts.editor,
                                    Path::new(OsStr::from_bytes(&path)),
                                    None,
                                );
                                tty.resume()?;
                                state.preview_key = None; // the search may show the same file
                                result.err()
                            }
                            None => None,
                        };
                    }
                    KeyOutcome::OpenEditor => {
                        if !state.is_landing_mode() {
                            if let Some(selected) = state.selected_hit().cloned() {
                                let mut path_buf = Vec::with_capacity(256);
                                if let Some((_, entry)) = set.resolve(&selected.hit, &mut path_buf)
                                {
                                    if TypeFlags(entry.type_flags).contains(TypeFlags::DIR) {
                                        state.status_notice =
                                            Some("Cannot open a directory in the editor.".into());
                                    } else {
                                        let fs_path = Path::new(OsStr::from_bytes(&path_buf));
                                        // The match shown in the preview, else the first one.
                                        let focus_line = state
                                            .current_match_line()
                                            .filter(|_| state.show_preview)
                                            .map(|line| line + 1)
                                            .or(selected.content.as_ref().map(|c| c.line_no));
                                        let (top, current) =
                                            (state.preview_top, state.current_match);
                                        tty.suspend();
                                        let edit_res =
                                            open_in_cli_editor(&opts.editor, fs_path, focus_line);
                                        tty.resume()?;
                                        if let Err(err) = edit_res {
                                            state.status_notice = Some(err);
                                        }
                                        state.preview_key = None;
                                        state.refresh_preview_if_needed(&set);
                                        // Stay at the same place, as far as the edited file allows.
                                        state.scroll_preview(top as isize);
                                        let matches =
                                            state.text.as_ref().map_or(0, |t| t.matches.len());
                                        state.current_match =
                                            current.min(matches.saturating_sub(1));
                                    }
                                }
                            }
                        }
                    }
                    KeyOutcome::Confirm if state.usage.is_some() => {
                        if let Some((path, _)) = selected_path(&state, &set) {
                            selected_output = Some(path);
                            break;
                        }
                    }
                    KeyOutcome::Confirm => {
                        if state.is_landing_mode() {
                            if state.submit_from_landing() {
                                dispatch_search(
                                    &mut state,
                                    &latest_set,
                                    &job_tx,
                                    &mut active_cancel,
                                );
                            }
                            continue;
                        }
                        if let Some(selected) = state.selected_hit() {
                            let mut path_buf = Vec::with_capacity(256);
                            if set.resolve(&selected.hit, &mut path_buf).is_some() {
                                selected_output = Some(path_buf);
                            }
                            break;
                        }
                    }
                    KeyOutcome::QueryChanged => {
                        if state.input.trim().is_empty()
                            && state.active_pill == 0
                            && state.base_types.is_empty()
                            && state.base_dir.is_none()
                            && state.base_excludes.is_empty()
                        {
                            state.has_submitted = false;
                        }
                        if state.is_landing_mode() {
                            active_cancel.store(true, Ordering::Relaxed);
                            state.current_gen += 1;
                            state.searching = false;
                            state.hits.clear();
                            state.total_matches = 0;
                            state.files_scanned = None;
                            state.list_state.select(None);
                            state.preview_key = None;
                            set = Arc::clone(&latest_set);
                        } else {
                            dispatch_search(&mut state, &latest_set, &job_tx, &mut active_cancel);
                        }
                    }
                    KeyOutcome::CopyPath => {
                        if let Some((path, _)) = selected_path(&state, &set) {
                            state.status_notice =
                                Some(copy_path(&path, tty.terminal.backend_mut()));
                        }
                    }
                    KeyOutcome::OpenFolder => {
                        if let Some((path, is_dir)) = selected_path(&state, &set) {
                            state.status_notice = Some(
                                match open_folder(Path::new(OsStr::from_bytes(&path)), is_dir) {
                                    Ok(folder) => format!(
                                        "Opening {}",
                                        sanitize_for_terminal(folder.as_os_str().as_bytes())
                                    ),
                                    Err(e) => e,
                                },
                            );
                        }
                    }
                    KeyOutcome::UpdateIndex => match &opts.update_cfg {
                        None => {
                            state.status_notice = Some(
                                "Only root can update the system index: sudo flocate --update"
                                    .into(),
                            );
                        }
                        Some(_) if state.updating_index => {}
                        Some(cfg) => {
                            state.updating_index = true;
                            index_update = Some(spawn_index_update(cfg.clone()));
                        }
                    },
                    KeyOutcome::Navigation => {
                        state.refresh_preview_if_needed(&set);
                    }
                    KeyOutcome::None => {}
                }
            }
        }
    }

    active_cancel.store(true, Ordering::Relaxed);
    drop(tty);

    Ok(selected_output)
}

/// Full path of the selected file, and whether it is a directory.
fn selected_path(state: &TuiState, set: &IndexSet) -> Option<(Vec<u8>, bool)> {
    if let Some(pane) = &state.usage {
        return pane.selected().map(|row| (row.path.clone(), row.is_dir()));
    }
    if state.is_landing_mode() {
        return None;
    }
    let mut path = Vec::with_capacity(256);
    let (_, entry) = set.resolve(&state.selected_hit()?.hit, &mut path)?;
    Some((path, TypeFlags(entry.type_flags).contains(TypeFlags::DIR)))
}

type IndexUpdate = Result<(Arc<IndexFile>, IndexStats), String>;

fn spawn_index_update(cfg: RuntimeConfig) -> mpsc::Receiver<IndexUpdate> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = update_index(&cfg, false)
            .and_then(|stats| Ok((Arc::new(IndexFile::open(&cfg.db_path)?), stats)))
            .map_err(|e| e.to_string());
        let _ = tx.send(result);
    });
    rx
}

/// Copy `path` to the clipboard and return what to tell the user.
fn copy_path<W: io::Write>(path: &[u8], tty: &mut W) -> String {
    // Anyone can name a file so that pasting its path in a shell runs a command.
    if String::from_utf8_lossy(path).chars().any(char::is_control) {
        return "Not copied: the path contains control characters.".into();
    }
    let shown = sanitize_for_terminal(path);
    match clipboard::copy(path, tty) {
        Ok(Copied::Clipboard) => format!("Copied {shown}"),
        Ok(Copied::Terminal) => {
            format!(
                "Copied through the terminal (if it does not paste, install wl-clipboard or xclip): {shown}"
            )
        }
        Err(e) => format!("The path could not be copied: {e}"),
    }
}

fn dispatch_search(
    state: &mut TuiState,
    set: &Arc<IndexSet>,
    job_tx: &mpsc::Sender<SearchJob>,
    active_cancel: &mut Arc<AtomicBool>,
) {
    active_cancel.store(true, Ordering::Relaxed);
    let new_cancel = Arc::new(AtomicBool::new(false));
    *active_cancel = Arc::clone(&new_cancel);

    state.current_gen += 1;
    state.searching = true;
    let query = state.build_query();

    let _ = job_tx.send(SearchJob {
        gen_id: state.current_gen,
        set: Arc::clone(set),
        query,
        cancel: new_cancel,
    });
}

/// Write a chosen path to `stdout` (raw bytes + `\n` or `\0` for `-0`).
pub fn write_selected_path(path: &[u8], print0: bool) -> io::Result<()> {
    use std::io::Write;
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    lock.write_all(path)?;
    if print0 {
        lock.write_all(b"\0")?;
    } else {
        lock.write_all(b"\n")?;
    }
    lock.flush()
}

#[cfg(test)]
mod tests;
