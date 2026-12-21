//! The disk usage view of the TUI. What it shows comes from [`crate::usage`].

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph};

use super::{KeyOutcome, MUTED_UI_FG, ROW_MARKER, SELECTED_BG, text_width};
use crate::output::{format_bytes, sanitize_for_terminal};
use crate::search::set::IndexSet;
use crate::usage::{MAX_ROWS, Measure, Row, View, bar};

const BAR_WIDTH: usize = 20;

pub(super) struct UsagePane {
    view: View,
    list: ListState,
    /// Rows shown at the last draw.
    page: usize,
    /// When the index that `view` comes from was updated.
    updated: String,
}

impl UsagePane {
    /// `None` if the directory is not in the index.
    pub fn open(set: Arc<IndexSet>, path: Option<&[u8]>, measure: Measure) -> Option<Self> {
        let view = set.usage().view(&set, path, false, measure, MAX_ROWS)?;
        let mut pane = Self {
            view,
            list: ListState::default(),
            page: 1,
            updated: set.updated_label(),
        };
        pane.select(0);
        Some(pane)
    }

    pub fn selected(&self) -> Option<&Row> {
        self.view.rows.get(self.list.selected()?)
    }

    fn select(&mut self, idx: usize) {
        let last = self.view.rows.len().checked_sub(1);
        self.list.select(last.map(|last| idx.min(last)));
    }

    fn move_by(&mut self, delta: isize) {
        self.select(
            self.list
                .selected()
                .unwrap_or(0)
                .saturating_add_signed(delta),
        );
    }

    /// Show another view, with the row for `focus` selected. Returns false if it does not exist.
    fn show(
        &mut self,
        set: &IndexSet,
        path: Option<&[u8]>,
        largest_files: bool,
        measure: Measure,
        focus: Option<&[u8]>,
    ) -> bool {
        let Some(view) = set
            .usage()
            .view(set, path, largest_files, measure, MAX_ROWS)
        else {
            return false;
        };
        self.replace(set, view, focus);
        true
    }

    fn replace(&mut self, set: &IndexSet, view: View, focus: Option<&[u8]>) {
        let row = focus.and_then(|focus| view.rows.iter().position(|r| r.path == focus));
        self.view = view;
        self.updated = set.updated_label();
        self.list = ListState::default();
        self.select(row.unwrap_or(0));
    }

    /// Show the same directory, or what is left of it, from an updated index.
    pub fn use_index(&mut self, set: &IndexSet) {
        let (largest, measure) = (self.view.largest_files, self.view.measure);
        let focus = self.selected().map(|r| r.path.clone());
        if let Some(view) =
            set.usage()
                .nearest_view(set, self.view.path.as_deref(), largest, measure)
        {
            self.replace(set, view, focus.as_deref());
        }
    }

    fn go_up(&mut self, set: &IndexSet) {
        let measure = self.view.measure;
        let here = self.view.path.clone();
        if let Some(up) = self.view.up.clone() {
            if !self.show(set, up.as_deref(), false, measure, here.as_deref()) {
                self.use_index(set);
            }
        }
    }

