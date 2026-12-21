use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::render::{draw_preview, shorten_dir, text_width};
use super::state::{KeyOutcome, handle_key};
use super::*;
use crate::config::EditorConfig;
use crate::search::filter::SortOrder;
use crate::search::matcher::{MatchKind, MatchMode};
use crate::search::ranker::SearchHit;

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
    st.show_text(
        TextView::load(path.as_os_str().as_bytes(), Some("root")),
        Some(2),
    );
    std::fs::remove_file(&path).unwrap();
    st.hits = vec![DisplayHit {
        hit: SearchHit {
            source: 0,
            entry_idx: 0,
            score: 0,
            kind: MatchKind::Exact,
            value: 0,
        },
        content: None,
    }];

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    let mut draw = |st: &mut TuiState| -> String {
        term.draw(|f| draw_preview(f, f.area(), st)).unwrap();
        let buf = term.backend().buffer();
        buf.content()
            .chunks(60)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect()
    };
    let press = |st: &mut TuiState, code, mods| handle_key(st, KeyEvent::new(code, mods));
    let none = KeyModifiers::NONE;

    let screen = draw(&mut st);
    assert!(
        screen.contains("Match 1 of 3 (line 2)") && screen.contains("    1 │ line 1"),
        "{screen}"
    );

    // Works without entering the preview; the query is not changed.
    press(&mut st, KeyCode::Char('n'), KeyModifiers::ALT);
    let screen = draw(&mut st);
    assert!(
        screen.contains("Match 2 of 3 (line 60)") && screen.contains("   60 │ root 60"),
        "{screen}"
    );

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
    for path in [
        &b"/tmp/a\nrm -rf x"[..],
        b"/tmp/\x1b[31m",
        "/tmp/\u{9b}".as_bytes(),
    ] {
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
