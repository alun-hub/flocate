# flocate

## TUI and Web UI must have the same features

Every feature in the TUI (`src/tui/`) must also exist in the Web UI (`src/web/`), and vice versa. This
covers search, filters, match modes, preview, navigation, keyboard shortcuts and the information shown.

- Build both in the same change. A feature is not done until both have it.
- Put shared logic in common code (`src/search/`, `src/tui/preview.rs`) instead of writing it twice.
- Use the same keys where the browser allows it, and always offer a clickable alternative in the Web UI.
- Test both: the TUI in a real terminal (e.g. `tmux`) and the Web UI in a real browser.
- Document both in the keybindings table in `README.md` and in `doc/flocate.1`.
- If something cannot or should not exist in one of them (such as printing the selected path to stdout,
  or reindexing from the browser), say so to the user and write the reason in the README table.