    pub fn handle_key(&mut self, set: &IndexSet, key: KeyEvent) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.modifiers.contains(KeyModifiers::ALT) {
            return match key.code {
                KeyCode::Char('c' | 'C') => KeyOutcome::CopyPath,
                KeyCode::Char('l' | 'L') => KeyOutcome::OpenFolder,
                KeyCode::Char('u' | 'U') => KeyOutcome::UpdateIndex,
                KeyCode::Char('d' | 'D') => KeyOutcome::CloseUsage,
                _ => KeyOutcome::None,
            };
        }
        let (largest, measure) = (self.view.largest_files, self.view.measure);
        let path = self.view.path.clone();
        match key.code {
            KeyCode::Char('c') if ctrl => return KeyOutcome::QuitCancel,
            KeyCode::Char('e') if ctrl => return KeyOutcome::OpenEditor,
            KeyCode::Char('j' | 'n') if ctrl => self.move_by(1),
            KeyCode::Char('k' | 'p') if ctrl => self.move_by(-1),
            _ if ctrl => {}
            KeyCode::Esc | KeyCode::Char('q') => return KeyOutcome::CloseUsage,
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown => self.move_by(self.page as isize),
            KeyCode::PageUp => self.move_by(-(self.page as isize)),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(usize::MAX),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(row) = self.selected() else {
                    return KeyOutcome::None;
                };
                if row.can_enter {
                    let path = row.path.clone();
                    if !self.show(set, Some(&path), false, measure, None) {
                        self.use_index(set);
                    }
                } else if key.code == KeyCode::Enter && !row.is_dir() {
                    return KeyOutcome::Confirm;
                }
            }
            // From the largest files, back to the directory they are in.
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') if largest => {
                self.show(set, path.as_deref(), false, measure, None);
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => self.go_up(set),
            KeyCode::Char('f') => {
                self.show(set, path.as_deref(), !largest, measure, None);
            }
            KeyCode::Char('a') => {
                let focus = self.selected().map(|r| r.path.clone());
                self.show(
                    set,
                    path.as_deref(),
                    largest,
                    measure.other(),
                    focus.as_deref(),
                );
            }
            _ => {}
        }
        KeyOutcome::None
    }

    pub fn draw(&mut self, frame: &mut Frame, notice: Option<&str>) {
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(4),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let muted = Style::default().fg(MUTED_UI_FG);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan))
            .title(" flocate: disk usage ")
            .title_bottom(Line::from(format!(" index updated {} ", self.updated)).right_aligned());
        let title = Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD);
        let lines = vec![
            Line::styled(format!(" {}", self.view.title()), title),
            Line::raw(format!(" {}", self.view.total.describe())),
        ];
        frame.render_widget(Paragraph::new(lines).block(block), head);
        self.draw_rows(frame, body);

        let (text, style) = match notice {
            Some(notice) => (
                format!(" {notice}"),
                Style::default().fg(Color::LightYellow),
            ),
            None => (
                format!(
                    " →/Enter: open  ←/Backspace: up  f: {}  a: by {}  Esc: search  Alt+C: copy path  Alt+L: open folder  Ctrl+E: edit  Alt+U: update index",
                    if self.view.largest_files {
                        "directories"
                    } else {
                        "largest files"
                    },
                    self.view.measure.other().label()
                ),
                muted,
            ),
        };
        frame.render_widget(Paragraph::new(text).style(style), foot);
    }

    fn draw_rows(&mut self, frame: &mut Frame, area: Rect) {
        let view = &self.view;
        let width = (area.width as usize).saturating_sub(2 + text_width(ROW_MARKER));
        let bar_width = if width >= 70 { BAR_WIDTH } else { 0 };
        let items: Vec<ListItem> = view
            .rows
            .iter()
            .map(|row| {
                let share = row.share(view);
                let mut spans = vec![
                    Span::raw(format!(
                        "{:>11} ",
                        format_bytes(row.totals.get(view.measure))
                    )),
                    Span::styled(
                        format!("{:>4.0}% ", share * 100.0),
                        Style::default().fg(MUTED_UI_FG),
                    ),
                ];
                if bar_width > 0 {
                    let style = Style::default().fg(Color::Cyan).bg(Color::Indexed(236));
                    spans.extend([Span::styled(bar(share, bar_width), style), Span::raw("  ")]);
                }
                let used: usize = spans.iter().map(Span::width).sum();
                let name = sanitize_for_terminal(&row.name) + row.slash();
                let style = if row.is_dir() {
                    Style::default()
                        .fg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                spans.push(Span::styled(
                    shorten_start(name, width.saturating_sub(used)),
                    style,
                ));
                spans.push(Span::styled(
                    format!("  {}", row.note()),
                    Style::default().fg(MUTED_UI_FG),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect();

        let what = match (&view.path, view.largest_files) {
            (_, true) => "Largest files",
            (Some(_), false) => "Contents",
            (None, false) => "Indexed files and how full their file systems are",
        };
        let mut block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" {what}, by {} ", view.measure.label()));
        if let Some(rest) = view.rest.describe(view.measure) {
            block = block.title_bottom(format!(" {rest} "));
        }
        self.page = block.inner(area).height.max(1) as usize;
        if items.is_empty() {
            frame.render_widget(Paragraph::new("Nothing here.").block(block), area);
            return;
        }
        let list = List::new(items)
            .block(block)
            .highlight_style(Style::default().bg(SELECTED_BG))
            .highlight_symbol(ROW_MARKER);
        frame.render_stateful_widget(list, area, &mut self.list);
    }
}

/// Cut off the start of `name` to fit in `max` columns, since the end of a path says the most.
fn shorten_start(name: String, max: usize) -> String {
    if text_width(&name) <= max {
        return name;
    }
    name.char_indices()
        .skip(1)
        .map(|(i, _)| format!("…{}", &name[i..]))
        .find(|shorter| text_width(shorter) <= max)
        .unwrap_or_else(|| "…".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::TypeFlags;
    use crate::index::format::{IndexBuilder, IndexFile, NO_CHILD_DIR, NO_PARENT};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn index(names: &[(&[u8], u64)], with_sub: bool) -> Arc<IndexSet> {
        let mut b = IndexBuilder::new(vec![b"/r".to_vec()], 0, 0);
        let top = b.add_dir(b"/r", NO_PARENT, 1, 1, 0, 0, 0, 0).unwrap();
        if with_sub {
            let sub = b.add_dir(b"/r/sub", top, 1, 2, 0, 0, 0, 0).unwrap();
            b.add_entry(top, sub, b"sub", TypeFlags::DIR.bits(), 0, 0)
                .unwrap();
            for (name, size) in names {
                b.add_entry(sub, NO_CHILD_DIR, name, 0, 0, *size).unwrap();
            }
        }
        Arc::new(IndexSet::own(Arc::new(
            IndexFile::from_bytes(b.serialize().unwrap()).unwrap(),
        )))
    }

    #[test]
    fn keys_move_between_directories_and_files() {
        let set = index(&[(b"big", 3 << 20), (b"small", 1 << 20)], true);
        let mut pane = UsagePane::open(Arc::clone(&set), Some(b"/r"), Measure::Disk).unwrap();
        let press = |pane: &mut UsagePane, code| {
            pane.handle_key(&set, KeyEvent::new(code, KeyModifiers::NONE))
        };
        let mut term = Terminal::new(TestBackend::new(110, 12)).unwrap();
        let mut draw = |pane: &mut UsagePane| -> String {
            term.draw(|f| pane.draw(f, None)).unwrap();
            let cells = term.backend().buffer().content();
            cells
                .chunks(110)
                .map(|r| r.iter().map(|c| c.symbol()).collect::<String>() + "\n")
                .collect()
        };

        assert!(draw(&mut pane).contains("sub/  2 files"));
        press(&mut pane, KeyCode::Right);
        let screen = draw(&mut pane);
        assert!(
            screen.contains("/r/sub") && screen.contains("3.00 MiB   75% ███████████████ "),
            "{screen}"
        );
        press(&mut pane, KeyCode::Down);
        assert_eq!(pane.selected().unwrap().name, b"small");
        assert_eq!(press(&mut pane, KeyCode::Right), KeyOutcome::None);
        assert_eq!(press(&mut pane, KeyCode::Enter), KeyOutcome::Confirm);
        press(&mut pane, KeyCode::Char('a'));
        assert_eq!(
            (pane.view.measure, pane.selected().unwrap().name.as_slice()),
            (Measure::Size, &b"small"[..])
        );

        press(&mut pane, KeyCode::Backspace);
        assert_eq!(pane.selected().unwrap().name, b"sub");
        press(&mut pane, KeyCode::Char('f'));
        assert!(draw(&mut pane).contains(" sub/big"));
        press(&mut pane, KeyCode::Left);
        assert!(!pane.view.largest_files && pane.view.path.is_some());
        press(&mut pane, KeyCode::Left);
        assert!(pane.view.path.is_none());
        press(&mut pane, KeyCode::Left); // there is nothing above
        assert!(pane.view.path.is_none());
        assert_eq!(press(&mut pane, KeyCode::Esc), KeyOutcome::CloseUsage);
    }

    #[test]
    fn a_directory_removed_by_an_update_gives_way_to_the_one_above() {
        let set = index(&[(b"x", 1)], true);
        let mut pane = UsagePane::open(set, Some(b"/r/sub"), Measure::Disk).unwrap();
        pane.use_index(&index(&[], false));
        assert_eq!(pane.view.path.as_deref(), Some(&b"/r"[..]));
        assert!(pane.selected().is_none());
    }

    #[test]
    fn long_names_lose_their_start() {
        assert_eq!(shorten_start("abc".into(), 3), "abc");
        assert_eq!(shorten_start("/home/me/file".into(), 6), "…/file");
        assert_eq!(shorten_start("日本語".into(), 4), "…語");
        assert_eq!(shorten_start("abc".into(), 0), "…");
    }
}
