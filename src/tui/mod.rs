pub mod preview;
mod usage;

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};

use crate::classify::TypeFlags;
use crate::clipboard::{self, Copied};
use crate::config::{EditorConfig, RuntimeConfig};
use crate::editor::{open_in_cli_editor, open_folder};
use crate::index::format::IndexFile;
use crate::index::walker::{IndexStats, update_index};
use crate::output::{format_with_commas, sanitize_for_terminal};
use crate::search::content::{content_marks, ContentMatch, DEFAULT_MAX_GREP_FILE_SIZE};
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchMode, highlight_positions};
use crate::search::query::Query;
use crate::search::ranker::{SearchContext, SearchHit};
use crate::search::set::{HitVerifier, IndexSet};
use crate::system_index::{SystemIndexWatcher, fingerprint};
use crate::tui::preview::{PreviewData, TextView, build_preview};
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

/// Configuration passed from CLI into interactive TUI mode.
#[derive(Clone, Debug)]
pub struct TuiOptions {
    pub initial_input: String,
    pub initial_mode: MatchMode,
    pub initial_sort: SortOrder,
    pub base_types: TypeFlags,
    pub base_excludes: Vec<Vec<u8>>,
    pub base_dir: Option<Vec<u8>>,
    pub no_check: bool,
    pub editor: EditorConfig,
    /// Start with the disk usage view, at this directory or with the overview.
    pub initial_usage: Option<(Option<Vec<u8>>, Measure)>,
    /// For updating the user's own index. `None` when only the system index is searched.
    pub update_cfg: Option<RuntimeConfig>,
}

#[derive(Clone, Debug)]
pub struct DisplayHit {
    pub hit: SearchHit,
    pub content: Option<ContentMatch>,
}

struct SearchJob {
    gen_id: u64,
    set: Arc<IndexSet>,
    query: Query,
    cancel: Arc<AtomicBool>,
}

struct SearchReply {
    gen_id: u64,
    /// The indexes that `hits` refer to.
    set: Arc<IndexSet>,
    hits: Vec<DisplayHit>,
    total_matches: usize,
    files_scanned: Option<usize>,
    elapsed_ms: f64,
    query: Query,
}

/// Interactive TUI application state (pure logic testable without a TTY).
pub struct TuiState {
    pub input: String,
    pub cursor_byte: usize,
    pub active_pill: usize,
    pub match_mode: MatchMode,
    pub sort: SortOrder,
    pub has_submitted: bool,
    pub base_types: TypeFlags,
    pub base_excludes: Vec<Vec<u8>>,
    pub base_dir: Option<Vec<u8>>,
    pub show_preview: bool,
    pub hits: Vec<DisplayHit>,
    pub total_matches: usize,
    pub files_scanned: Option<usize>,
    pub elapsed_ms: f64,
    pub active_query: Query,
    pub list_state: ListState,
    pub searching: bool,
    pub current_gen: u64,
    pub preview_key: Option<(u8, u32, Option<usize>)>,
    pub preview: PreviewData,
    /// The selected file, if it is a text file. Otherwise `preview.body_lines` is shown.
    pub text: Option<TextView>,
    /// Keys scroll the preview instead of editing the query.
    pub preview_focused: bool,
    /// First line shown in the preview (0-based).
    preview_top: usize,
    /// Number of whole lines shown at the last draw.
    preview_visible: usize,
    /// Line to scroll into view at the next draw, when the size of the pane is known.
    preview_reveal: Option<usize>,
    /// Index into `text.matches`.
    current_match: usize,
    pub status_notice: Option<String>,
    /// The index is being updated in the background.
    pub updating_index: bool,
    /// The disk usage view, shown instead of the search.
    usage: Option<UsagePane>,
}

impl TuiState {
    pub fn new(opts: &TuiOptions) -> Self {
        let mut active_pill = 0usize;
        let mut base_types = opts.base_types;
        if !base_types.is_empty() {
            for (idx, &(_, tf)) in TYPE_PILLS.iter().enumerate().skip(1) {
                if tf == base_types {
                    active_pill = idx;
                    base_types = TypeFlags::NONE;
                    break;
                }
            }
        }

        let has_submitted = !opts.initial_input.is_empty()
            || active_pill != 0
            || !base_types.is_empty()
            || opts.base_dir.is_some()
            || !opts.base_excludes.is_empty();

        let cursor_byte = opts.initial_input.len();
        let mut state = Self {
            input: opts.initial_input.clone(),
            cursor_byte,
            active_pill,
            match_mode: opts.initial_mode,
            sort: opts.initial_sort,
            has_submitted,
            base_types,
            base_excludes: opts.base_excludes.clone(),
            base_dir: opts.base_dir.clone(),
            show_preview: true,
            hits: Vec::new(),
            total_matches: 0,
            files_scanned: None,
            elapsed_ms: 0.0,
            active_query: Query::default(),
            list_state: ListState::default(),
            searching: false,
            current_gen: 0,
            preview_key: None,
            preview: PreviewData::default(),
            text: None,
            preview_focused: false,
            preview_top: 0,
            preview_visible: 0,
            preview_reveal: None,
            current_match: 0,
            status_notice: None,
            updating_index: false,
            usage: None,
        };
        state.active_query = state.build_query();
        state
    }

    /// True while on the centered Google-style landing screen before the user presses Enter.
    pub fn is_landing_mode(&self) -> bool {
        !self.has_submitted
    }

    pub fn submit_from_landing(&mut self) -> bool {
        if self.has_submitted {
            return false;
        }
        if !self.input.trim().is_empty()
            || self.active_pill != 0
            || !self.base_types.is_empty()
            || self.base_dir.is_some()
        {
            self.has_submitted = true;
            true
        } else {
            false
        }
    }

    pub fn build_query(&self) -> Query {
        let mut q = Query::parse_str(&self.input);
        q.match_mode = self.match_mode;
        q.sort = self.sort;
        q.type_filter = q
            .type_filter
            .union(self.base_types)
            .union(TYPE_PILLS[self.active_pill].1);
        for ex in &self.base_excludes {
            if !q.excludes.contains(ex) {
                q.excludes.push(ex.clone());
            }
        }
        if q.dir_filter.is_none() {
            q.dir_filter = self.base_dir.clone();
        }
        q
    }

