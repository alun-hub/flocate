# flocate

Fast, standalone fuzzy filesystem locator for Linux written in Rust — combining the instant speed of `locate` with typo tolerance, file type classification, index-guided parallel content grep, and an interactive TUI.

## Features

- **Standalone binary & zero-copy index (`index.floc`)**: Compact `mmap`-backed binary format storing raw Linux path bytes, file type bitmasks, directory noise levels, and metadata for incremental updates.
- **Forgiving search & smart ranking**:
  - Subword Damerau-Levenshtein typo tolerance (`ngnix` → `nginx.conf`, `documnt` → `Document 2026.pdf`).
  - Case-insensitive with CamelCase word boundaries (`mcf` → `MyConfigFile.rs`).
  - Seamless spaces handling (`minfil` → `Min Fil.pdf`, `"min fil"` for phrase matching).
  - Multi-term matching across directories + filenames (`etc ngnix conf`).
  - Noisy directories (`.git`, `node_modules`, `target`, `.cache`) stay searchable but are ranked down.
- **File type classification**: Filter via `-t` or inline `@type` (`dir`, `link`, `bin`, `conf`, `lib`, `script`, `log`, `code`, `doc`, `archive`, `media`).
- **Fast index-guided content grep**: Search inside matching text files via `-g/--grep` or inline `/text` in TUI using SIMD `memchr` + `rayon`, automatically skipping binaries, libraries, archives, media, and >2 MiB files.
- **Interactive TUI & Local Web UI**: Launch a Google-style centered search experience either in the terminal (`flocate`) or in your browser on `http://127.0.0.1:7878` (`flocate --web`), both with live results, preview with line-highlighted grep matches, match-level switching (`Exact` / `Substring` / `Fuzzy` / `Broad`), tier jumping (`Alt+↓`/`Alt+↑`), and opening files directly in your configured CLI (`[editor] cli`) or graphical (`[editor] gui`) editor (`Ctrl+E`).
- **Incremental updates & automation**: Reuses unchanged directories via `(dev_id, inode, mtime, ctime)` with `UNCERTAIN` race protection, `rules_hash` auto-rebuild, `flock`, atomic `fsync` + `rename`, and `systemd` user/system timers.

## Quickstart

```bash
# Build release binary
cargo build --release

# Build your personal index ($HOME by default, or / when run as root)
./target/release/flocate --update

# Launch interactive TUI
./target/release/flocate

# Launch local Web UI on http://127.0.0.1:7878 (and open browser)
./target/release/flocate --web --open

# CLI search examples
./target/release/flocate ngnix @conf
./target/release/flocate etc ngnix conf
./target/release/flocate -m exact ptop
./target/release/flocate @conf -g listen
./target/release/flocate --stats
```

## TUI Keybindings

| Key | Action |
|---|---|
| `Enter` | Restore terminal and print selected path to `stdout` (exit `0`) |
| `Esc` / `Ctrl+C` | Cancel and exit (exit `1`) |
| `↑` / `↓` / `Ctrl+K` / `Ctrl+J` | Move selection |
| `Tab` / `Shift+Tab` / `Alt+1..8` | Switch file type filter pill |
| `F3` / `Ctrl+F` / `Alt+E,S,F,B` | Switch fuzziness mode (`Exact`, `Substring`, `Fuzzy`, `Broad`) |
| `Alt+↓` / `Alt+↑` / `F4` | Jump directly between match tiers (`Exact` → `Prefix` → `Substring` → `Fuzzy` → `Typo`) |
| `Ctrl+G` (or type `/text`) | Toggle inline content grep inside matching files |
| `Ctrl+E` | Open selected file in configured CLI editor (`[editor] cli` → `$EDITOR` → `$VISUAL` → `vi`; jumps to grepped line) |
| `F2` / `Ctrl+O` | Toggle preview panel |
| `Ctrl+U` / `Ctrl+W` | Clear query / delete previous word |

## Configuration & Automation

- Example config: [contrib/flocate.example.toml](contrib/flocate.example.toml) → copy to `~/.config/flocate/config.toml` (user) or `/etc/flocate/config.toml` (root).
- Systemd timers & Web UI service: [contrib/systemd/](contrib/systemd/) (enable `flocate-web.service` + set `[web] enabled = true` in `config.toml` to keep the Web UI running in the background).
- Shell integration (`fcd`, `fe`, `fo`, path-insert binding): [contrib/shell/](contrib/shell/) for `bash`, `zsh`, and `fish`.
- Shell completions: run `flocate --completions bash|zsh|fish` or install from [contrib/completions/](contrib/completions/).
- Shared root system index security & setup: see [doc/SHARED_INDEX.md](doc/SHARED_INDEX.md).
- Manual page: [doc/flocate.1](doc/flocate.1).

## RPM Packaging

An RPM spec file is provided at [packaging/flocate.spec](packaging/flocate.spec).
