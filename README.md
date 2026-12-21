<p align="center">
  <img src="src/web/logo-full.svg" alt="flocate — fuzzy locate" height="72">
</p>

<p align="center">
  <strong>Fast, standalone fuzzy filesystem locator for Linux written in Rust</strong><br>
  Combining the instant speed of <code>locate</code> with typo tolerance, file type classification, index-guided parallel content grep, an interactive terminal UI, and a local Web UI.
</p>

<p align="center">
  <a href="https://github.com/alun-hub/flocate/actions/workflows/ci.yml"><img src="https://github.com/alun-hub/flocate/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/alun-hub/flocate/releases"><img src="https://img.shields.io/github/v/release/alun-hub/flocate" alt="GitHub Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License"></a>
</p>

---

## Screenshots

### Interactive TUI (`flocate`)

| Landing view | Fuzzy typo search & live preview (`ngnix`) |
|---|---|
| ![flocate TUI landing view](doc/screenshots/tui-landing.png) | ![flocate TUI results and preview](doc/screenshots/tui-results.png) |

### Local Web UI (`flocate --web`)

| Landing view | Content grep & line-highlighted preview (`@conf ssh /host`) |
|---|---|
| ![flocate Web UI landing view](doc/screenshots/web-landing.png) | ![flocate Web UI content grep and preview](doc/screenshots/web-results.png) |

---

## Features

- **Standalone binary & zero-copy index (`index.floc`)**: Compact `mmap`-backed binary format storing raw Linux path bytes, file type bitmasks, directory noise levels, and metadata for incremental updates.
- **Forgiving search & smart ranking**:
  - Subword Damerau-Levenshtein typo tolerance (`ngnix` → `nginx.conf`, `dokument` → `Document 2026.pdf`).
  - Case-insensitive with CamelCase word boundaries (`mcf` → `MyConfigFile.rs`).
  - Seamless spaces handling (`minfil` → `Min Fil.pdf`, `"min fil"` for phrase matching).
  - Multi-term matching across directories + filenames (`etc ngnix conf`).
  - Noisy directories (`.git`, `node_modules`, `target`, `.cache`) remain searchable but are ranked down.
- **File type classification**: Filter via `-t` or inline `@type` (`dir`, `link`, `bin`, `conf`, `lib`, `script`, `log`, `code`, `doc`, `archive`, `media`).
- **Fast index-guided content grep**: Search inside matching text files via `-g`/`--grep` or inline `/text` in TUI and Web UI using SIMD `memchr` + `rayon`, automatically skipping binaries, libraries, archives, media, special files/FIFOs, and >2 MiB files.
- **Interactive TUI & Local Web UI**:
  - Google-style centered landing view in both terminal (`flocate`) and browser (`flocate --web` on `127.0.0.1:7878`).
  - Switch fuzziness levels (`Exact` / `Substring` / `Fuzzy` / `Broad`) and jump directly between match tiers (`Alt+↓` / `Alt+↑`).
  - Live metadata, directory, and text preview centered on the matched grep line.
  - Open selected files directly in your configured CLI editor (`[editor] cli` via `Ctrl+E` in TUI) or graphical editor (`[editor] gui` via **Open** / `Ctrl+E` in Web UI), jumping straight to the matched line for `/grep` hits.
- **Disk usage**: See which file systems, folders and files take up the most space, at once and without reading the disk (`flocate --du`, or `Alt+D` in the TUI and Web UI).
- **Security-first design**:
  - Local Web UI binds strictly to loopback (`127.0.0.1` / `::1`), refuses running as `root`, enforces fail-closed `Host` validation, CSRF header checks, and 256-bit per-session token authentication (`HttpOnly; SameSite=Strict` cookie + `0600` token file).
  - Shared root system index opens `/var/cache/flocate/index.floc` with `O_NOFOLLOW`, permanently drops elevated privileges immediately (in the Web UI and TUI, a minimal helper process that can only open this file keeps them, see [doc/SHARED_INDEX.md](doc/SHARED_INDEX.md)), and verifies `R_OK | X_OK` across every ancestor directory before displaying any result.