    pub fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor_byte, c);
        self.cursor_byte += c.len_utf8();
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor_byte == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.input, self.cursor_byte);
        self.input.drain(prev..self.cursor_byte);
        self.cursor_byte = prev;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.cursor_byte >= self.input.len() {
            return false;
        }
        let next = next_char_boundary(&self.input, self.cursor_byte);
        self.input.drain(self.cursor_byte..next);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor_byte == 0 {
            return false;
        }
        let mut idx = self.cursor_byte;
        while idx > 0 {
            let prev = prev_char_boundary(&self.input, idx);
            if self.input[prev..idx].chars().all(char::is_whitespace) {
                idx = prev;
            } else {
                break;
            }
        }
        while idx > 0 {
            let prev = prev_char_boundary(&self.input, idx);
            if !self.input[prev..idx].chars().all(char::is_whitespace) {
                idx = prev;
            } else {
                break;
            }
        }
        self.input.drain(idx..self.cursor_byte);
        self.cursor_byte = idx;
        true
    }

    pub fn clear_input(&mut self) -> bool {
        if self.input.is_empty() {
            return false;
        }
        self.input.clear();
        self.cursor_byte = 0;
        true
    }

    /// Toggle inline `/content` grep prefix (`Ctrl+G`).
    pub fn toggle_content_grep(&mut self) {
        if let Some(slash_idx) = find_content_slash(&self.input) {
            self.input.truncate(slash_idx);
            while self.input.ends_with(' ') {
                self.input.pop();
            }
            self.cursor_byte = self.input.len();
        } else {
            if !self.input.is_empty() && !self.input.ends_with(' ') {
                self.input.push(' ');
            }
            self.input.push('/');
            self.cursor_byte = self.input.len();
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor_byte > 0 {
            self.cursor_byte = prev_char_boundary(&self.input, self.cursor_byte);
        }
    }

    pub fn move_right(&mut self) {
        if self.cursor_byte < self.input.len() {
            self.cursor_byte = next_char_boundary(&self.input, self.cursor_byte);
        }
    }

    pub fn cycle_pill(&mut self, forward: bool) {
        if forward {
            self.active_pill = (self.active_pill + 1) % TYPE_PILLS.len();
        } else {
            self.active_pill = (self.active_pill + TYPE_PILLS.len() - 1) % TYPE_PILLS.len();
        }
    }

    pub fn set_pill(&mut self, idx: usize) -> bool {
        if idx < TYPE_PILLS.len() && idx != self.active_pill {
            self.active_pill = idx;
            true
        } else {
            false
        }
    }

    pub fn cycle_match_mode(&mut self, forward: bool) {
        self.match_mode = if forward {
            self.match_mode.next()
        } else {
            self.match_mode.prev()
        };
    }

    pub fn set_match_mode(&mut self, mode: MatchMode) -> bool {
        if self.match_mode != mode {
            self.match_mode = mode;
            true
        } else {
            false
        }
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            self.list_state.select(None);
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let max = (self.hits.len() - 1) as isize;
        let next = (cur + delta).clamp(0, max) as usize;
        self.list_state.select(Some(next));
    }

    /// Jump selection forward or backward to the next distinct match tier
    /// (Exact -> Prefix -> Substring -> Fuzzy -> Typo).
    pub fn jump_match_tier(&mut self, forward: bool) {
        if self.hits.is_empty() {
            self.list_state.select(None);
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0);
        let cur_tier = self.hits[cur].hit.kind.tier();

        if forward {
            for i in (cur + 1)..self.hits.len() {
                if self.hits[i].hit.kind.tier() != cur_tier {
                    self.list_state.select(Some(i));
                    return;
                }
            }
            self.list_state.select(Some(self.hits.len() - 1));
        } else {
            let mut idx = cur;
            while idx > 0 && self.hits[idx].hit.kind.tier() == cur_tier {
                idx -= 1;
            }
            if self.hits[idx].hit.kind.tier() != cur_tier {
                let target_tier = self.hits[idx].hit.kind.tier();
                while idx > 0 && self.hits[idx - 1].hit.kind.tier() == target_tier {
                    idx -= 1;
                }
                self.list_state.select(Some(idx));
            } else {
                self.list_state.select(Some(0));
            }
        }
    }

    pub fn selected_hit(&self) -> Option<&DisplayHit> {
        let idx = self.list_state.selected()?;
        self.hits.get(idx)
    }

    /// Show the results of the latest search. Returns false if `reply` belongs to an earlier one.
    fn apply_reply(&mut self, reply: SearchReply) -> bool {
        if reply.gen_id < self.current_gen {
            return false;
        }
        self.hits = reply.hits;
        self.total_matches = reply.total_matches;
        self.files_scanned = reply.files_scanned;
        self.elapsed_ms = reply.elapsed_ms;
        if self.active_query.content_query != reply.query.content_query {
            self.preview_key = None; // the matching lines differ, even in the same file
        }
        self.active_query = reply.query;
        self.searching = false;
        if self.hits.is_empty() {
            self.list_state.select(None);
        } else {
            let sel = self
                .list_state
                .selected()
                .unwrap_or(0)
                .min(self.hits.len() - 1);
            self.list_state.select(Some(sel));
        }
        let new_key = self
            .selected_hit()
            .map(|h| (h.hit.source, h.hit.entry_idx, h.content.as_ref().map(|c| c.line_no)));
        if new_key != self.preview_key {
            self.preview_key = None;
        }
        true
    }

    fn refresh_preview_if_needed(&mut self, set: &IndexSet) {
        if !self.show_preview || self.is_landing_mode() {
            return;
        }
        let Some(selected) = self.selected_hit() else {
            self.preview_key = None;
            self.preview = PreviewData::default();
            self.text = None;
            self.preview_focused = false;
            return;
        };
        let hit = selected.hit;
        let focus_line = selected.content.as_ref().map(|c| c.line_no);
        let key = (hit.source, hit.entry_idx, focus_line);
        if self.preview_key == Some(key) {
            return;
        }
        let mut path_buf = Vec::with_capacity(256);
        if let Some((_, entry)) = set.resolve(&hit, &mut path_buf) {
            self.preview = build_preview(&path_buf, TypeFlags(entry.type_flags));
            let pattern = self.active_query.content_query.as_deref();
            self.show_text(TextView::load(&path_buf, pattern), focus_line);
            self.preview_key = Some(key);
        }
    }

    /// Show `text` from the top, or at the match on `focus_line` (1-based).
    fn show_text(&mut self, text: Option<TextView>, focus_line: Option<usize>) {
        let matches = text.as_ref().map_or(&[][..], |t| &t.matches);
        self.current_match = focus_line
            .and_then(|line| matches.iter().position(|&m| m + 1 == line))
            .unwrap_or(0);
        self.preview_reveal = matches.get(self.current_match).copied();
        self.preview_top = 0;
        self.text = text;
    }

    fn preview_line_count(&self) -> usize {
        match &self.text {
            Some(text) => text.line_count(),
            None => self.preview.body_lines.len(),
        }
    }

    /// 0-based line of the current match in the preview.
    fn current_match_line(&self) -> Option<usize> {
        self.text.as_ref()?.matches.get(self.current_match).copied()
    }

    /// Scroll the preview; the upper limit depends on line wrapping and is applied when drawing.
    fn scroll_preview(&mut self, delta: isize) {
        self.preview_reveal = None;
        self.preview_top = self
            .preview_top
            .saturating_add_signed(delta)
            .min(self.preview_line_count().saturating_sub(1));
    }

    fn scroll_preview_page(&mut self, down: bool) {
        let page = self.preview_visible.saturating_sub(1).max(1) as isize;
        self.scroll_preview(if down { page } else { -page });
    }

    /// Go to the next or previous matching line in the previewed file, wrapping around at the ends.
    fn step_match(&mut self, forward: bool) {
        let count = self.text.as_ref().map_or(0, |t| t.matches.len());
        if !self.show_preview || count == 0 {
            self.status_notice = Some(if self.active_query.content_query.is_some() {
                "No matches in the preview.".into()
            } else {
                "Add /text to the query to search inside files.".into()
            });
            return;
        }
        self.current_match = if forward {
            (self.current_match + 1) % count
        } else {
            (self.current_match + count - 1) % count
        };
        self.preview_reveal = self.current_match_line();
    }

    fn focus_preview(&mut self) {
        if !self.is_landing_mode() && !self.hits.is_empty() {
            self.show_preview = true;
            self.preview_focused = true;
        }
    }

    fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
        self.preview_focused = false;
    }
}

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
                job.set.search(&job.query, &ctx, Some(&job.cancel), Some(TUI_TOP_K))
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
    let own_version = || std::fs::metadata(own_path.as_ref()?).ok().map(|m| fingerprint(&m));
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
                            if is_dir { Some(path) } else { parent_path(&path).map(<[u8]>::to_vec) }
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
                            Some((_, true)) => Some("Cannot open a directory in the editor.".into()),
                            Some((path, false)) => {
                                tty.suspend();
                                let result =
                                    open_in_cli_editor(&opts.editor, Path::new(OsStr::from_bytes(&path)), None);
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
                                if let Some((_, entry)) = set.resolve(&selected.hit, &mut path_buf) {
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
                                        state.current_match = current.min(matches.saturating_sub(1));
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
                                dispatch_search(&mut state, &latest_set, &job_tx, &mut active_cancel);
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
                            state.status_notice =
                                Some(match open_folder(Path::new(OsStr::from_bytes(&path)), is_dir) {
                                    Ok(folder) => format!(
                                        "Opening {}",
                                        sanitize_for_terminal(folder.as_os_str().as_bytes())
                                    ),
                                    Err(e) => e,
                                });
                        }
                    }
                    KeyOutcome::UpdateIndex => match &opts.update_cfg {
                        None => {
                            state.status_notice = Some(
                                "Only root can update the system index: sudo flocate --update".into(),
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
            format!("Copied through the terminal (if it does not paste, install wl-clipboard or xclip): {shown}")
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOutcome {
    None,
    Navigation,
    QueryChanged,
    Confirm,
    OpenEditor,
    CopyPath,
    OpenFolder,
    UpdateIndex,
    ShowUsage,
    CloseUsage,
    QuitCancel,
}

fn handle_key(state: &mut TuiState, key: KeyEvent) -> KeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if state.preview_focused && !ctrl && !alt {
        match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::F(5) | KeyCode::Char('q' | 'h') => {
                state.preview_focused = false;
            }
            KeyCode::Down | KeyCode::Char('j') => state.scroll_preview(1),
            KeyCode::Up | KeyCode::Char('k') => state.scroll_preview(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => state.scroll_preview_page(true),
            KeyCode::PageUp => state.scroll_preview_page(false),
            KeyCode::Home | KeyCode::Char('g') => state.scroll_preview(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => state.scroll_preview(isize::MAX),
            KeyCode::Char('n') => state.step_match(true),
            KeyCode::Char('N' | 'p') => state.step_match(false),
            KeyCode::Enter => return KeyOutcome::Confirm,
            KeyCode::F(2) => state.toggle_preview(),
            _ => {}
        }
        return KeyOutcome::None;
    }

    if ctrl {
        return match key.code {
            KeyCode::Char('c') => KeyOutcome::QuitCancel,
            KeyCode::Char('e') => KeyOutcome::OpenEditor,
            KeyCode::Char('g') => {
                state.toggle_content_grep();
                KeyOutcome::QueryChanged
            }
            KeyCode::Char('j') | KeyCode::Char('n') => {
                state.move_selection(1);
                KeyOutcome::Navigation
            }
            KeyCode::Char('k') | KeyCode::Char('p') => {
                state.move_selection(-1);
                KeyOutcome::Navigation
            }
            KeyCode::Down => {
                state.jump_match_tier(true);
                KeyOutcome::Navigation
            }
            KeyCode::Up => {
                state.jump_match_tier(false);
                KeyOutcome::Navigation
            }
            KeyCode::Char('f') => {
                state.cycle_match_mode(!shift);
                KeyOutcome::QueryChanged
            }
            KeyCode::Char('u') => {
                if state.clear_input() {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('w') => {
                if state.delete_word_back() {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('o') => {
                state.toggle_preview();
                KeyOutcome::Navigation
            }
            _ => KeyOutcome::None,
        };
    }

    if alt {
        return match key.code {
            KeyCode::Char('c' | 'C') => KeyOutcome::CopyPath,
            KeyCode::Char('u' | 'U') => KeyOutcome::UpdateIndex,
            KeyCode::Char('d' | 'D') => KeyOutcome::ShowUsage,
            KeyCode::Char('l' | 'L') => KeyOutcome::OpenFolder,
            KeyCode::Char('o' | 'O') => {
                state.sort = state.sort.next();
                state.list_state.select(None); // show the top of the new order
                KeyOutcome::QueryChanged
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                state.step_match(true);
                KeyOutcome::None
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                state.step_match(false);
                KeyOutcome::None
            }
            KeyCode::Right => {
                state.focus_preview();
                KeyOutcome::Navigation
            }
            KeyCode::Left => {
                state.preview_focused = false;
                KeyOutcome::None
            }
            KeyCode::Char(c @ '1'..='8') => {
                let idx = (c as u8 - b'1') as usize;
                if state.set_pill(idx) {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if state.set_match_mode(MatchMode::Exact) {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if state.set_match_mode(MatchMode::Substring) {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                if state.set_match_mode(MatchMode::Fuzzy) {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Char('b') | KeyCode::Char('B') => {
                if state.set_match_mode(MatchMode::Typo) {
                    KeyOutcome::QueryChanged
                } else {
                    KeyOutcome::None
                }
            }
            KeyCode::Down => {
                state.jump_match_tier(true);
                KeyOutcome::Navigation
            }
            KeyCode::Up => {
                state.jump_match_tier(false);
                KeyOutcome::Navigation
            }
            _ => KeyOutcome::None,
        };
    }

    match key.code {
        KeyCode::Esc => KeyOutcome::QuitCancel,
        KeyCode::Enter => KeyOutcome::Confirm,
        KeyCode::Tab => {
            state.cycle_pill(true);
            KeyOutcome::QueryChanged
        }
        KeyCode::BackTab => {
            state.cycle_pill(false);
            KeyOutcome::QueryChanged
        }
        KeyCode::F(2) => {
            state.toggle_preview();
            KeyOutcome::Navigation
        }
        KeyCode::F(5) => {
            state.focus_preview();
            KeyOutcome::Navigation
        }
        KeyCode::F(3) => {
            state.cycle_match_mode(!shift);
            KeyOutcome::QueryChanged
        }
        KeyCode::F(4) => {
            state.jump_match_tier(!shift);
            KeyOutcome::Navigation
        }
        KeyCode::Down => {
            state.move_selection(1);
            KeyOutcome::Navigation
        }
        KeyCode::Up => {
            state.move_selection(-1);
            KeyOutcome::Navigation
        }
        KeyCode::PageDown => {
            state.move_selection(15);
            KeyOutcome::Navigation
        }
        KeyCode::PageUp => {
            state.move_selection(-15);
            KeyOutcome::Navigation
        }
        KeyCode::Left => {
            state.move_left();
            KeyOutcome::None
        }
        KeyCode::Right => {
            state.move_right();
            KeyOutcome::None
        }
        KeyCode::Home => {
            state.cursor_byte = 0;
            KeyOutcome::None
        }
        KeyCode::End => {
            state.cursor_byte = state.input.len();
            KeyOutcome::None
        }
        KeyCode::Backspace => {
            if state.backspace() {
                KeyOutcome::QueryChanged
            } else {
                KeyOutcome::None
            }
        }
        KeyCode::Delete => {
            if state.delete_forward() {
                KeyOutcome::QueryChanged
            } else {
                KeyOutcome::None
            }
        }
        KeyCode::Char(c) => {
            state.insert_char(c);
            KeyOutcome::QueryChanged
        }
        _ => KeyOutcome::None,
    }
}

fn draw_ui(frame: &mut Frame, state: &mut TuiState, set: &IndexSet) {
    if let Some(pane) = &mut state.usage {
        let notice = state.status_notice.as_deref().or(state.updating_index.then_some(UPDATING_INDEX));
        pane.draw(frame, notice);
        return;
    }
    if state.is_landing_mode() {
        draw_landing(frame, state, set);
        return;
    }

    let area = frame.area();
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Search input
            Constraint::Length(1), // Type pills bar
            Constraint::Length(1), // Fuzzy level pills bar
            Constraint::Min(5),    // Results (+ optional preview)
            Constraint::Length(1), // Footer help
        ])
        .split(area);

    draw_search_bar(frame, vertical[0], state, set.counts().entries);
    draw_type_pills(frame, vertical[1], state);
    draw_mode_pills(frame, vertical[2], state);

    if state.show_preview && vertical[3].width >= 60 {
        let split_dir = if vertical[3].width >= 100 {
            Direction::Horizontal
        } else {
            Direction::Vertical
        };
        let chunks = Layout::default()
            .direction(split_dir)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(vertical[3]);
        draw_results(frame, chunks[0], state, set);
        draw_preview(frame, chunks[1], state);
    } else {
        if state.preview_focused {
            state.preview_focused = false;
            state.status_notice = Some("The window is too narrow for the preview.".into());
        }
        draw_results(frame, vertical[3], state, set);
    }

    draw_footer(frame, vertical[4], state);
}

/// Google-inspired clean centered landing view shown when the search bar starts empty.
fn draw_landing(frame: &mut Frame, state: &TuiState, set: &IndexSet) {
    let area = frame.area();
    let use_big_logo = area.height >= 17 && area.width >= 54;
    let logo_height = if use_big_logo { 5 } else { 1 };

    let content_height = logo_height + 1 + 1 + 3 + 1 + 1 + 1 + 1;
    let top_pad = area.height.saturating_sub(content_height) / 2;

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_pad),
            Constraint::Length(logo_height), // Logo
            Constraint::Length(1),           // Subtitle
            Constraint::Length(1),           // Gap
            Constraint::Length(3),           // Centered search box
            Constraint::Length(1),           // Gap
            Constraint::Length(1),           // Quick action hints
            Constraint::Length(1),           // Syntax tips
            Constraint::Length(1),           // Index stats
            Constraint::Min(0),
        ])
        .split(area);

    // 1. Colorful `flocate` wordmark
    let logo_lines: Vec<Line> = if use_big_logo {
        big_logo_lines()
    } else {
        vec![compact_logo_line()]
    };
    frame.render_widget(
        Paragraph::new(logo_lines).alignment(Alignment::Center),
        rows[1],
    );

    // 2. Subtitle
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "Fast fuzzy file & content search",
            Style::default().fg(MUTED_UI_FG),
        )))
        .alignment(Alignment::Center),
        rows[2],
    );

    // 3. Centered rounded search bar
    let box_width = area.width.saturating_sub(6).clamp(20, 74).min(area.width);
    let left_pad = area.width.saturating_sub(box_width) / 2;
    let search_rect = Rect {
        x: area.x + left_pad,
        y: rows[4].y,
        width: box_width,
        height: 3,
    };

    let is_grep = find_content_slash(&state.input).is_some();
    let border_color = if is_grep {
        Color::LightGreen
    } else {
        Color::Cyan
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(search_rect);

    let prefix = " ⌕ ";
    let mut spans = vec![Span::styled(
        prefix,
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD),
    )];
    if state.input.is_empty() {
        spans.push(Span::styled(
            "Search files, @conf, or /text to grep inside files...",
            Style::default().fg(MUTED_UI_FG),
        ));
    } else if let Some(slash_idx) = find_content_slash(&state.input) {
        spans.push(Span::raw(&state.input[..slash_idx]));
        spans.push(Span::styled(
            &state.input[slash_idx..],
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::raw(state.input.as_str()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).block(block), search_rect);

    let before_cursor_w = state.input[..state.cursor_byte].chars().count() as u16;
    let cursor_x = (inner.x + 3 + before_cursor_w).min(inner.x + inner.width.saturating_sub(1));
    frame.set_cursor_position((cursor_x, inner.y));

    // 4. Google-like pill buttons row
    let pills = Line::from(vec![
        Span::styled(" Tab ", Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(" Type: {}   ", TYPE_PILLS[state.active_pill].0),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(" F3 ", Style::default().fg(Color::Black).bg(Color::LightYellow).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!(" Mode: {}   ", state.match_mode.label()),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(" Ctrl+G ", Style::default().fg(Color::Black).bg(Color::LightGreen).add_modifier(Modifier::BOLD)),
        Span::styled(" Grep in files", Style::default().fg(Color::Gray)),
    ]);
    frame.render_widget(Paragraph::new(pills).alignment(Alignment::Center), rows[6]);

    // 5. Examples line
    let tips = Line::from(vec![
        Span::styled("Examples: ", Style::default().fg(MUTED_UI_FG)),
        Span::styled("ngnix", Style::default().fg(Color::LightYellow)),
        Span::styled("  •  ", Style::default().fg(MUTED_UI_FG)),
        Span::styled("etc conf", Style::default().fg(Color::LightYellow)),
        Span::styled("  •  ", Style::default().fg(MUTED_UI_FG)),
        Span::styled("@conf changed:7d", Style::default().fg(Color::LightCyan)),
        Span::styled("  •  ", Style::default().fg(MUTED_UI_FG)),
        Span::styled("@conf /listen 80", Style::default().fg(Color::LightGreen)),
    ]);
    frame.render_widget(Paragraph::new(tips).alignment(Alignment::Center), rows[7]);

    // 6. Index count + submit hint
    let scope = format!(
        "{} files in {}",
        format_with_commas(set.counts().entries),
        set.scope_label()
    );
    let mut indexed_str = format!(
        "Enter to search  •  {scope}, updated {}  •  Alt+U to update  •  Alt+D for disk usage  •  Esc to quit",
        set.updated_label()
    );
    if indexed_str.chars().count() > area.width as usize {
        indexed_str = format!("Enter to search  •  {scope}  •  Alt+D for disk usage  •  Esc to quit");
    }
    if state.updating_index {
        indexed_str = UPDATING_INDEX.into();
    } else if let Some(notice) = &state.status_notice {
        indexed_str = notice.clone();
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            indexed_str,
            Style::default().fg(MUTED_UI_FG),
        )))
        .alignment(Alignment::Center),
        rows[8],
    );
}

/// Per-letter logo colors, matching `src/web/logo.svg`. Terminals that do not announce
/// 24-bit color get the closest of the 16 standard colors.
fn logo_colors() -> [Color; 7] {
    let truecolor = std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit");
    if truecolor {
        [
            Color::Rgb(0x6c, 0x7b, 0xff),
            Color::Rgb(0xff, 0x5d, 0x73),
            Color::Rgb(0xff, 0xb0, 0x20),
            Color::Rgb(0xb0, 0x6c, 0xff),
            Color::Rgb(0x22, 0xc0, 0x8a),
            Color::Rgb(0xff, 0x5d, 0x73),
            Color::Rgb(0x25, 0xb8, 0xe6),
        ]
    } else {
        [
            Color::LightBlue,
            Color::LightRed,
            Color::LightYellow,
            Color::LightMagenta,
            Color::LightGreen,
            Color::LightRed,
            Color::LightCyan,
        ]
    }
}

fn big_logo_lines() -> Vec<Line<'static>> {
    // 5-line clean block wordmark for `flocate` in the logo colors.
    let colors = logo_colors();
    let letters: &[(&[&str; 5], Color)] = &[
        (
            &[
                " ▄▀▀ ",
                " █▄  ",
                " █   ",
                " █   ",
                " ▀   ",
            ],
            colors[0],
        ),
        (
            &[
                " █  ",
                " █  ",
                " █  ",
                " █  ",
                " ▀▄ ",
            ],
            colors[1],
        ),
        (
            &[
                "      ",
                " ▄▀▀▄ ",
                " █  █ ",
                " █  █ ",
                "  ▀▀  ",
            ],
            colors[2],
        ),
        (
            &[
                "      ",
                " ▄▀▀▀ ",
                " █    ",
                " █    ",
                "  ▀▀▀ ",
            ],
            colors[3],
        ),
        (
            &[
                "      ",
                " ▄▀▀▄ ",
                "  ▄▄█ ",
                " █  █ ",
                "  ▀▀▀ ",
            ],
            colors[4],
        ),
        (
            &[
                "  █  ",
                " ▀█▀ ",
                "  █  ",
                "  █  ",
                "  ▀▄ ",
            ],
            colors[5],
        ),
        (
            &[
                "      ",
                " ▄▀▀▄ ",
                " █▀▀▀ ",
                " █    ",
                "  ▀▀▀ ",
            ],
            colors[6],
        ),
    ];

    (0..5)
        .map(|row| {
            let spans: Vec<Span<'static>> = letters
                .iter()
                .map(|(art, color)| {
                    Span::styled(
                        art[row],
                        Style::default().fg(*color).add_modifier(Modifier::BOLD),
                    )
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

fn compact_logo_line() -> Line<'static> {
    let chars = ["f", "l", "o", "c", "a", "t", "e"].into_iter().zip(logo_colors());
    Line::from(
        chars
            .map(|(ch, c)| Span::styled(ch, Style::default().fg(c).add_modifier(Modifier::BOLD)))
            .collect::<Vec<_>>(),
    )
}

fn draw_search_bar(frame: &mut Frame, area: Rect, state: &TuiState, total_indexed: u64) {
    let is_grep = state.active_query.content_query.is_some()
        || find_content_slash(&state.input).is_some();

    let status = if state.searching {
        if is_grep {
            format!(" grepping files… ({} indexed) ", format_with_commas(total_indexed))
        } else {
            format!(" searching… ({} indexed) ", format_with_commas(total_indexed))
        }
    } else if let Some(scanned) = state.files_scanned {
        // Reading stops at the limit, so then there can be more matches.
        let first = if state.total_matches >= TUI_MAX_VERIFIED { "first " } else { "" };
        format!(
            " {first}{} matches ({:.1} ms | {} files read) ",
            state.total_matches, state.elapsed_ms, scanned
        )
    } else {
        format!(
            " {} matches ({:.1} ms | {} indexed) ",
            state.total_matches,
            state.elapsed_ms,
            format_with_commas(total_indexed)
        )
    };

    let border_color = if is_grep {
        Color::LightGreen
    } else {
        Color::Cyan
    };
    let title = if is_grep {
        " flocate [grep] "
    } else {
        " flocate "
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title)
        .title_bottom(Line::from(status).right_aligned())
        .border_style(Style::default().fg(border_color));

    let inner = block.inner(area);
    let prefix = "> ";

    // Color the `/content` portion in LightGreen so filename vs grep query is immediately clear.
    let mut spans = vec![Span::styled(
        prefix,
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(slash_idx) = find_content_slash(&state.input) {
        spans.push(Span::raw(&state.input[..slash_idx]));
        spans.push(Span::styled(
            &state.input[slash_idx..],
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::raw(state.input.as_str()));
    }

    let para = Paragraph::new(Line::from(spans)).block(block);
    frame.render_widget(para, area);

    let prefix_w = prefix.len() as u16;
    let before_cursor_w = state.input[..state.cursor_byte].chars().count() as u16;
    let cx = (inner.x + prefix_w + before_cursor_w).min(inner.x + inner.width.saturating_sub(1));
    frame.set_cursor_position((cx, inner.y));
}

fn draw_type_pills(frame: &mut Frame, area: Rect, state: &TuiState) {
    let mut spans: Vec<Span> = Vec::with_capacity(TYPE_PILLS.len() * 2 + 1);
    spans.push(Span::styled(" Type: ", Style::default().fg(MUTED_UI_FG)));

    for (idx, &(label, _)) in TYPE_PILLS.iter().enumerate() {
        let num = idx + 1;
        let text = format!(" {num}:{label} ");
        if idx == state.active_pill {
            spans.push(Span::styled(
                text,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(text, Style::default().fg(Color::Gray)));
        }
        spans.push(Span::raw(" "));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_mode_pills(frame: &mut Frame, area: Rect, state: &TuiState) {
    let mut spans: Vec<Span> = Vec::with_capacity(MatchMode::ALL.len() * 2 + 2);
    spans.push(Span::styled(" Mode: ", Style::default().fg(MUTED_UI_FG)));

    for &mode in MatchMode::ALL {
        let text = format!(" {}:{} ", mode.short_key(), mode.label());
        if mode == state.match_mode {
            spans.push(Span::styled(
                text,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(text, Style::default().fg(Color::Gray)));
        }
        spans.push(Span::raw(" "));
    }

    spans.push(Span::styled("  Sort: ", Style::default().fg(MUTED_UI_FG)));
    let sort_style = match state.sort {
        SortOrder::Best => Style::default().fg(Color::Gray),
        _ => Style::default().fg(Color::Black).bg(Color::LightCyan).add_modifier(Modifier::BOLD),
    };
    spans.push(Span::styled(format!(" {} ", state.sort.label()), sort_style));
    spans.push(Span::styled(
        " (Alt+O: sort  F3: mode  Ctrl+G: grep)",
        Style::default().fg(MUTED_UI_FG),
    ));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// In front of the selected result.
const ROW_MARKER: &str = "▸ ";

fn text_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Shorten `dir`, which ends with `/`, to at most `max` columns by leaving out directories in the middle:
/// `/home/…/project/src/`. The last ones say the most, so as many of them as possible are kept.
fn shorten_dir(dir: String, max: usize) -> String {
    if text_width(&dir) <= max {
        return dir;
    }
    // Where each directory name starts, except the first one.
    let starts: Vec<usize> =
        dir.match_indices('/').map(|(i, _)| i + 1).filter(|&i| i > 1 && i < dir.len()).collect();
    let first = &dir[..starts.first().copied().unwrap_or(0)];
    for head in [first, ""] {
        for &start in &starts {
            let shorter = format!("{head}…/{}", &dir[start..]);
            if text_width(&shorter) <= max {
                return shorter;
            }
        }
    }
    // Not even the last name fits: keep its end.
    let last = starts.last().copied().unwrap_or(0);
    dir[last..]
        .char_indices()
        .skip(1)
        .map(|(i, _)| format!("…{}", &dir[last + i..]))
        .find(|shorter| text_width(shorter) <= max)
        .unwrap_or_else(|| "…/".to_string())
}

fn draw_results(frame: &mut Frame, area: Rect, state: &mut TuiState, set: &IndexSet) {
    let selected_idx = state.list_state.selected();
    let row_width = (area.width as usize).saturating_sub(2 + text_width(ROW_MARKER)); // 2 for the borders

    let items: Vec<ListItem> = state
        .hits
        .iter()
        .enumerate()
        .map(|(row_idx, disp)| {
            let is_selected = selected_idx == Some(row_idx);
            let Some((index, entry)) = set.entry(disp.hit.source, disp.hit.entry_idx) else {
                return ListItem::new(Line::raw(""));
            };
            let dir_path = index.dir_path(entry.dir_id).unwrap_or(b"");
            let name = index.entry_name(entry).unwrap_or(b"");
            let noise = index
                .dirs()
                .get(entry.dir_id as usize)
                .map(|d| d.noise_level)
                .unwrap_or(0);
            let tf = TypeFlags(entry.type_flags);

            let row_bg = if is_selected {
                Some(SELECTED_BG)
            } else {
                None
            };

            let (badge, badge_color) = tui_badge_style(tf, is_selected);
            let mut spans = Vec::new();

            let mut badge_st = Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::BOLD);
            if let Some(bg) = row_bg {
                badge_st = badge_st.bg(bg);
            }
            spans.push(Span::styled(format!("[{badge}] "), badge_st));

            if let Some(detail) = state.active_query.detail() {
                let text = format!("{:>w$}  ", detail.format(disp.hit.value), w = detail.width());
                let mut style = Style::default().fg(Color::LightCyan);
                if let Some(bg) = row_bg {
                    style = style.bg(bg);
                }
                spans.push(Span::styled(text, style));
            }

            let mut dir_style = if is_selected {
                Style::default().fg(SELECTED_DIR_FG)
            } else if noise >= 2 {
                Style::default().fg(NOISE_DIR_FG)
            } else {
                Style::default().fg(Color::Gray)
            };
            if let Some(bg) = row_bg {
                dir_style = dir_style.bg(bg);
            }

            let mut dir_str = sanitize_for_terminal(dir_path);
            if dir_path != b"/" && !dir_path.ends_with(b"/") {
                dir_str.push('/');
            }
            // The name matters most, then the start of the line found in the file.
            let mut reserved = text_width(&sanitize_for_terminal(name));
            if let Some(cm) = &disp.content {
                let line = text_width(&cm.line_text).min(row_width / 3);
                reserved += text_width(&format!(":{} ", cm.line_no)) + line;
            }
            let used: usize = spans.iter().map(Span::width).sum();
            let dir_str = shorten_dir(dir_str, row_width.saturating_sub(used + reserved));
            spans.push(Span::styled(dir_str, dir_style));

            let marks = highlight_positions(name, &state.active_query.terms);
            let mut base_name_style = if is_selected {
                if tf.contains(TypeFlags::DIR) {
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                }
            } else if noise >= 2 {
                Style::default().fg(NOISE_NAME_FG)
            } else if tf.contains(TypeFlags::DIR) {
                Style::default()
                    .fg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Reset)
            };
            if let Some(bg) = row_bg {
                base_name_style = base_name_style.bg(bg);
            }

            let mut hl_style = if is_selected {
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD)
            };
            if let Some(bg) = row_bg {
                hl_style = hl_style.bg(bg);
            }

            build_highlighted_spans(name, &marks, base_name_style, hl_style, &mut spans);

            // If this hit came from content grep, show `:line  snippet` right after the filename!
            if let Some(ref cm) = disp.content {
                let mut ln_style = Style::default().fg(Color::LightCyan);
                let mut snip_style = Style::default().fg(if is_selected {
                    SELECTED_DIR_FG
                } else {
                    MUTED_UI_FG
                });
                if let Some(bg) = row_bg {
                    ln_style = ln_style.bg(bg);
                    snip_style = snip_style.bg(bg);
                }
                spans.push(Span::styled(format!(":{} ", cm.line_no), ln_style));
                let pattern = state.active_query.content_query.as_deref().unwrap_or("");
                let marks = content_marks(&cm.line_text, pattern);
                let found_style = snip_style.fg(Color::LightYellow);
                build_highlighted_spans(cm.line_text.as_bytes(), &marks, snip_style, found_style, &mut spans);
            }

            let mut item = ListItem::new(Line::from(spans));
            if let Some(bg) = row_bg {
                item = item.style(Style::default().bg(bg));
            }
            item
        })
        .collect();

    let tier_suffix = state
        .selected_hit()
        .map(|h| {
            if let Some(ref cm) = h.content {
                format!(" | Grep line {} ", cm.line_no)
            } else {
                format!(" | Match: {} ", h.hit.kind.label())
            }
        })
        .unwrap_or_else(|| " ".to_string());

    let title = if state.hits.len() < state.total_matches {
        format!(
            " Results (showing top {} of {}){tier_suffix}",
            state.hits.len(),
            state.total_matches
        )
    } else {
        format!(" Results ({}){tier_suffix}", state.hits.len())
    };

    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(title))
        .highlight_style(Style::default().bg(SELECTED_BG))
        .highlight_symbol(ROW_MARKER);

    frame.render_stateful_widget(list, area, &mut state.list_state);
}

fn draw_preview(frame: &mut Frame, area: Rect, state: &mut TuiState) {
    let mut block = Block::default().borders(Borders::ALL).title(preview_title(state));
    if state.preview_focused {
        block = block.border_style(Style::default().fg(Color::LightGreen));
    }
    let inner = block.inner(area);

    if state.preview.metadata_lines.is_empty() {
        let p = Paragraph::new("No file selected.")
            .style(Style::default().fg(MUTED_UI_FG))
            .block(block);
        frame.render_widget(p, area);
        return;
    }

    let width = inner.width as usize;
    let mut rows: Vec<Line> = Vec::new();
    for m in &state.preview.metadata_lines {
        for part in wrap_chars(m, width) {
            rows.push(Line::styled(part, Style::default().fg(Color::LightCyan)));
        }
    }
    rows.push(Line::styled("─".repeat(width), Style::default().fg(MUTED_UI_FG)));

    let height = (inner.height as usize).saturating_sub(rows.len());
    place_preview(state, width, height);
    let current = state.current_match_line();
    let mut used = 0;
    state.preview_visible = 0;
    for idx in state.preview_top..state.preview_line_count() {
        if used >= height {
            break;
        }
        let style = if current == Some(idx) {
            Style::default()
                .fg(Color::LightYellow)
                .bg(SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else if state.text.as_ref().is_some_and(|t| t.matches.binary_search(&idx).is_ok()) {
            Style::default().fg(Color::LightYellow)
        } else {
            Style::default()
        };
        let parts = preview_rows(state, idx, width);
        used += parts.len();
        if used <= height {
            state.preview_visible += 1;
        }
        rows.extend(parts.into_iter().map(|part| Line::styled(part, style)));
    }
    frame.render_widget(Paragraph::new(rows).block(block), area);
}

fn preview_title(state: &TuiState) -> String {
    if state.preview.body_title.is_empty() {
        return " Preview ".to_string();
    }
    let mut title = format!(" {}", state.preview.body_title);
    if let Some(text) = &state.text {
        if let Some(line) = state.current_match_line() {
            title.push_str(&format!(
                " | Match {} of {} (line {})",
                state.current_match + 1,
                text.matches.len(),
                line + 1
            ));
        }
        if text.truncated {
            title.push_str(" | first 2 MiB");
        }
    }
    title.push(' ');
    title
}

/// Apply a pending reveal and keep the last page filled, now that the size of the pane is known.
fn place_preview(state: &mut TuiState, width: usize, height: usize) {
    let count = state.preview_line_count();
    if count == 0 || height == 0 {
        return;
    }
    let rows = |idx: usize| preview_rows(state, idx, width).len();
    // The first line when as many lines as fit in `budget` rows are shown before `end`.
    let first_before = |end: usize, mut budget: usize| {
        let mut first = end;
        while first > 0 {
            let n = rows(first - 1);
            if n > budget {
                break;
            }
            budget -= n;
            first -= 1;
        }
        first
    };

    let mut top = state.preview_top;
    if let Some(line) = state.preview_reveal.filter(|&l| l < count) {
        let visible = line >= top && line - top < height && {
            (top..=line).map(rows).sum::<usize>() <= height
        };
        if !visible {
            let context = (height / 3).min(height.saturating_sub(rows(line)));
            top = first_before(line, context);
        }
    }
    top = top.min(first_before(count, height).min(count - 1));
    state.preview_top = top;
    state.preview_reveal = None;
}

/// One line of the preview as it is shown: wrapped, with line numbers for text files.
fn preview_rows(state: &TuiState, idx: usize, width: usize) -> Vec<String> {
    let Some(text) = &state.text else {
        return wrap_chars(&state.preview.body_lines[idx], width);
    };
    let gutter = format!("{:>5} │ ", idx + 1);
    let indent = gutter.chars().count();
    wrap_chars(&text.line(idx), width.saturating_sub(indent))
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            if i == 0 {
                format!("{gutter}{part}")
            } else {
                format!("{:>1$}{part}", "│ ", indent)
            }
        })
        .collect()
}

/// Split `text` into parts of at most `width` terminal columns. Always returns at least one part.
fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut parts = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = if c.is_ascii() { 1 } else { Span::raw(c.to_string()).width() };
        if used + w > width && used > 0 {
            parts.push(String::new());
            used = 0;
        }
        used += w;
        if let Some(part) = parts.last_mut() {
            part.push(c);
        }
    }
    parts
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    if let Some(ref notice) = state.status_notice {
        let p = Paragraph::new(format!(" {notice}")).style(
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        );
        frame.render_widget(p, area);
        return;
    }
    if let Some(problem) = &state.active_query.problem {
        let p = Paragraph::new(format!(" {problem}")).style(Style::default().fg(Color::LightYellow));
        frame.render_widget(p, area);
        return;
    }
    if state.updating_index {
        let p = Paragraph::new(format!(" {UPDATING_INDEX}")).style(Style::default().fg(Color::LightYellow));
        frame.render_widget(p, area);
        return;
    }
    if state.preview_focused {
        let p = Paragraph::new(
            " Preview:  ↑↓: scroll  PgUp/PgDn: page  Home/End: top/end  n/N: next/previous match  Ctrl+E: edit  Enter: select  Esc: back to results",
        )
        .style(Style::default().fg(Color::LightGreen));
        frame.render_widget(p, area);
        return;
    }
    let preview_label = if state.show_preview {
        "F5: go to preview  F2: hide preview"
    } else {
        "F2: show preview"
    };
    let next_match = if state.text.as_ref().is_some_and(|t| t.matches.len() > 1) {
        "  Alt+N/P: next/previous match in file"
    } else {
        ""
    };
    let text = format!(
        " Enter: select  Ctrl+E: edit  Alt+C: copy path  Alt+L: open folder  Esc: cancel{next_match}  {preview_label}  Alt+↓/↑: jump tier  F3: mode  Ctrl+G /: grep  Tab: type  Alt+D: disk usage  Alt+U: update index"
    );
    let p = Paragraph::new(text).style(Style::default().fg(MUTED_UI_FG));
    frame.render_widget(p, area);
}

fn find_content_slash(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut in_quotes = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && b == b'/' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return Some(i);
        }
    }
    None
}

fn build_highlighted_spans(
    name: &[u8],
    marks: &[bool],
    base_style: Style,
    hl_style: Style,
    out: &mut Vec<Span<'static>>,
) {
    let mut i = 0;
    while i < name.len() {
        let is_hl = marks.get(i).copied().unwrap_or(false);
        let start = i;
        while i < name.len() && marks.get(i).copied().unwrap_or(false) == is_hl {
            i += 1;
        }
        let chunk = sanitize_for_terminal(&name[start..i]);
        out.push(Span::styled(
            chunk,
            if is_hl { hl_style } else { base_style },
        ));
    }
}

fn tui_badge_style(tf: TypeFlags, is_selected: bool) -> (&'static str, Color) {
    let badge = tf.primary_badge();
    let color = if tf.contains(TypeFlags::DIR) {
        if is_selected {
            Color::LightCyan
        } else {
            Color::LightBlue
        }
    } else if tf.contains(TypeFlags::CONF) {
        Color::LightYellow
    } else if tf.contains(TypeFlags::LIB) {
        Color::LightMagenta
    } else if tf.contains(TypeFlags::SCRIPT) || tf.contains(TypeFlags::BIN) {
        Color::LightGreen
    } else if tf.contains(TypeFlags::LOG) {
        Color::LightRed
    } else if tf.contains(TypeFlags::CODE) {
        Color::Cyan
    } else if tf.contains(TypeFlags::DOC) {
        Color::White
    } else if tf.contains(TypeFlags::ARCHIVE) {
        Color::LightRed
    } else if tf.contains(TypeFlags::MEDIA) {
        Color::LightMagenta
    } else if tf.contains(TypeFlags::LINK) {
        Color::LightCyan
    } else if is_selected {
        Color::Gray
    } else {
        MUTED_UI_FG
    };
    (badge, color)
}

fn prev_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.saturating_sub(1);
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn next_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    idx += 1;
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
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
mod tests {
    use super::*;
    use crate::search::matcher::MatchKind;

    #[test]
    fn landing_mode_waits_for_submit_before_showing_results() {
        let opts = TuiOptions {
            initial_input: String::new(),
            initial_mode: MatchMode::Typo,
            initial_sort: SortOrder::Best,
            base_types: TypeFlags::NONE,
            base_excludes: vec![],
            base_dir: None,
            no_check: true,
            editor: EditorConfig::default(),
            initial_usage: None,
            update_cfg: None,
        };
        let mut st = TuiState::new(&opts);
        assert!(st.is_landing_mode());

        // Typing, toggling grep, and switching pills stay on the landing screen until Enter
        st.insert_char('n');
        assert!(st.is_landing_mode());
        st.toggle_content_grep();
        assert_eq!(st.input, "n /");
        assert!(st.is_landing_mode());
        st.set_pill(1);
        assert!(st.is_landing_mode());

        // Submitting transitions to the results view
        assert!(st.submit_from_landing());
        assert!(!st.is_landing_mode());
    }

    #[test]
    fn tui_state_editing_type_pills_and_match_modes() {
        let opts = TuiOptions {
            initial_input: "ngnix".to_string(),
            initial_mode: MatchMode::Typo,
            initial_sort: SortOrder::Best,
            base_types: TypeFlags::CONF,
            base_excludes: vec![b"bak".to_vec()],
            base_dir: Some(b"/etc".to_vec()),
            no_check: true,
            editor: EditorConfig::default(),
            initial_usage: None,
            update_cfg: None,
        };
        let mut st = TuiState::new(&opts);
        assert_eq!(TYPE_PILLS[st.active_pill].0, "Conf");
        assert_eq!(st.match_mode, MatchMode::Typo);

        st.cycle_match_mode(true);
        assert_eq!(st.match_mode, MatchMode::Exact);
        assert_eq!(st.build_query().match_mode, MatchMode::Exact);
        st.cycle_match_mode(true);
        assert_eq!(st.match_mode, MatchMode::Substring);
        st.cycle_match_mode(true);
        assert_eq!(st.match_mode, MatchMode::Fuzzy);
        st.cycle_match_mode(false);
        assert_eq!(st.match_mode, MatchMode::Substring);

        let q = st.build_query();
        assert!(q.type_filter.contains(TypeFlags::CONF));
        assert_eq!(q.excludes, vec![b"bak".to_vec()]);
        assert_eq!(q.dir_filter.as_deref(), Some(&b"/etc"[..]));

        st.toggle_content_grep();
        assert_eq!(st.input, "ngnix /");
        st.insert_char('w');
        assert_eq!(st.build_query().content_query.as_deref(), Some("w"));
        st.toggle_content_grep();
        assert_eq!(st.input, "ngnix");

        st.insert_char(' ');
        st.insert_char('å');
        assert_eq!(st.input, "ngnix å");
        assert!(st.backspace());
        assert_eq!(st.input, "ngnix ");
        assert!(st.delete_word_back());
        assert_eq!(st.input, "");

        assert!(st.set_pill(1));
        assert_eq!(TYPE_PILLS[st.active_pill].0, "Dir");
        assert!(st.build_query().type_filter.contains(TypeFlags::DIR));
    }

    #[test]
    fn preview_scrolls_and_steps_through_matches() {
        use crate::tui::preview::TextView;
        use ratatui::backend::TestBackend;

        let path = std::env::temp_dir().join(format!("flocate-view-{}", std::process::id()));
        let body: String = (1..=100)
            .map(|i| match i {
                2 | 60 | 99 => format!("root {i}\n"),
                // Wraps, so that rows and lines differ.
                50..=59 => format!("{}\n", "x".repeat(150)),
                _ => format!("line {i}\n"),
            })
            .collect();
        std::fs::write(&path, body).unwrap();

        let mut st = TuiState::new(&TuiOptions {
            initial_input: "x /root".to_string(),
            initial_mode: MatchMode::Typo,
            initial_sort: SortOrder::Best,
            base_types: TypeFlags::NONE,
            base_excludes: vec![],
            base_dir: None,
            no_check: true,
            editor: EditorConfig::default(),
            initial_usage: None,
            update_cfg: None,
        });
        st.preview.metadata_lines = vec!["Path: x".into()];
        st.preview.body_title = "Contents".into();
        st.show_text(TextView::load(path.as_os_str().as_bytes(), Some("root")), Some(2));
        std::fs::remove_file(&path).unwrap();
        st.hits = vec![DisplayHit {
            hit: SearchHit { source: 0, entry_idx: 0, score: 0, kind: MatchKind::Exact, value: 0 },
            content: None,
        }];

        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        let mut draw = |st: &mut TuiState| -> String {
            term.draw(|f| draw_preview(f, f.area(), st)).unwrap();
            let buf = term.backend().buffer();
            buf.content().chunks(60).map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n").collect()
        };
        let press = |st: &mut TuiState, code, mods| handle_key(st, KeyEvent::new(code, mods));
        let none = KeyModifiers::NONE;

        let screen = draw(&mut st);
        assert!(screen.contains("Match 1 of 3 (line 2)") && screen.contains("    1 │ line 1"), "{screen}");

        // Works without entering the preview; the query is not changed.
        press(&mut st, KeyCode::Char('n'), KeyModifiers::ALT);
        let screen = draw(&mut st);
        assert!(screen.contains("Match 2 of 3 (line 60)") && screen.contains("   60 │ root 60"), "{screen}");

        press(&mut st, KeyCode::F(5), none);
        assert!(st.preview_focused);
        press(&mut st, KeyCode::Char('n'), none);
        assert!(draw(&mut st).contains("   99 │ root 99"));
        press(&mut st, KeyCode::Char('n'), none);
        assert!(draw(&mut st).contains("Match 1 of 3"));
        press(&mut st, KeyCode::Char('N'), KeyModifiers::SHIFT);
        assert!(draw(&mut st).contains("Match 3 of 3"));

        // Paging never skips a line, also where lines wrap.
        press(&mut st, KeyCode::Home, none);
        let mut seen = draw(&mut st);
        for _ in 0..40 {
            press(&mut st, KeyCode::PageDown, none);
            seen.push_str(&draw(&mut st));
        }
        for i in 1..=100 {
            assert!(seen.contains(&format!("{i:>5} │ ")), "line {i} was skipped");
        }
        // The last page stays filled, and scrolling up from it takes effect at once.
        let top = st.preview_top;
        assert!(top < 90);
        press(&mut st, KeyCode::End, none);
        draw(&mut st);
        assert_eq!(st.preview_top, top);
        press(&mut st, KeyCode::Up, none);
        draw(&mut st);
        assert_eq!(st.preview_top, top - 1);

        // Letters do not reach the query, and Esc returns to the results instead of quitting.
        press(&mut st, KeyCode::Char('z'), none);
        assert_eq!(st.input, "x /root");
        assert_eq!(press(&mut st, KeyCode::Esc, none), KeyOutcome::None);
        assert!(!st.preview_focused);
        assert_eq!(press(&mut st, KeyCode::Esc, none), KeyOutcome::QuitCancel);
    }

    #[test]
    fn copy_and_update_keys_work_from_results_and_preview() {
        let mut st = TuiState::new(&TuiOptions {
            initial_input: "x".to_string(),
            initial_mode: MatchMode::Typo,
            initial_sort: SortOrder::Best,
            base_types: TypeFlags::NONE,
            base_excludes: vec![],
            base_dir: None,
            no_check: true,
            editor: EditorConfig::default(),
            initial_usage: None,
            update_cfg: None,
        });
        for focused in [false, true] {
            st.preview_focused = focused;
            let mut press = |c| handle_key(&mut st, KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
            assert_eq!(press('c'), KeyOutcome::CopyPath);
            assert_eq!(press('u'), KeyOutcome::UpdateIndex);
            assert_eq!(press('d'), KeyOutcome::ShowUsage);
        }
        assert_eq!(st.input, "x");
    }

    #[test]
    fn paths_with_control_characters_are_not_copied() {
        let mut tty = Vec::new();
        for path in [&b"/tmp/a\nrm -rf x"[..], b"/tmp/\x1b[31m", "/tmp/\u{9b}".as_bytes()] {
            assert!(copy_path(path, &mut tty).starts_with("Not copied"));
        }
        assert!(tty.is_empty());
    }

    #[test]
    fn jump_match_tier_moves_between_exact_substring_fuzzy_and_typo() {
        let opts = TuiOptions {
            initial_input: String::new(),
            initial_mode: MatchMode::Typo,
            initial_sort: SortOrder::Best,
            base_types: TypeFlags::NONE,
            base_excludes: vec![],
            base_dir: None,
            no_check: true,
            editor: EditorConfig::default(),
            initial_usage: None,
            update_cfg: None,
        };
        let mut st = TuiState::new(&opts);
        let mk = |entry_idx, score, kind| DisplayHit {
            hit: SearchHit {
                entry_idx,
                score,
                kind,
                source: 0,
                value: 0,
            },
            content: None,
        };
        st.hits = vec![
            mk(0, 10000, MatchKind::Exact),
            mk(1, 9200, MatchKind::ExactStem),
            mk(2, 8000, MatchKind::Prefix),
            mk(3, 6500, MatchKind::Substring),
            mk(4, 6400, MatchKind::Substring),
            mk(5, 4500, MatchKind::Subsequence),
            mk(6, 2300, MatchKind::Typo),
        ];
        st.list_state.select(Some(0));

        st.jump_match_tier(true);
        assert_eq!(st.list_state.selected(), Some(2));
        st.jump_match_tier(true);
        assert_eq!(st.list_state.selected(), Some(3));
        st.jump_match_tier(true);
        assert_eq!(st.list_state.selected(), Some(5));
        st.jump_match_tier(true);
        assert_eq!(st.list_state.selected(), Some(6));

        st.jump_match_tier(false);
        assert_eq!(st.list_state.selected(), Some(5));
        st.jump_match_tier(false);
        assert_eq!(st.list_state.selected(), Some(3));
        st.jump_match_tier(false);
        assert_eq!(st.list_state.selected(), Some(2));
        st.jump_match_tier(false);
        assert_eq!(st.list_state.selected(), Some(0));
    }

    #[test]
    fn long_directories_are_shortened_in_the_middle() {
        let dir = "/home/me/projects/flocate/src/";
        let short = |max| shorten_dir(dir.to_string(), max);
        assert_eq!(short(30), dir);
        assert_eq!(short(29), "/home/…/projects/flocate/src/");
        assert_eq!(short(28), "/home/…/flocate/src/");
        assert_eq!(short(13), "/home/…/src/");
        assert_eq!(short(11), "…/src/");
        assert_eq!(short(5), "…rc/");
        assert_eq!(short(3), "…c/");
        assert_eq!(short(0), "…/");
        assert_eq!(shorten_dir("/".into(), 0), "…/");
        assert_eq!(shorten_dir("/åäö/日本語/x/".into(), 9), "/åäö/…/x/");
        for max in 2..40 {
            for d in [dir, "/averylongsingledirectory/", "/a/日本語日本語/"] {
                assert!(text_width(&shorten_dir(d.into(), max)) <= max, "{d} {max}");
            }
        }
    }
}
