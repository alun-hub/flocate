use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Paragraph};

use crate::classify::TypeFlags;
use crate::output::{format_with_commas, sanitize_for_terminal};
use crate::search::content::content_marks;
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchMode, highlight_positions};
use crate::search::set::IndexSet;

use super::state::{TuiState, find_content_slash};
use super::{
    MUTED_UI_FG, NOISE_DIR_FG, NOISE_NAME_FG, SELECTED_BG, SELECTED_DIR_FG, TUI_MAX_VERIFIED,
    TYPE_PILLS, UPDATING_INDEX,
};

pub(super) fn draw_ui(frame: &mut Frame, state: &mut TuiState, set: &IndexSet) {
    if let Some(pane) = &mut state.usage {
        let notice = state
            .status_notice
            .as_deref()
            .or(state.updating_index.then_some(UPDATING_INDEX));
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
        Span::styled(
            " Tab ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" Type: {}   ", TYPE_PILLS[state.active_pill].0),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(
            " F3 ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" Mode: {}   ", state.match_mode.label()),
            Style::default().fg(Color::Gray),
        ),
        Span::styled(
            " Ctrl+G ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ),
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
        indexed_str =
            format!("Enter to search  •  {scope}  •  Alt+D for disk usage  •  Esc to quit");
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
        (&[" ▄▀▀ ", " █▄  ", " █   ", " █   ", " ▀   "], colors[0]),
        (&[" █  ", " █  ", " █  ", " █  ", " ▀▄ "], colors[1]),
        (
            &["      ", " ▄▀▀▄ ", " █  █ ", " █  █ ", "  ▀▀  "],
            colors[2],
        ),
        (
            &["      ", " ▄▀▀▀ ", " █    ", " █    ", "  ▀▀▀ "],
            colors[3],
        ),
        (
            &["      ", " ▄▀▀▄ ", "  ▄▄█ ", " █  █ ", "  ▀▀▀ "],
            colors[4],
        ),
        (&["  █  ", " ▀█▀ ", "  █  ", "  █  ", "  ▀▄ "], colors[5]),
        (
            &["      ", " ▄▀▀▄ ", " █▀▀▀ ", " █    ", "  ▀▀▀ "],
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
    let chars = ["f", "l", "o", "c", "a", "t", "e"]
        .into_iter()
        .zip(logo_colors());
    Line::from(
        chars
            .map(|(ch, c)| Span::styled(ch, Style::default().fg(c).add_modifier(Modifier::BOLD)))
            .collect::<Vec<_>>(),
    )
}

fn draw_search_bar(frame: &mut Frame, area: Rect, state: &TuiState, total_indexed: u64) {
    let is_grep =
        state.active_query.content_query.is_some() || find_content_slash(&state.input).is_some();

    let status = if state.searching {
        if is_grep {
            format!(
                " grepping files… ({} indexed) ",
                format_with_commas(total_indexed)
            )
        } else {
            format!(
                " searching… ({} indexed) ",
                format_with_commas(total_indexed)
            )
        }
    } else if let Some(scanned) = state.files_scanned {
        // Reading stops at the limit, so then there can be more matches.
        let first = if state.total_matches >= TUI_MAX_VERIFIED {
            "first "
        } else {
            ""
        };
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
        _ => Style::default()
            .fg(Color::Black)
            .bg(Color::LightCyan)
            .add_modifier(Modifier::BOLD),
    };
    spans.push(Span::styled(
        format!(" {} ", state.sort.label()),
        sort_style,
    ));
    spans.push(Span::styled(
        " (Alt+O: sort  F3: mode  Ctrl+G: grep)",
        Style::default().fg(MUTED_UI_FG),
    ));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// In front of the selected result.
pub(super) const ROW_MARKER: &str = "▸ ";

pub(super) fn text_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Shorten `dir`, which ends with `/`, to at most `max` columns by leaving out directories in the middle:
/// `/home/…/project/src/`. The last ones say the most, so as many of them as possible are kept.
pub(super) fn shorten_dir(dir: String, max: usize) -> String {
    if text_width(&dir) <= max {
        return dir;
    }
    // Where each directory name starts, except the first one.
    let starts: Vec<usize> = dir
        .match_indices('/')
        .map(|(i, _)| i + 1)
        .filter(|&i| i > 1 && i < dir.len())
        .collect();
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

            let row_bg = if is_selected { Some(SELECTED_BG) } else { None };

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
                let text = format!(
                    "{:>w$}  ",
                    detail.format(disp.hit.value),
                    w = detail.width()
                );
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
                build_highlighted_spans(
                    cm.line_text.as_bytes(),
                    &marks,
                    snip_style,
                    found_style,
                    &mut spans,
                );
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

pub(super) fn draw_preview(frame: &mut Frame, area: Rect, state: &mut TuiState) {
    let mut block = Block::default()
        .borders(Borders::ALL)
        .title(preview_title(state));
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
    rows.push(Line::styled(
        "─".repeat(width),
        Style::default().fg(MUTED_UI_FG),
    ));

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
        } else if state
            .text
            .as_ref()
            .is_some_and(|t| t.matches.binary_search(&idx).is_ok())
        {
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
pub(super) fn place_preview(state: &mut TuiState, width: usize, height: usize) {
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
pub(super) fn preview_rows(state: &TuiState, idx: usize, width: usize) -> Vec<String> {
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
pub(super) fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut parts = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = if c.is_ascii() {
            1
        } else {
            Span::raw(c.to_string()).width()
        };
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
        let p =
            Paragraph::new(format!(" {problem}")).style(Style::default().fg(Color::LightYellow));
        frame.render_widget(p, area);
        return;
    }
    if state.updating_index {
        let p = Paragraph::new(format!(" {UPDATING_INDEX}"))
            .style(Style::default().fg(Color::LightYellow));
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