- **Incremental updates & automation**: Reuses unchanged directories via `(dev_id, inode, mtime, ctime)` with `UNCERTAIN` race protection, `rules_hash` auto-rebuild, `flock`, atomic `fsync` + `rename`, and `systemd` user/system timers.

---

## Installation

### Fedora (COPR)

For Fedora 44 and 45 on x86_64, from the [COPR repository](https://copr.fedorainfracloud.org/coprs/alun-hub/flocate/). New versions arrive with `dnf upgrade`:

```bash
sudo dnf copr enable alun-hub/flocate
sudo dnf install flocate
```

Alternatively, download the `.rpm` from [GitHub Releases](https://github.com/alun-hub/flocate/releases) and install it with `sudo dnf install ./flocate-*.x86_64.rpm`.

Nothing is indexed or started on installation. Enable the timer for the index you want:

```bash
# Your home directory, updated about every 30 minutes
systemctl --user enable --now flocate-update.timer

# The whole system, updated daily and included when any user runs `flocate`
sudo flocate --update
sudo systemctl enable --now flocate-update.timer
```

On KDE Plasma, also install `flocate-kde` to search from [KRunner](#kde-plasma-krunner).

### Static Linux Binary (Any Distro)

Download the `x86_64-unknown-linux-musl` tarball from [GitHub Releases](https://github.com/alun-hub/flocate/releases) (zero runtime library dependencies):

```bash
tar -xzf flocate-*-x86_64-unknown-linux-musl.tar.gz
install -Dm755 flocate-*/flocate ~/.local/bin/flocate
```

### Build from Source

```bash
cargo build --release
install -Dm755 target/release/flocate ~/.local/bin/flocate
```

---

## Quickstart

```bash
# 1. Build your personal index ($HOME by default, or / when run as root)
flocate --update

#    (optional if root has built the system index)

# 2. Launch the interactive TUI (draws on /dev/tty, prints chosen path to stdout)
flocate

# 3. Launch the local Web UI on http://127.0.0.1:7878 and open your browser
flocate --web --open

# 4. CLI search examples
flocate ngnix @conf              # Typo-tolerant search restricted to config files
flocate etc ngnix conf           # Multi-term directory + filename search
flocate -m exact ptop            # Exact filename or stem match only
flocate @conf -g "listen 8080"   # Index-guided content grep inside config files
flocate @conf -g listen --all-matches  # Every matching line, not only the first one in each file
flocate "my file" !bak           # Quoted phrase with inline exclusion
flocate '*.conf' '!*.bak'         # Wildcards match the whole name (quote them in a shell)
flocate -c @conf changed:1d      # Only print how many files were found
flocate @conf changed:1d         # Config files changed in the last 24 hours
flocate @log size:100M --sort size  # Large log files, the largest first
flocate --du ~/Downloads         # What takes up the most space there
flocate --stats                  # Show statistics of your own index and the system index
```

A search covers everything you may see: your own index (by default `$HOME`) and, if root has built one, the shared system index, without duplicates. Entries in directories you cannot list are never shown. Use `--user` or `--system` to search only one of them. A TUI or Web UI that is left open notices when either index is updated, and uses the new one from the next search.

---

## Match Modes

The match mode decides how much a file name may differ from what you type. Each mode also finds everything that the modes above it find. Upper and lower case are treated alike.

| Mode | Finds | Example |
|---|---|---|
| **Exact** | the whole name, with or without its extension | `nginx` → `nginx`, `nginx.conf` |
| **Substring** | the query anywhere in the name, without gaps | `nginx` → `my_nginx.txt` |
| **Fuzzy** | all letters in the same order, with other characters between them | `minfil` → `Min Fil.pdf`, `mcf` → `MyConfigFile.rs` |
| **Broad** (default) | also misspelled words: wrong, extra or swapped letters | `ngnix` → `nginx.conf`, `dokument` → `Document 2026.pdf` |

**Fuzzy or Broad?** Fuzzy lets you *leave out* characters of the name. Broad also accepts *wrong* ones: one error in words of 4–6 letters, two in longer words, and none in shorter words.

Better matches are always shown first, so a stricter mode mainly shortens the list. Choose the mode with `-m`, or with `F3` and `Alt+E`/`S`/`F`/`B` in the TUI and Web UI.

## Filters and Order

| Filter | Finds |
|---|---|
| `changed:7d` | changed in the last 7 days. Units: `m` (minutes), `h`, `d`, `w`, `y` |
| `changed:today`, `changed:yesterday`, `changed:2026-12-01` | changed on that day |
| `changed:2026-12-01..2026-12-24`, `changed:2026-12-01..` | changed in a period, or since a day |
| `changed:..1y` | not changed for a year |
| `size:100M` | at least 100 MiB. Units: `K`, `M`, `G`, `T` |
| `size:..10K`, `size:1M..1G` | at most 10 KiB, or between two sizes |
| `*.conf`, `conf*`, `img_??.png` | the whole name, where `*` is any characters and `?` is one. In quotation marks they are ordinary characters |
| `!old`, `!*.bak` | leave out names and folders that contain this, or that match the pattern |

Wildcards mean the same in all match modes. Write `changed:` and `size:` among the search words, or use `--changed` and `--size`. `<` and `>` also work (`size:>100M`), but must be quoted in a shell. To search for a name that looks like a filter, put it in quotes: `"size:big"` (in a shell: `'"size:big"'`).

Order the results with `--sort changed` (last changed first) or `--sort size` (largest first), with `Alt+O` in the TUI, or with the menu above the results in the Web UI. The time or size is then shown next to each result.

Times and sizes are read from the disk, so recent changes count. Only when more than 100,000 files match the rest of the query are the values from the last index update used. New files are always found after the next update.

### Other terms

| Term | Meaning |
|---|---|
| Content search, grep | Searches for text inside files (`/text` or `-g`). The other words decide which files are read. |
| Index | The file with names and metadata that searches use. New files are found after the next update. |
| Personal / system index | The index of your own files, and the one root builds of the whole computer for all users. |
| Match tier | Results that match equally well: Exact, Prefix (the name starts with the query), Substring, Fuzzy, Typo, and last Scattered (the letters are spread out in the middle of words, often a coincidence). `Alt+↓`/`Alt+↑` jump between them. |
| Noise | Directories with copies or generated files, such as `node_modules` and container storage. They are ranked lower. |
| Phrase | Words in quotation marks, which must stand together: `"min fil"`. |
| Type | Kind of file, e.g. `@conf` for configuration. `man flocate` explains all types. |

## Disk Usage

`flocate --du [DIR]` lists what is in a folder, the largest first. `DIR` must come directly after `--du`. Without it, the list starts where indexing started, or with the overview of the file systems if that is several places. In the TUI and the Web UI, press `Alt+D`, or start the TUI there with `flocate -i --du [DIR]`. You can then go in and out of folders, list the largest files in a folder and everything below it, and go up to an overview of the file systems and how full they are.

- **On disk** is the space that files really take, as `du` counts it: a sparse file such as a disk image can take much less than its size, and a file with several hard links is counted once, at the first of its names that you may see. The other names are marked `hard link, counted elsewhere`. Only a file with names in both your own and the system index is counted in both. `--apparent-size`, or `a`, goes by the sizes of the files instead, and directories themselves then take no space.
- Everything comes from the index, so the numbers are from its last update (`Alt+U` updates your own index). Only how full the file systems are is read when you look. What is below the roots of your own index comes from there, unless it is more than 24 hours older than a system index that also has those folders.
- The percentage and the bar show the share of the folder. In the overview they show how full the file system is, and the sizes leave out other file systems mounted below.
- What is not indexed is not counted: excluded folders, snapshots, and folders you may not read. `df` can therefore show more. On Btrfs, files that share data (reflinks) are counted in full, and compression does not show.
- The command shows the 25 largest in a terminal and everything when piped; `-n` changes this. The TUI and the Web UI show at most 1,000 rows, and the sum of the rest.
- Piped, or with `--plain`, each line is the number of bytes, a tab and the path.
- `--du` can be combined with `--user`, `--system` and `--db`, but not with search words or filters.

The index has stored the space on disk since format 2. After upgrading from 0.67 or earlier, run `flocate --update` once, and `sudo flocate --update` for the system index. This is done automatically if the timers are enabled.

## KDE Plasma (KRunner)

Search from KRunner (`Alt+Space`) and the search field of the application launcher. Install `flocate-kde`, or
copy the two files in [contrib/kde/](contrib/kde/) and correct the path in the `.service` file:

```bash
install -Dm644 contrib/kde/io.github.alun_hub.flocate.desktop -t ~/.local/share/krunner/dbusplugins/
install -Dm644 contrib/kde/io.github.alun_hub.flocate.service -t ~/.local/share/dbus-1/services/
```

Then log out and in. The search can be turned off among the other plugins of Plasma Search in System Settings.

- `f ngnix @conf` searches only for files, with misspellings and all filters: `f @doc changed:7d`, `f @conf /listen`.
  A search for text inside files also needs a name, a type or a filter.
- Without `f `, at most three files whose name starts with what you typed are shown, below programs and settings.
- `Enter` opens the file in its default application. Programs, scripts and launchers are never started, only shown
  in their folder. The buttons show the file in its folder or copy its path.
- **Show all in flocate** opens the TUI in Konsole with the same search. `Enter` there shows the file in Dolphin.

D-Bus starts `flocate --krunner` when it is needed, and it ends after 10 minutes without a search. KRunner only shows
a list, so it has no preview, match modes, sorting or disk usage: use **Show all in flocate** for those.

---

## Keybindings (TUI & Web UI)

| Key | TUI Action | Web UI Action |
|---|---|---|
| `Enter` | Submit from landing, or restore terminal and print selected path to `stdout` (exit `0`) | Submit from landing, or copy selected path |
| `Ctrl+E` | Open selected file in CLI editor (`[editor] cli` → `$EDITOR` → `$VISUAL` → `vi`; jumps to grepped line) | Open selected file in GUI editor (`[editor] gui` → `xdg-open`; jumps to grepped line) |
| `Esc` / `Ctrl+C` | Cancel and exit (exit `1`) | Reset back to landing view (`Esc`) |
| `↑` / `↓` / `Ctrl+K` / `Ctrl+J` | Move selection | Move selection (`↑` / `↓`) |
| `Tab` / `Shift+Tab` / `Alt+1..8` | Switch file type filter pill | Toggle `@type` filter inline (`Alt+1..8` or click a name) |
| `F3` / `Ctrl+F` / `Alt+E,S,F,B` | Switch match mode (`Exact`, `Substring`, `Fuzzy`, `Broad`) | Switch match mode (`F3`, `Alt+E,S,F,B`, or click the scale) |
| `Alt+↓` / `Alt+↑` / `F4` | Jump between match tiers (`Exact` → `Prefix` → `Substring` → `Fuzzy` → `Typo` → `Scattered`) | Same, or click a kind of match above the results |
| `Ctrl+G` (or type `/text`) | Toggle inline content grep inside matching files | Toggle inline content grep |
| `Alt+N` / `Alt+P` | Next / previous match inside the selected file | Same, or click `Previous` / `Next` above the preview |
| – | The preview shows all matches in a file, so `--all-matches` is only for the command line, where there is no preview | Same |
| `F5` / `Alt+→` | Go to the preview: arrows and `PgUp`/`PgDn` scroll, `n` / `N` step through matches, `Esc` returns | Click in the preview (or `Tab` to it) for the same keys |
| `F2` / `Ctrl+O` | Toggle preview pane | Same (`F2`), or click `Hide` / `Show preview` |
| `Alt+C` | Copy the selected path to the clipboard (through the terminal with OSC 52, and with `wl-copy`, `xclip` or `xsel` if installed) | Same, or `Enter`, or click `Copy` |
| `Alt+L` | Open the folder of the selected file in the file manager of the desktop. Over SSH, use `cd "$(dirname "$(flocate -i)")"` or the shell helper `fcd` instead | Same, or click `Folder` |
| `Alt+O` | Change the order: best match, last changed, largest | Same, or use the menu above the results |
| – | Start with a search from the command line, e.g. `flocate -i sudo @conf` | The search is in the address after `#`, so Back, reloading and bookmarks work. It is never sent to the server. |
| `Alt+U` | Update your own index in the background and repeat the search | Same, or click `Update index` |
| – | The terminal decides the colors, so there is no light or dark mode to choose | Click `Light mode` / `Dark mode`; follows the system until then |
| `Alt+D` | Disk usage of the folder of the selected file, or of everything; again, `Esc` or `q` to return to the search | Same, or click `Disk usage` and `Back to search` |
| In disk usage: `Enter` / `→`, `Backspace` / `←` | Open a folder, go up. `Enter` on a file prints its path and exits | Same, or click a folder and `Up`. `Enter` on a file copies its path |
| In disk usage: `f`, `a` | Largest files in the folder and below; space on disk or file sizes | Same, or click `Largest files` and `File sizes` |
| – | Start at a folder with `flocate -i --du DIR` | The folder is in the address after `#` |
| – | Opened from KRunner with **Show all in flocate** | Not opened from KRunner, since the TUI needs no server and no login |
| `Ctrl+U` / `Ctrl+W` | Clear query / delete previous word | Standard input editing |

---

## Configuration

Copy [contrib/flocate.example.toml](contrib/flocate.example.toml) to `~/.config/flocate/config.toml` (user) or `/etc/flocate/config.toml` (root):

```toml
# Custom roots (default: $HOME for user, / for root)
# roots = ["~", "/etc", "/usr/local"]

[web]
enabled = false       # Set true to run flocate-web.service automatically
bind = "127.0.0.1"
port = 7878
open_browser = false

[editor]
cli = "nvim"          # TUI Ctrl+E (fallback: $EDITOR -> $VISUAL -> vi)
gui = "code"          # Web UI Open / Ctrl+E (fallback: xdg-open)
```

Changes to roots, `[exclude]`, `[noise]`, or `[types]` automatically update the index `rules_hash` and trigger a full rebuild on the next `flocate --update`.

---

## Automation, Shell Integration & Docs

- **Systemd user services** ([contrib/systemd/user/](contrib/systemd/user/)):
  ```bash
  # Periodic incremental user index updates
  systemctl --user enable --now flocate-update.timer

  # Optional background Web UI (requires `[web] enabled = true` in ~/.config/flocate/config.toml)
  systemctl --user enable --now flocate-web.service
  ```
  When running `flocate-web.service` in the background, read your per-session login token from `~/.cache/flocate/index.floc.web-token` (mode `0600`) or open the tokenized URL printed to the journal (`journalctl --user -u flocate-web.service`).
- **System-wide index updater** ([contrib/systemd/](contrib/systemd/)) & shared `--system` security guide: [doc/SHARED_INDEX.md](doc/SHARED_INDEX.md).
- **Shell helpers** (`fcd`, `fe`, `fo`, `Alt+F` path insertion): [contrib/shell/](contrib/shell/) for `bash`, `zsh`, and `fish`.
- **Shell completions**: run `flocate --completions bash|zsh|fish` or install from [contrib/completions/](contrib/completions/).
- **Manual page**: [doc/flocate.1](doc/flocate.1).
- **RPM packaging**: [packaging/flocate.spec](packaging/flocate.spec).

---

## License

Released under the [MIT License](LICENSE).
