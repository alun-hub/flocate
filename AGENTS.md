# AGENTS.md — flocate

Instructions for AI coding agents and contributors working in this repository.

## Project Overview

`flocate` is a standalone, zero-copy memory-mapped fuzzy file locator for Linux written in Rust
(edition 2024). It provides:

- CLI search, content grep (`-g` / `--grep`), disk usage (`--du`), and index updates (`--update`)
- Interactive TUI (`src/tui/`)
- Local Web UI (`src/web/`, loopback only)
- KDE Plasma KRunner D-Bus provider (`src/krunner.rs`, `contrib/kde/`)
- Shared system index support (`src/system_index.rs`, see `doc/SHARED_INDEX.md`)
- RPM / Fedora COPR packaging (`packaging/`)

## TUI and Web UI Must Have the Same Features

Every feature in the TUI (`src/tui/`) must also exist in the Web UI (`src/web/`), and vice versa.
This covers search, filters, match modes, preview, navigation, keyboard shortcuts, overview/empty
states, edge cases, and the information shown.

- Build both in the same change. A feature is not done until both have it.
- Put shared logic in common code (`src/search/`, `src/usage.rs`, `src/tui/preview.rs`) instead of
  writing it twice.
- Use the same keys where the browser allows it, and always offer a clickable alternative in the Web UI.
- Check secondary views and edge cases in both (for example, disk usage overview vs folder view).
- Test both: the TUI in a real terminal (e.g. `tmux`) and the Web UI in a real browser.
- Document both in the keybindings table in `README.md` and in `doc/flocate.1`.
- If something cannot or should not exist in one of them (such as printing the selected path to
  stdout, or choosing light/dark mode in the terminal), say so to the user and write the reason in
  the README table.
- This parity rule applies only to the TUI and Web UI. The KDE Plasma KRunner provider
  (`src/krunner.rs`) is intentionally just a simple result list without preview, filters UI, or disk
  usage.

## Security Invariants (Non-Negotiable)

See [doc/SHARED_INDEX.md](doc/SHARED_INDEX.md) for the full threat model.

- Never install or design `flocate` as `setuid`-root (only `setgid flocate` for the shared index).
- Always open `/var/cache/flocate/index.floc` with `O_RDONLY | O_NOFOLLOW | O_CLOEXEC` and drop
  elevated group privileges immediately via `setresgid` (except the minimal `fork` helper in
  `src/system_index.rs`).
- Never bypass `R_OK | X_OK` + `lstat` visibility checks on the shared system index (`--no-check`
  must never disable them).
- Web UI must bind strictly to loopback (`127.0.0.1` / `::1`), refuse running as `root`, validate
  `Host` fail-closed, enforce CSRF checks, and keep the strict CSP intact.
- Never print, log, or commit `~/.config/copr` or session tokens.

## Code Size Limit

Keep **every source code file strictly under 1,000 lines** (`src/`, `tests/`, `examples/`,
including `.rs`, `.html`, `.css`, `.js`). `scripts/check.sh` enforces this limit. When a file
approaches 900 lines, split it into cohesive submodules before adding more code.

## Verification Before Finishing Any Change

Run the shared check script (mirrors CI and uses open-source linters/validators):

```bash
./scripts/check.sh --offline          # fast local verification
./scripts/check.sh --ci --musl        # full CI suite including musl target
```

Open-source tools used by `scripts/check.sh` and CI:

- `cargo check --all-targets --locked` (`RUSTFLAGS="-D warnings"`)
- `cargo clippy --all-targets --locked -- -D warnings`
- `cargo fmt --all -- --check`
- `cargo test --locked` (and `--target x86_64-unknown-linux-musl` in CI)
- `node --check` on `src/web/*.js` and syntax check of inline `<script>` tags in `src/web/index.html`
- `python3 packaging/third-party-licenses.py --check-spec`
- `groff -man -Tutf8 -z -ww doc/flocate.1`
- `shellcheck` on `scripts/*.sh`, `packaging/*.sh`, and release scripts (when installed)
- `rpmlint packaging/flocate.spec` (when installed)
- `diff` check ensuring `contrib/completions/` matches `flocate --completions bash|zsh|fish`

## Dependencies, Licenses & Packaging

When adding or upgrading crates in `Cargo.toml`:

1. Verify `python3 packaging/third-party-licenses.py --check-spec` passes.
2. Update `License:` in `packaging/flocate.spec` if a new SPDX license expression appears.
3. Ensure `cargo build --locked --target x86_64-unknown-linux-musl` and offline vendoring work.

## Documentation & Shell Completions

When changing CLI flags, config keys, or keybindings, update in the same commit:

- `contrib/completions/flocate.bash`, `_flocate`, `flocate.fish` (regenerate with `flocate --completions`)
- `doc/flocate.1` (and lint with `groff -man -Tutf8 -z -ww doc/flocate.1`)
- `README.md` (and `contrib/flocate.example.toml` for config options)

## Versioning & Releases

For releasing a new version, **read and follow**
[.agents/skills/flocate-release/SKILL.md](.agents/skills/flocate-release/SKILL.md).

- **Important repo rule:** `flocate` uses **two digits after the dot** from `0.51` onward
  (minor: `0.68` -> `0.69`, major step: next multiple of ten, e.g. `0.70`). Never write `0.7` for
  `0.70` because RPM, SemVer, and GitHub sort the minor part as an integer.
- `Cargo.toml` appends `.0` (`"0.68.0"`).
- Every non-prerelease release must be published to **both** GitHub Releases and Fedora COPR.
- Helper flags in `.agents/skills/flocate-release/scripts/release.sh`:
  `--bump <VERSION>`, `--rpm-only`, `--publish`, `--clean-dist`.

## Conventions

- Date format for display/docs/manpage: `yyyy-mm-dd HH:mm` (24h; RPM `%changelog` uses RPM's
  required `* Day Mon DD YYYY` format).
- Keep commits focused and run `./scripts/check.sh --offline` before tagging a release.
