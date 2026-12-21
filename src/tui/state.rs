use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

use crate::classify::TypeFlags;
use crate::config::{EditorConfig, RuntimeConfig};
use crate::search::content::ContentMatch;
use crate::search::filter::SortOrder;
use crate::search::matcher::MatchMode;
use crate::search::query::Query;
use crate::search::ranker::SearchHit;
use crate::search::set::IndexSet;
use crate::tui::preview::{PreviewData, TextView, build_preview};
use crate::tui::usage::UsagePane;
use crate::usage::Measure;

use super::TYPE_PILLS;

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

pub(super) struct SearchJob {
    pub(super) gen_id: u64,
    pub(super) set: Arc<IndexSet>,
    pub(super) query: Query,
    pub(super) cancel: Arc<AtomicBool>,
}

pub(super) struct SearchReply {
    pub(super) gen_id: u64,
    /// The indexes that `hits` refer to.
    pub(super) set: Arc<IndexSet>,
    pub(super) hits: Vec<DisplayHit>,
    pub(super) total_matches: usize,
    pub(super) files_scanned: Option<usize>,
    pub(super) elapsed_ms: f64,
    pub(super) query: Query,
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
    pub(super) preview_top: usize,
    /// Number of whole lines shown at the last draw.
    pub(super) preview_visible: usize,
    /// Line to scroll into view at the next draw, when the size of the pane is known.
    pub(super) preview_reveal: Option<usize>,
    /// Index into `text.matches`.
    pub(super) current_match: usize,
    pub status_notice: Option<String>,
    /// The index is being updated in the background.
    pub updating_index: bool,
    /// The disk usage view, shown instead of the search.
    pub(super) usage: Option<UsagePane>,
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
    pub(super) fn apply_reply(&mut self, reply: SearchReply) -> bool {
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
        let new_key = self.selected_hit().map(|h| {
            (
                h.hit.source,
                h.hit.entry_idx,
                h.content.as_ref().map(|c| c.line_no),
            )
        });
        if new_key != self.preview_key {
            self.preview_key = None;
        }
        true
    }

    pub(super) fn refresh_preview_if_needed(&mut self, set: &IndexSet) {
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
    pub(super) fn show_text(&mut self, text: Option<TextView>, focus_line: Option<usize>) {
        let matches = text.as_ref().map_or(&[][..], |t| &t.matches);
        self.current_match = focus_line
            .and_then(|line| matches.iter().position(|&m| m + 1 == line))
            .unwrap_or(0);
        self.preview_reveal = matches.get(self.current_match).copied();
        self.preview_top = 0;
        self.text = text;
    }

    pub(super) fn preview_line_count(&self) -> usize {
        match &self.text {
            Some(text) => text.line_count(),
            None => self.preview.body_lines.len(),
        }
    }

    /// 0-based line of the current match in the preview.
    pub(super) fn current_match_line(&self) -> Option<usize> {
        self.text.as_ref()?.matches.get(self.current_match).copied()
    }

    /// Scroll the preview; the upper limit depends on line wrapping and is applied when drawing.
    pub(super) fn scroll_preview(&mut self, delta: isize) {
        self.preview_reveal = None;
        self.preview_top = self
            .preview_top
            .saturating_add_signed(delta)
            .min(self.preview_line_count().saturating_sub(1));
    }

    pub(super) fn scroll_preview_page(&mut self, down: bool) {
        let page = self.preview_visible.saturating_sub(1).max(1) as isize;
        self.scroll_preview(if down { page } else { -page });
    }

    /// Go to the next or previous matching line in the previewed file, wrapping around at the ends.
    pub(super) fn step_match(&mut self, forward: bool) {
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

    pub(super) fn focus_preview(&mut self) {
        if !self.is_landing_mode() && !self.hits.is_empty() {
            self.show_preview = true;
            self.preview_focused = true;
        }
    }

    pub(super) fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
        self.preview_focused = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyOutcome {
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

pub(super) fn handle_key(state: &mut TuiState, key: KeyEvent) -> KeyOutcome {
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

pub(super) fn find_content_slash(input: &str) -> Option<usize> {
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

pub(super) fn prev_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.saturating_sub(1);
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(super) fn next_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    idx += 1;
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}
